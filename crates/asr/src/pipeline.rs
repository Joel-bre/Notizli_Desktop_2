//! A whole recording, transcribed as fast as the computer allows. Port of the
//! offline path of notizli.ch's `BrowserTranscriber` (session.ts,
//! `transcribeAudio`): the same pause cutting, block sizes, retries of thin
//! sentences, word-to-sentence mapping and speaker numbering, so a recording
//! gives the same transcript here as on the website.
//!
//! Call recordings (two channels): channel 0 is your microphone ("You"),
//! channel 1 the call, each transcribed on its own. Anything else is mixed to
//! one channel.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::Serialize;

use crate::audio::Audio;
use crate::diar::{self, Diarizer, Turn};
use crate::parakeet::{tidy, Word};
use crate::vad::{Rules, Segment, Segmenter};
use crate::{Engine, Error, Language, SR};

const BLOCK_S: f64 = 45.0;
const GAP_S: f64 = 0.3;
const THIN_WPS: f64 = 1.0;
const THIN_MIN_S: f64 = 1.5;
const MAX_SPEAKERS: usize = 20;
const FEED_STEP: usize = SR * 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    You,
    Call,
    Room,
    Audio,
}

#[derive(Clone, Debug, Serialize)]
pub struct Line {
    pub side: Side,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub who: String,
    pub speaker: Option<usize>,
}

/// One line as notizli.ch stores it (`importBrowserTranscript`).
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Utterance {
    pub speaker: usize,
    pub start: f64,
    pub end: f64,
    pub transcript: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Stats {
    pub audio_s: f64,
    pub speech_s: f64,
    pub vad_ms: f64,
    pub asr_ms: f64,
    pub diar_ms: f64,
    pub total_ms: f64,
    pub blocks: usize,
    pub retries: usize,
    pub retries_helped: usize,
    pub speakers_failed: bool,
}

pub struct Output {
    pub call: bool,
    pub lines: Vec<Line>,
    pub stats: Stats,
}

impl Output {
    /// In a call: speaker 0 = you, 1, 2, … = the call's speakers. Otherwise
    /// 0, 1, … as the voices were grouped.
    pub fn utterances(&self) -> Vec<Utterance> {
        self.lines
            .iter()
            .filter(|l| !l.text.is_empty())
            .map(|l| Utterance {
                speaker: if self.call {
                    if l.side == Side::You {
                        0
                    } else {
                        (1 + l.speaker.unwrap_or(0)).min(MAX_SPEAKERS - 1)
                    }
                } else {
                    l.speaker.unwrap_or(0)
                },
                start: (l.start * 100.0).round() / 100.0,
                end: (l.end * 100.0).round() / 100.0,
                transcript: l.text.clone(),
                source: self.call.then_some(if l.side == Side::Call { "remote" } else { "mic" }),
            })
            .collect()
    }
}

struct Final {
    src: usize,
    start: f64,
    end: f64,
    words: Vec<Word>,
}

struct MapPart {
    start: f64,
    off: f64,
    len: f64,
}

struct Block {
    src: usize,
    map: Vec<MapPart>,
    audio: Vec<f32>,
    prev: Option<Segment>,
    sentence: Option<Segment>,
    retry_part: Option<usize>,
}

struct Source {
    side: Side,
    seg: Segmenter,
    parts: Vec<Segment>,
    parts_s: f64,
    last_sent: Option<Segment>,
    diarize: bool,
    diar_parts: Vec<Segment>,
    diar_parts_s: f64,
    items: Vec<diar::Item>,
    timeline: Vec<Turn>,
    n_speakers: usize,
}

pub struct Options<'a> {
    pub language: Language,
    /// Keep the two channels apart (a call: you and the call).
    pub sides: bool,
    /// Tell voices apart (needs the speaker models).
    pub speakers: bool,
    pub progress: &'a dyn Fn(f64),
    pub cancel: &'a AtomicBool,
}

