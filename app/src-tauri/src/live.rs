//! Transcription during the meeting, for recordings made "On this computer":
//! the recorder hands over a copy of what it writes, a low-priority thread
//! transcribes it as it comes, and when the meeting ends only the last minute
//! or so is left to do. The call and the recording always come first: the
//! transcript just lags a little on a busy computer.
//!
//! Live is an extra, never the only way: if it can't start (models missing,
//! another one still finishing), falls too far behind, or fails, the finished
//! recording is transcribed from its file afterwards, as before.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use notizli_asr::audio::Converter;
use notizli_asr::{models, pipeline, Backend, Engine, EngineConfig, Language, SR};
use notizli_core::store::Meta;
use serde::Serialize;

use crate::state::AppState;

/// More than this behind (the computer can't keep up): stop and transcribe the file afterwards.
const GIVE_UP_BEHIND_S: f64 = 20.0 * 60.0;
/// The window shows this many of the last sentences.
const SHOWN_LINES: usize = 300;
/// Fed to the engine at a time.
const PIECE: usize = SR;

#[derive(Default)]
pub struct Progress {
    /// Audio received, transcribed (final text), in ms.
    pub recorded_ms: AtomicU64,
    pub done_ms: AtomicU64,
    /// Audio waiting to be transcribed, in ms.
    pub behind_ms: AtomicU64,
    /// The text so far; in memory only, for the window.
    pub text: Mutex<LiveText>,
}

impl Progress {
    /// The text so far, unless the window has this version already.
    pub fn text_since(&self, version: u64) -> Option<LiveText> {
        let t = self.text.lock().unwrap();
        (t.version != version).then(|| t.clone())
    }
}

/// What the window shows of the transcript while recording.
#[derive(Default, Clone, Serialize)]
pub struct LiveText {
    /// Goes up with every change, so the window only fetches new text.
    pub version: u64,
    pub lines: Vec<LiveLine>,
}

#[derive(Clone, Serialize)]
pub struct LiveLine {
    /// "you", "call", or "audio" (one microphone for everybody).
    pub side: pipeline::Side,
    pub start: f64,
    pub text: String,
}

pub struct LiveJob {
    pub id: String,
    pub progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<Result<pipeline::Output, String>>,
}

#[derive(Serialize, Clone)]
pub struct LiveView {
    pub id: String,
    pub recorded_s: f64,
    pub done_s: f64,
    pub behind_s: f64,
}

impl LiveJob {
    pub fn view(&self) -> LiveView {
        let p = &self.progress;
        LiveView {
            id: self.id.clone(),
            recorded_s: p.recorded_ms.load(Ordering::Relaxed) as f64 / 1000.0,
            done_s: p.done_ms.load(Ordering::Relaxed) as f64 / 1000.0,
            behind_s: p.behind_ms.load(Ordering::Relaxed) as f64 / 1000.0,
        }
    }

    /// Stop it; the recording will be transcribed from its file.
    pub fn cancel(self) {
        self.cancel.store(true, Ordering::SeqCst);
        // The thread ends on its own; nothing waits for it.
    }

    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// Wait for the transcript (the recording has stopped).
    pub fn join(self) -> Result<pipeline::Output, String> {
        self.handle.join().unwrap_or_else(|_| Err("live transcription stopped unexpectedly".into()))
    }
}

/// Whether a recording that starts now can be transcribed live; if so, the
/// tap to give the recorder (and the other end, for [`spawn`]).
pub type Tap = (Sender<Vec<f32>>, Receiver<Vec<f32>>);

pub fn prepare(state: &AppState, meta: &Meta) -> Option<Tap> {
    if meta.transcribe.as_deref() != Some("device") || std::env::var("NOTIZLI_LIVE").as_deref() == Ok("0") {
        return None;
    }
    let lang = crate::local::language(meta.language.as_deref());
    if !models::missing(&crate::local::models_dir(state), lang, Backend::Cpu).is_empty() {
        log::info!("live transcription off for {}: the speech models aren't downloaded yet", meta.id);
        return None;
    }
    if state.local.live.lock().unwrap().is_some() {
        log::info!("live transcription off for {}: the last one is still finishing", meta.id);
        return None;
    }
    Some(mpsc::channel())
}