/// A whole recording, as fast as the computer allows: the same steps as live,
/// fed 10 s at a time.
pub fn transcribe(engine: &mut Engine, audio: &Audio, opts: &Options) -> Result<Output, Error> {
    let total_s = audio.seconds();
    let split = opts.sides && audio.channels.len() >= 2;
    let mono;
    let chans: Vec<&[f32]> = if split || audio.channels.len() <= 1 {
        audio.channels.iter().map(Vec::as_slice).collect()
    } else {
        mono = audio.mono();
        vec![mono.as_slice()]
    };
    let mut live = Live::new(engine, opts.language, chans.len().max(1), opts.sides, opts.speakers);
    let len = chans.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut o = 0;
    while o < len {
        let e = (o + FEED_STEP).min(len);
        let piece: Vec<&[f32]> = chans.iter().map(|c| &c[o.min(c.len())..e.min(c.len())]).collect();
        live.push(&piece, opts.cancel)?;
        if total_s > 0.0 {
            (opts.progress)((live.done_s() / total_s).min(1.0));
        }
        o = e;
    }
    let out = live.finish(opts.cancel)?;
    (opts.progress)(1.0);
    Ok(out)
}

/// The same from the recording's file, read piece by piece, so a long one
/// doesn't fill the memory.
#[cfg(feature = "opus")]
pub fn transcribe_webm(engine: &mut Engine, path: &std::path::Path, opts: &Options) -> Result<Output, Error> {
    let mut pieces = crate::audio::WebmPieces::open(path)?;
    let total_s = pieces.seconds.max(1.0);
    let mut live = Live::new(engine, opts.language, pieces.channels, opts.sides, opts.speakers);
    while let Some(piece) = pieces.next()? {
        live.push(&piece.iter().map(Vec::as_slice).collect::<Vec<_>>(), opts.cancel)?;
        (opts.progress)((live.done_s() / total_s).min(1.0));
    }
    let out = live.finish(opts.cancel)?;
    (opts.progress)(1.0);
    Ok(out)
}

/// Transcription that is fed as the audio comes in (during a meeting), and
/// finished when it ends. Feeding a recording in any piece sizes gives the
/// same transcript as feeding it at once.
pub struct Live<'e> {
    engine: &'e mut Engine,
    /// The speaker models, out of the engine while this runs (the steps also need the engine).
    diar: Option<Diarizer>,
    split: bool,
    sources: Vec<Source>,
    run: Run,
    fed: usize,
    t0: Instant,
}

impl<'e> Live<'e> {
    /// `channels`: what [`Live::push`] gets. With `sides` and two channels,
    /// channel 0 is you and channel 1 the call; otherwise they are mixed.
    pub fn new(engine: &'e mut Engine, language: Language, channels: usize, sides: bool, speakers: bool) -> Live<'e> {
        let swiss = language == Language::SwissGerman;
        let rules = Rules { silence_ms: 600.0, max_seg_s: 15.0, threshold: 0.5, soft_max_s: if swiss { 15.0 } else { 3.0 } };
        let block_s = if swiss { BLOCK_S } else { 0.0 };
        let split = sides && channels >= 2;
        let sides_list: Vec<Side> = if split { vec![Side::You, Side::Call] } else { vec![Side::Audio] };
        let sources = sides_list
            .iter()
            .map(|side| Source {
                side: *side,
                seg: Segmenter::new(rules),
                parts: Vec::new(),
                parts_s: 0.0,
                last_sent: None,
                diarize: *side != Side::You && speakers,
                diar_parts: Vec::new(),
                diar_parts_s: 0.0,
                items: Vec::new(),
                timeline: Vec::new(),
                n_speakers: 0,
            })
            .collect();
        let diar = if speakers { engine.diarizer.take() } else { None };
        let stats = Stats { speakers_failed: speakers && diar.is_none(), ..Stats::default() };
        Live { engine, diar, split, sources, run: Run { finals: Vec::new(), stats, finalized_s: 0.0, block_s }, fed: 0, t0: Instant::now() }
    }

    /// 16 kHz samples, one slice per channel (as many channels as given to [`Live::new`]).
    pub fn push(&mut self, channels: &[&[f32]], cancel: &AtomicBool) -> Result<(), Error> {
        let n = channels.iter().map(|c| c.len()).max().unwrap_or(0);
        let mixed;
        let feeds: Vec<&[f32]> = if self.split || channels.len() <= 1 {
            channels.iter().take(self.sources.len()).copied().collect()
        } else {
            let k = channels.len() as f32;
            let mut m = vec![0f32; n];
            for c in channels {
                for (o, v) in m.iter_mut().zip(c.iter()) {
                    *o += v / k;
                }
            }
            mixed = m;
            vec![mixed.as_slice()]
        };
        let Live { engine, diar, sources, run, .. } = self;
        for (i, pcm) in feeds.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let tv = Instant::now();
            sources[i].seg.push(&mut engine.vad, pcm)?;
            run.stats.vad_ms += tv.elapsed().as_secs_f64() * 1000.0;
            for seg in sources[i].seg.take() {
                run.on_segment(engine, sources, i, seg, &mut diar.as_mut())?;
            }
        }
        self.fed += n;
        Ok(())
    }

    /// Seconds of audio fed so far.
    pub fn heard_s(&self) -> f64 {
        self.fed as f64 / SR as f64
    }

    /// Seconds of audio whose text is final (lags what was heard by up to a block).
    pub fn done_s(&self) -> f64 {
        self.run.finalized_s
    }

    /// The text so far, in order. In a call each line says "You" or "Call";
    /// the voices are told apart only at the end.
    pub fn lines(&self) -> Vec<Line> {
        let mut out: Vec<Line> = self
            .run
            .finals
            .iter()
            .map(|f| Line {
                side: self.sources[f.src].side,
                start: f.start,
                end: f.end,
                text: tidy(&f.words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")),
                who: label(&self.sources[f.src], None),
                speaker: None,
            })
            .filter(|l| !l.text.is_empty())
            .collect();
        out.sort_by(|a, b| a.start.total_cmp(&b.start));
        out
    }

    /// End of the audio: the last sentences, then who spoke when.
    pub fn finish(mut self, cancel: &AtomicBool) -> Result<Output, Error> {
        let (fed, t0, split) = (self.fed, self.t0, self.split);
        let Live { engine, diar, sources, run, .. } = &mut self;
        for i in 0..sources.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            sources[i].seg.flush();
            for seg in sources[i].seg.take() {
                run.on_segment(engine, sources, i, seg, &mut diar.as_mut())?;
            }
            run.flush_block(engine, sources, i)?;
            flush_diar(&mut run.stats, &mut sources[i], &mut diar.as_mut());
        }
        // Voices are grouped once, at the end: only the final grouping is used.
        let t = Instant::now();
        for src in sources.iter_mut().filter(|s| s.diarize) {
            let (timeline, n) = diar::cluster(&src.items, diar::SIM_THRESHOLD);
            src.timeline = timeline;
            src.n_speakers = n;
        }
        run.stats.diar_ms += t.elapsed().as_secs_f64() * 1000.0;
        let lines = rebuild(&run.finals, sources);
        run.stats.audio_s = fed as f64 / SR as f64;
        run.stats.total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(Output { call: split, lines, stats: std::mem::take(&mut run.stats) })
    }
}

impl Drop for Live<'_> {
    fn drop(&mut self) {
        if let Some(d) = self.diar.take() {
            self.engine.diarizer = Some(d);
        }
    }
}

struct Run {
    finals: Vec<Final>,
    stats: Stats,
    finalized_s: f64,
    block_s: f64,
}

impl Run {
    fn on_segment(
        &mut self,
        engine: &mut Engine,
        sources: &mut [Source],
        i: usize,
        seg: Segment,
        diarizer: &mut Option<&mut Diarizer>,
    ) -> Result<(), Error> {
        let len_s = seg.audio.len() as f64 / SR as f64;
        self.stats.speech_s += len_s;
        let src = &mut sources[i];
        if src.diarize {
            src.diar_parts.push(seg.clone());
            src.diar_parts_s += len_s;
        }
        src.parts.push(seg);
        src.parts_s += len_s;
        if src.parts_s >= self.block_s {
            self.flush_block(engine, sources, i)?;
        }
        let src = &mut sources[i];
        if src.diarize && src.diar_parts_s >= BLOCK_S {
            flush_diar(&mut self.stats, src, diarizer);
        }
        Ok(())
    }

    fn flush_block(&mut self, engine: &mut Engine, sources: &mut [Source], i: usize) -> Result<(), Error> {
        let src = &mut sources[i];
        if src.parts.is_empty() {
            return Ok(());
        }
        let parts = std::mem::take(&mut src.parts);
        src.parts_s = 0.0;
        let mut block = glue(i, &parts);
        if parts.len() == 1 {
            block.prev = src.last_sent.clone();
            block.sentence = Some(parts[0].clone());
        }
        src.last_sent = parts.last().cloned();
        let retry = self.do_final(engine, &block)?;
        if let Some(r) = retry {
            self.do_retry(engine, &r)?;
        }
        Ok(())
    }

    fn asr(&mut self, engine: &mut Engine, audio: &[f32]) -> Result<Vec<Word>, Error> {
        let t = Instant::now();
        let r = engine.parakeet.transcribe(audio)?;
        self.stats.asr_ms += t.elapsed().as_secs_f64() * 1000.0;
        self.stats.blocks += 1;
        Ok(r.words)
    }