/// Start transcribing what the recorder hands over (`channels` per frame, 48 kHz).
pub fn spawn(state: &AppState, meta: &Meta, rx: Receiver<Vec<f32>>, channels: usize) {
    let lang = crate::local::language(meta.language.as_deref());
    let dir = crate::local::models_dir(state);
    let progress = Arc::new(Progress::default());
    let cancel = Arc::new(AtomicBool::new(false));
    let (p, c, id) = (progress.clone(), cancel.clone(), meta.id.clone());
    let handle = std::thread::Builder::new().name("notizli-live".into()).spawn(move || {
        notizli_asr::priority::lower_this_thread();
        let r = run(&dir, lang, rx, channels, &p, &c);
        match &r {
            Ok(out) => log::info!("live transcription of {id} done: {} lines", out.lines.len()),
            Err(e) => log::warn!("live transcription of {id} stopped: {e}"),
        }
        r
    });
    match handle {
        Ok(handle) => {
            log::info!("live transcription of {} started ({} channel(s), {})", meta.id, channels, lang.as_str());
            *state.local.live.lock().unwrap() = Some(LiveJob { id: meta.id.clone(), progress, cancel, handle });
        }
        Err(e) => log::warn!("live transcription could not start: {e}"),
    }
}

fn run(dir: &std::path::Path, lang: Language, rx: Receiver<Vec<f32>>, channels: usize, p: &Progress, cancel: &AtomicBool) -> Result<pipeline::Output, String> {
    let mut engine = Engine::load(dir, EngineConfig::live(lang, true)).map_err(|e| e.to_string())?;
    let mut conv = Some(Converter::new(48_000, channels).map_err(|e| e.to_string())?);
    let mut live = pipeline::Live::new(&mut engine, lang, channels, channels >= 2, true);
    let mut buf: Vec<Vec<f32>> = vec![Vec::new(); channels];
    let mut received: u64 = 0;
    let stopped = |_: notizli_asr::Error| "stopped".to_string();
    loop {
        let mut ended = false;
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(chunk) => {
                received += (chunk.len() / channels) as u64;
                push(&mut conv, &chunk)?;
                while let Ok(chunk) = rx.try_recv() {
                    received += (chunk.len() / channels) as u64;
                    push(&mut conv, &chunk)?;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => ended = true,
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        if ended {
            for (b, t) in buf.iter_mut().zip(conv.take().ok_or("ended twice")?.finish().map_err(|e| e.to_string())?) {
                b.extend(t);
            }
        } else {
            for (b, t) in buf.iter_mut().zip(conv.as_mut().map(Converter::ready).unwrap_or_default()) {
                b.extend(t);
            }
        }
        p.recorded_ms.store(received / 48, Ordering::Relaxed);
        let behind_s = buf[0].len() as f64 / SR as f64;
        p.behind_ms.store((behind_s * 1000.0) as u64, Ordering::Relaxed);
        if behind_s > GIVE_UP_BEHIND_S {
            return Err(format!("{:.0} minutes behind: this computer can't keep up during the call", behind_s / 60.0));
        }
        // Whole pieces now; everything once the recording has ended.
        while buf[0].len() >= PIECE || (ended && !buf[0].is_empty()) {
            let n = PIECE.min(buf[0].len());
            let piece: Vec<&[f32]> = buf.iter().map(|b| &b[..n.min(b.len())]).collect();
            live.push(&piece, cancel).map_err(stopped)?;
            for b in &mut buf {
                b.drain(..n.min(b.len()));
            }
            let done_ms = (live.done_s() * 1000.0) as u64;
            if p.done_ms.swap(done_ms, Ordering::Relaxed) != done_ms {
                show_text(p, &live);
            }
            if !ended {
                // Take in what arrived meanwhile (without waiting) before the next piece.
                let mut got = false;
                while let Ok(chunk) = rx.try_recv() {
                    received += (chunk.len() / channels) as u64;
                    push(&mut conv, &chunk)?;
                    got = true;
                }
                if got {
                    for (b, t) in buf.iter_mut().zip(conv.as_mut().map(Converter::ready).unwrap_or_default()) {
                        b.extend(t);
                    }
                    p.recorded_ms.store(received / 48, Ordering::Relaxed);
                }
            }
            p.behind_ms.store((buf[0].len() as u64 * 1000) / SR as u64, Ordering::Relaxed);
        }
        if ended {
            break;
        }
    }
    let out = live.finish(cancel).map_err(stopped)?;
    p.done_ms.store(p.recorded_ms.load(Ordering::Relaxed), Ordering::Relaxed);
    Ok(out)
}

fn show_text(p: &Progress, live: &pipeline::Live) {
    let mut lines = live.lines();
    let from = lines.len().saturating_sub(SHOWN_LINES);
    let lines = lines.drain(from..).map(|l| LiveLine { side: l.side, start: l.start, text: l.text }).collect();
    let mut t = p.text.lock().unwrap();
    t.version += 1;
    t.lines = lines;
}

fn push(conv: &mut Option<Converter>, chunk: &[f32]) -> Result<(), String> {
    conv.as_mut().ok_or("ended")?.push(chunk).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NOTIZLI_ASR_MODELS=<models dir> NOTIZLI_ASR_WAV48=<48 kHz wav> cargo test -p notizli live -- --ignored --nocapture
    #[test]
    #[ignore = "needs the speech models and a recording"]
    fn live_during_a_recording_gives_the_after_meeting_transcript() {
        let dir = std::path::PathBuf::from(std::env::var("NOTIZLI_ASR_MODELS").unwrap());
        let wav = std::path::PathBuf::from(std::env::var("NOTIZLI_ASR_WAV48").unwrap());
        let mut r = hound::WavReader::open(&wav).unwrap();
        assert_eq!(r.spec().sample_rate, 48_000);
        let channels = usize::from(r.spec().channels);
        let samples: Vec<f32> = r.samples::<i16>().map(|s| f32::from(s.unwrap()) / 32768.0).collect();
        // As the recorder hands it over: 100 ms pieces, then the sender goes away.
        let (tx, rx) = mpsc::channel();
        let feeder = std::thread::spawn(move || {
            for piece in samples.chunks(4_800 * channels) {
                tx.send(piece.to_vec()).unwrap();
            }
        });
        let (p, cancel) = (Progress::default(), AtomicBool::new(false));
        let live = run(&dir, Language::Any, rx, channels, &p, &cancel).unwrap();
        feeder.join().unwrap();

        let audio = notizli_asr::audio::load(&wav).unwrap();
        let mut engine = Engine::load(&dir, EngineConfig::full(Language::Any, Backend::Cpu, true)).unwrap();
        let after = pipeline::transcribe(
            &mut engine,
            &audio,
            &pipeline::Options { language: Language::Any, sides: channels >= 2, speakers: true, progress: &|_| {}, cancel: &cancel },
        )
        .unwrap();
        let text = |o: &pipeline::Output| o.lines.iter().map(|l| format!("{} {:.2} {}", l.who, l.start, l.text)).collect::<Vec<_>>();
        let (a, b) = (text(&live), text(&after));
        let same = a.iter().zip(&b).filter(|(x, y)| x == y).count();
        let shown = p.text.lock().unwrap().clone();
        assert!(shown.version > 0 && !shown.lines.is_empty(), "the window saw no text during the recording");
        println!("shown while recording: {} lines in {} updates", shown.lines.len(), shown.version);
        println!("live {} lines, after {} lines, {} identical", a.len(), b.len(), same);
        assert_eq!(p.recorded_ms.load(Ordering::Relaxed) / 1000, (audio.seconds()) as u64);
        assert!(same * 10 >= b.len() * 9, "live and after-meeting transcripts differ too much");
    }
}