    /// Returns a retry block when a lone sentence came back empty or thin.
    fn do_final(&mut self, engine: &mut Engine, job: &Block) -> Result<Option<Block>, Error> {
        let words = self.asr(engine, &job.audio)?;
        let end = job.map.last().map_or(0.0, |p| p.start + p.len);
        self.finalized_s = self.finalized_s.max(end);
        // Words to their sentence, by place in the block.
        let mut per: Vec<Vec<Word>> = job.map.iter().map(|_| Vec::new()).collect();
        for w in &words {
            let k = part_at(&job.map, w.start);
            let p = &job.map[k];
            let real = |t: f64| p.start + (t - p.off).max(0.0).min(p.len);
            per[k].push(Word { text: w.text.clone(), start: real(w.start), end: real(w.start.max(w.end)) });
        }
        // A sentence cut at the 15 s limit can hear the split word twice.
        let mut prev_end_word: Option<(f64, String)> =
            self.finals.iter().rev().find(|f| f.src == job.src).map(|f| (f.end, norm(f.words.last())));
        for (k, p) in job.map.iter().enumerate() {
            let mut ws = std::mem::take(&mut per[k]);
            if let Some((pend, last)) = &prev_end_word {
                if ws.len() > 1 && p.start - pend < 0.05 && *last == norm(ws.first()) {
                    ws.remove(0);
                }
            }
            if ws.is_empty() {
                continue;
            }
            prev_end_word = Some((p.start + p.len, norm(ws.last())));
            self.finals.push(Final { src: job.src, start: p.start, end: p.start + p.len, words: ws });
        }
        // Sentence mode only: redo a thin sentence glued after the one before it.
        let Some(seg) = job.sentence.as_ref() else { return Ok(None) };
        if self.block_s > 0.0 {
            return Ok(None);
        }
        let len = seg.audio.len() as f64 / SR as f64;
        if len < THIN_MIN_S || words.len() as f64 >= len * THIN_WPS {
            return Ok(None);
        }
        let before = job.prev.clone().unwrap_or_else(|| Segment {
            start: (seg.start - 1.0).max(0.0),
            end: seg.start,
            audio: vec![0.0; SR],
        });
        let mut retry = glue(job.src, &[before, seg.clone()]);
        retry.retry_part = Some(1);
        retry.sentence = Some(seg.clone());
        self.stats.retries += 1;
        Ok(Some(retry))
    }

    fn do_retry(&mut self, engine: &mut Engine, job: &Block) -> Result<(), Error> {
        let words = self.asr(engine, &job.audio)?;
        let part = job.retry_part.unwrap_or(1);
        let p = &job.map[part];
        let real = |t: f64| p.start + (t - p.off).max(0.0).min(p.len);
        let ws: Vec<Word> = words
            .iter()
            .filter(|w| part_at(&job.map, w.start) == part)
            .map(|w| Word { text: w.text.clone(), start: real(w.start), end: real(w.start.max(w.end)) })
            .collect();
        let seg = job.sentence.as_ref().expect("a retry has its sentence");
        let inside = |f: &Final| f.src == job.src && f.start >= seg.start - 0.01 && f.start <= seg.end + 0.01;
        let have_n: usize = self.finals.iter().filter(|f| inside(f)).map(|f| f.words.len()).sum();
        if ws.len() <= have_n {
            return Ok(());
        }
        self.stats.retries_helped += 1;
        self.finals.retain(|f| !inside(f));
        let line = Final { src: job.src, start: seg.start, end: seg.end, words: ws };
        match self.finals.iter().position(|f| f.src == job.src && f.start > seg.start) {
            Some(at) => self.finals.insert(at, line),
            None => self.finals.push(line),
        }
        Ok(())
    }
}

/// Speakers are worked out on ~45 s of speech at a time; all voices heard so
/// far are grouped again after each, so earlier lines can change speaker.
fn flush_diar(stats: &mut Stats, src: &mut Source, diarizer: &mut Option<&mut Diarizer>) {
    if src.diar_parts.is_empty() {
        return;
    }
    let parts = std::mem::take(&mut src.diar_parts);
    src.diar_parts_s = 0.0;
    let Some(d) = diarizer.as_deref_mut() else { return };
    let block = glue(0, &parts);
    let t = Instant::now();
    match d.run(&block.audio) {
        Ok(items) => {
            for mut it in items {
                it.intervals = it
                    .intervals
                    .iter()
                    .map(|(a, b)| (to_real(&block.map, *a), to_real(&block.map, *b)))
                    .filter(|(a, b)| b - a > 0.05)
                    .collect();
                if !it.intervals.is_empty() {
                    src.items.push(it);
                }
            }
        }
        Err(e) => {
            log::warn!("speaker separation failed on one block: {e}");
            stats.speakers_failed = true;
        }
    }
    stats.diar_ms += t.elapsed().as_secs_f64() * 1000.0;
}

fn glue(src: usize, parts: &[Segment]) -> Block {
    let gap = (GAP_S * SR as f64).round() as usize;
    let mut audio = Vec::with_capacity(parts.iter().map(|p| p.audio.len() + gap).sum());
    let mut map = Vec::with_capacity(parts.len());
    for p in parts {
        map.push(MapPart { start: p.start, off: audio.len() as f64 / SR as f64, len: p.audio.len() as f64 / SR as f64 });
        audio.extend_from_slice(&p.audio);
        audio.resize(audio.len() + gap, 0.0);
    }
    Block { src, map, audio, prev: None, sentence: None, retry_part: None }
}

/// The sentence a block time falls in; the gap after a sentence belongs to
/// it except its last 0.1 s.
fn part_at(map: &[MapPart], t: f64) -> usize {
    let mut i = 0;
    for (k, p) in map.iter().enumerate() {
        if p.off <= t + 0.1 {
            i = k;
        } else {
            break;
        }
    }
    i
}

fn to_real(map: &[MapPart], t: f64) -> f64 {
    let p = &map[part_at(map, t)];
    p.start + (t - p.off).max(0.0).min(p.len)
}

fn norm(w: Option<&Word>) -> String {
    w.map_or(String::new(), |w| w.text.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect())
}

fn label(src: &Source, spk: Option<usize>) -> String {
    match src.side {
        Side::You => "You".into(),
        Side::Call => match spk {
            Some(s) if src.n_speakers >= 2 => format!("Speaker {}", s + 1),
            _ => "Call".into(),
        },
        _ => spk.map_or(String::new(), |s| format!("Speaker {}", s + 1)),
    }
}

fn rebuild(finals: &[Final], sources: &[Source]) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for f in finals {
        let src = &sources[f.src];
        let tl: &[Turn] = if src.diarize { &src.timeline } else { &[] };
        let mut rows: Vec<(Option<usize>, Vec<&Word>)> = Vec::new();
        for w in &f.words {
            let mut spk = if tl.is_empty() { None } else { diar::speaker_at(tl, (w.start + w.end) / 2.0) };
            if spk.is_none() {
                if let Some((s, _)) = rows.last() {
                    spk = *s;
                }
            }
            match rows.last_mut() {
                Some((s, ws)) if *s == spk => ws.push(w),
                _ => rows.push((spk, vec![w])),
            }
        }
        let n = rows.len();
        for (k, (spk, ws)) in rows.into_iter().enumerate() {
            let spk = spk.map(|s| s.min(MAX_SPEAKERS - 1));
            let text = tidy(&ws.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" "));
            out.push(Line {
                side: src.side,
                start: if k == 0 { f.start } else { ws[0].start },
                end: if k == n - 1 { f.end } else { ws[ws.len() - 1].end },
                text,
                who: label(src, spk),
                speaker: spk,
            });
        }
    }
    fix_strays(&mut out, sources);
    for l in &mut out {
        if l.who.is_empty() && matches!(l.side, Side::Room | Side::Audio) {
            l.who = "Speaker".into();
        }
    }
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    out
}

/// A word or two left with the wrong voice at a sentence's end
/// (notizli.ch's `attachStrays`).
fn fix_strays(out: &mut [Line], sources: &[Source]) {
    for src in sources {
        if !src.diarize || src.n_speakers < 2 {
            continue;
        }
        let mut idx: Vec<usize> =
            (0..out.len()).filter(|i| out[*i].side == src.side && out[*i].speaker.is_some()).collect();
        idx.sort_by(|a, b| out[*a].start.total_cmp(&out[*b].start));
        let rows: Vec<diar::StrayLine> = idx
            .iter()
            .map(|i| diar::StrayLine { speaker: out[*i].speaker, start: out[*i].start, end: out[*i].end, text: out[*i].text.clone() })
            .collect();
        let fixed = diar::attach_strays(&rows);
        for (k, i) in idx.iter().enumerate() {
            out[*i].speaker = fixed[k];
            out[*i].who = label(src, fixed[k]);
        }
    }
}
