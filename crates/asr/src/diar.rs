//! Who spoke when. Port of notizli.ch's `diar.worker.ts` + `speakers.ts`
//! (and the transformers.js 4.3.2 pre-processing they rely on):
//! 1. pyannote segmentation 3.0 marks, in each 10 s window, where up to three
//!    local voices speak;
//! 2. WeSpeaker ResNet34 turns each local voice's audio into a fingerprint;
//! 3. similar fingerprints across windows are grouped into speakers.

use std::sync::Arc;

use ort::session::Session;
use ort::value::Tensor;
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::{Error, SR};

/// Voice similarity for "same speaker" (0.3 merged two people on the F1 test).
pub const SIM_THRESHOLD: f32 = 0.5;
const WIN: usize = 10 * SR;
// pyannote segmentation 3.0 (preprocessor_config.json)
const SEG_OFFSET: f64 = 990.0;
const SEG_STEP: f64 = 270.0;
// WeSpeaker fbank (Kaldi style)
const FB_BINS: usize = 80;
const FRAME_LEN: usize = 400;
const HOP: usize = 160;
const N_FFT: usize = 512;
const MIN_FRAMES: usize = 9;
const MEL_FLOOR: f32 = 1.192_092_955_078_125e-7;

/// One local voice in one 10 s window: when it spoke and its fingerprint.
#[derive(Clone, Debug)]
pub struct Item {
    pub intervals: Vec<(f64, f64)>,
    pub dur: f64,
    pub vec: Option<Vec<f32>>,
}

#[derive(Clone, Copy, Debug)]
pub struct Turn {
    pub start: f64,
    pub end: f64,
    pub spk: usize,
}

pub struct Diarizer {
    seg: Session,
    emb: Session,
    emb_input: String,
    filters: Vec<Vec<f32>>,
    window: Vec<f64>,
    fft: Arc<dyn Fft<f64>>,
    /// Where the time goes, in ms: segmentation model, fbank, fingerprint model; and fingerprints made.
    pub prof: [f64; 3],
    pub n_embeds: usize,
}

impl Diarizer {
    pub fn new(seg: Session, emb: Session) -> Diarizer {
        let emb_input = emb.inputs().first().map_or("input_features".to_string(), |i| i.name().to_string());
        // Kaldi mel scale, triangles in mel space, 20 Hz to 8 kHz, no norm.
        let mel = |f: f64| 1127.0 * (1.0 + f / 700.0).ln();
        let (lo, hi) = (mel(20.0), mel(8000.0));
        let pts: Vec<f64> = (0..FB_BINS + 2).map(|i| lo + (hi - lo) * i as f64 / (FB_BINS + 1) as f64).collect();
        let bins = N_FFT / 2 + 1;
        let width = SR as f64 / ((bins - 1) * 2) as f64;
        let fft_mel: Vec<f64> = (0..bins).map(|j| mel(j as f64 * width)).collect();
        let filters = (0..FB_BINS)
            .map(|i| {
                fft_mel
                    .iter()
                    .map(|f| {
                        let down = (f - pts[i]) / (pts[i + 1] - pts[i]);
                        let up = (pts[i + 2] - f) / (pts[i + 2] - pts[i + 1]);
                        0f64.max(down.min(up)) as f32
                    })
                    .collect()
            })
            .collect();
        // Symmetric Hamming of 400.
        let window = (0..FRAME_LEN)
            .map(|i| 0.54 - 0.46 * (i as f64 * 2.0 * std::f64::consts::PI / (FRAME_LEN - 1) as f64).cos())
            .collect();
        let fft = FftPlanner::new().plan_fft_forward(N_FFT);
        Diarizer { seg, emb, emb_input, filters, window, fft, prof: [0.0; 3], n_embeds: 0 }
    }

    /// The local voices of a stretch of audio (16 kHz), in seconds from its start.
    pub fn run(&mut self, audio: &[f32]) -> Result<Vec<Item>, Error> {
        let mut items = Vec::new();
        let n_win = audio.len().div_ceil(WIN);
        for w in 0..n_win {
            let off = w * WIN;
            let chunk = &audio[off..(off + WIN).min(audio.len())];
            if chunk.len() < SR {
                continue;
            }
            let off_s = off as f64 / SR as f64;
            let mut local: [Vec<(f64, f64)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
            let t = std::time::Instant::now();
            let runs = self.segment(chunk)?;
            self.prof[0] += t.elapsed().as_secs_f64() * 1000.0;
            for (id, start, end) in runs {
                if (1..=3).contains(&id) {
                    local[id - 1].push((off_s + start, off_s + end));
                }
            }
            for iv_all in local {
                let iv: Vec<(f64, f64)> = iv_all.into_iter().filter(|(a, b)| b - a >= 0.2).collect();
                let dur: f64 = iv.iter().map(|(a, b)| b - a).sum();
                if dur < 0.3 {
                    continue;
                }
                let vec = if dur >= 1.0 {
                    let mut cat = Vec::new();
                    for (a, b) in &iv {
                        let (s, e) = ((a * SR as f64).round() as usize, (b * SR as f64).round() as usize);
                        cat.extend_from_slice(&audio[s.min(audio.len())..e.min(audio.len())]);
                    }
                    Some(self.embed(&cat)?)
                } else {
                    None
                };
                items.push(Item { intervals: iv, dur, vec });
            }
        }
        Ok(items)
    }

    /// (powerset class, start s, end s) runs of one window.
    fn segment(&mut self, chunk: &[f32]) -> Result<Vec<(usize, f64, f64)>, Error> {
        let n = chunk.len();
        let outs = self.seg.run(ort::inputs![
            "input_values" => Tensor::from_array(([1usize, 1, n], chunk.to_vec()))?,
        ])?;
        let (shape, logits) = outs[0].try_extract_tensor::<f32>()?;
        let (frames, classes) = (shape[1] as usize, shape[2] as usize);
        let ratio = n as f64 / ((n as f64 - SEG_OFFSET) / SEG_STEP) / SR as f64;
        let mut runs: Vec<(usize, usize, usize)> = Vec::new();
        for i in 0..frames {
            let row = &logits[i * classes..(i + 1) * classes];
            // softmax keeps the order, so the arg-max of the logits is the same
            let mut id = 0;
            for (k, v) in row.iter().enumerate() {
                if *v > row[id] {
                    id = k;
                }
            }
            match runs.last_mut() {
                Some(r) if r.0 == id => r.2 = i + 1,
                _ => runs.push((id, i, i + 1)),
            }
        }
        Ok(runs.into_iter().map(|(id, s, e)| (id, s as f64 * ratio, e as f64 * ratio)).collect())
    }

    /// Unit-length voice fingerprint.
    fn embed(&mut self, audio: &[f32]) -> Result<Vec<f32>, Error> {
        let t = std::time::Instant::now();
        let (feats, frames) = self.fbank(audio);
        self.prof[1] += t.elapsed().as_secs_f64() * 1000.0;
        let t = std::time::Instant::now();
        self.n_embeds += 1;
        let outs = self.emb.run(ort::inputs![
            self.emb_input.as_str() => Tensor::from_array(([1usize, frames, FB_BINS], feats))?,
        ])?;
        let (_, v) = outs[0].try_extract_tensor::<f32>()?;
        self.prof[2] += t.elapsed().as_secs_f64() * 1000.0;
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        let norm = if norm > 0.0 { norm } else { 1.0 };
        Ok(v.iter().map(|x| x / norm).collect())
    }

    /// Kaldi-style log-mel fbank, [frames × 80], minus the mean of each bin.
    fn fbank(&self, audio: &[f32]) -> (Vec<f32>, usize) {
        let wave: Vec<f32> = audio.iter().map(|x| x * 32768.0).collect();
        let mut frames = if wave.len() >= FRAME_LEN { 1 + (wave.len() - FRAME_LEN) / HOP } else { 0 };
        let real_frames = frames;
        frames = frames.max(MIN_FRAMES);
        let bins = N_FFT / 2 + 1;
        let mut out = vec![0f32; frames * FB_BINS];
        let mut input = vec![0f64; FRAME_LEN];
        let mut buf = vec![Complex::new(0f64, 0f64); N_FFT];
        let mut scratch = vec![Complex::new(0f64, 0f64); self.fft.get_inplace_scratch_len()];
        let mut power = vec![0f32; bins];
        for i in 0..frames {
            if i < real_frames {
                let off = i * HOP;
                for j in 0..FRAME_LEN {
                    input[j] = f64::from(wave[off + j]);
                }
                let mean = input.iter().sum::<f64>() / FRAME_LEN as f64;
                for v in input.iter_mut() {
                    *v -= mean;
                }
                for j in (1..FRAME_LEN).rev() {
                    input[j] -= 0.97 * input[j - 1];
                }
                input[0] *= 1.0 - 0.97;
                for (k, c) in buf.iter_mut().enumerate() {
                    *c = Complex::new(if k < FRAME_LEN { input[k] * self.window[k] } else { 0.0 }, 0.0);
                }
                self.fft.process_with_scratch(&mut buf, &mut scratch);
                for (j, p) in power.iter_mut().enumerate() {
                    *p = buf[j].norm_sqr() as f32;
                }
            } else {
                power.iter_mut().for_each(|p| *p = 0.0);
            }
            for (m, f) in self.filters.iter().enumerate() {
                let v: f32 = f.iter().zip(&power).map(|(a, b)| a * b).sum();
                out[i * FB_BINS + m] = v.max(MEL_FLOOR).ln();
            }
        }
        for m in 0..FB_BINS {
            let mean = (0..frames).map(|i| out[i * FB_BINS + m]).sum::<f32>() / frames as f32;
            for i in 0..frames {
                out[i * FB_BINS + m] -= mean;
            }
        }
        (out, frames)
    }
}

fn dot(a: &[f32], b: &[f32]) -> f64 {
    a.iter().zip(b).map(|(x, y)| f64::from(*x) * f64::from(*y)).sum()
}

/// Average-link grouping until no two groups are more alike than `thr`, then
/// tiny "speakers" (under 4 s or 3% of the talk) are folded into the most
/// similar one. Speakers are numbered by first appearance.
pub fn cluster(items: &[Item], thr: f32) -> (Vec<Turn>, usize) {
    let idx: Vec<usize> = (0..items.len()).filter(|i| items[*i].vec.is_some()).collect();
    if idx.is_empty() {
        return (Vec::new(), 0);
    }
    let vec = |i: usize| items[idx[i]].vec.as_deref().unwrap_or(&[]);
    // For groups a < b still standing, sum[a][b] adds up the likeness of every
    // pair between them, so a merge costs one row instead of all pairs again.
    let mut sum: Vec<Vec<f64>> = (0..idx.len()).map(|a| (0..idx.len()).map(|b| dot(vec(a), vec(b))).collect()).collect();
    let n = idx.len();
    let mut groups: Vec<Vec<usize>> = (0..n).map(|a| vec![a]).collect();
    let like = |sum: &[Vec<f64>], groups: &[Vec<usize>], a: usize, b: usize| sum[a][b] / (groups[a].len() * groups[b].len()) as f64;
    // The most alike later group of each group (the first one when equal).
    let best_of = |sum: &[Vec<f64>], groups: &[Vec<usize>], a: usize| {
        let mut best = (-2f64, usize::MAX);
        for b in a + 1..n {
            if !groups[b].is_empty() {
                let s = like(sum, groups, a, b);
                if s > best.0 {
                    best = (s, b);
                }
            }
        }
        best
    };
    let mut best: Vec<(f64, usize)> = (0..n).map(|a| best_of(&sum, &groups, a)).collect();
    // Puts group b into group a; b stays behind empty.
    let merge = |sum: &mut [Vec<f64>], groups: &mut [Vec<usize>], a: usize, b: usize| {
        let gone = std::mem::take(&mut groups[b]);
        groups[a].extend(gone);
        for c in 0..n {
            if c != a && !groups[c].is_empty() {
                let s = sum[a][c] + sum[b][c];
                sum[a][c] = s;
                sum[c][a] = s;
            }
        }
    };
    loop {
        let (mut top, mut a) = (-2f64, usize::MAX);
        for (i, b) in best.iter().enumerate() {
            if !groups[i].is_empty() && b.0 > top {
                top = b.0;
                a = i;
            }
        }
        if a == usize::MAX || top < f64::from(thr) {
            break;
        }
        let b = best[a].1;
        merge(&mut sum, &mut groups, a, b);
        best[a] = best_of(&sum, &groups, a);
        for i in (0..b).filter(|i| *i != a) {
            if groups[i].is_empty() {
                continue;
            }
            if best[i].1 == b || best[i].1 == a {
                best[i] = best_of(&sum, &groups, i);
            } else if i < a {
                let s = like(&sum, &groups, i, a);
                if s > best[i].0 || (s == best[i].0 && a < best[i].1) {
                    best[i] = (s, a);
                }
            }
        }
    }
    let dur_of = |g: &[usize]| g.iter().map(|a| items[idx[*a]].dur).sum::<f64>();
    let total: f64 = groups.iter().map(|g| dur_of(g)).sum();
    let min_dur = 4f64.max(0.03 * total);
    loop {
        let standing: Vec<usize> = (0..n).filter(|g| !groups[*g].is_empty()).collect();
        let mut si: Option<usize> = None;
        for &i in &standing {
            if dur_of(&groups[i]) < min_dur && si.is_none_or(|s| dur_of(&groups[i]) < dur_of(&groups[s])) {
                si = Some(i);
            }
        }
        let Some(si) = si.filter(|_| standing.len() > 1) else { break };
        let (mut bj, mut bs) = (usize::MAX, -2f64);
        for &j in standing.iter().filter(|j| **j != si) {
            let s = like(&sum, &groups, si, j);
            if s > bs {
                bs = s;
                bj = j;
            }
        }
        if bj == usize::MAX {
            break;
        }
        merge(&mut sum, &mut groups, bj, si);
    }
    groups.retain(|g| !g.is_empty());
    let mut label: Vec<Option<usize>> = vec![None; items.len()];
    for (gi, g) in groups.iter().enumerate() {
        for a in g {
            label[idx[*a]] = Some(gi);
        }
    }
    let first_t: Vec<f64> = groups
        .iter()
        .map(|g| g.iter().map(|a| items[idx[*a]].intervals[0].0).fold(f64::INFINITY, f64::min))
        .collect();
    let mut order: Vec<usize> = (0..groups.len()).collect();
    order.sort_by(|a, b| first_t[*a].total_cmp(&first_t[*b]));
    let mut remap = vec![0; groups.len()];
    for (n, g) in order.iter().enumerate() {
        remap[*g] = n;
    }
    for l in label.iter_mut().flatten() {
        *l = remap[*l];
    }
    // Short voices without a fingerprint: the speaker nearest in time.
    let mid = |it: &Item| (it.intervals[0].0 + it.intervals[it.intervals.len() - 1].1) / 2.0;
    for i in 0..items.len() {
        if label[i].is_some() {
            continue;
        }
        let mut bd = 1e9;
        for j in 0..items.len() {
            if items[j].vec.is_some() && (mid(&items[j]) - mid(&items[i])).abs() < bd {
                bd = (mid(&items[j]) - mid(&items[i])).abs();
                label[i] = label[j];
            }
        }
    }
    let mut timeline: Vec<Turn> = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let Some(spk) = label[i] else { continue };
        for (a, b) in &it.intervals {
            timeline.push(Turn { start: *a, end: *b, spk });
        }
    }
    timeline.sort_by(|a, b| a.start.total_cmp(&b.start));
    (timeline, groups.len())
}

/// The speaker talking at `t`, or the nearest within 1.5 s.
pub fn speaker_at(timeline: &[Turn], t: f64) -> Option<usize> {
    let (mut best, mut bd) = (None, 1.5);
    for s in timeline {
        if t >= s.start && t <= s.end {
            return Some(s.spk);
        }
        let d = if t < s.start { s.start - t } else { t - s.end };
        if d < bd {
            bd = d;
            best = Some(s.spk);
        }
    }
    best
}

pub struct StrayLine {
    pub speaker: Option<usize>,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

const ANSWERS: &str = "ja jaja nein nei doch genau gut okay ok klar eben stimmt richtig mhm mm hm aha ah oh \
oui ouais non si voilà exact exactement bien d'accord yes yeah yep no right sure exactly sì certo esatto esattamente va bene";

fn sentence_end(s: &str) -> bool {
    let t = s.trim_end_matches(['"', '\'', '”', '’', '»', ')', ']']);
    t.ends_with(['.', '!', '?', '…'])
}

fn starts_lower(s: &str) -> bool {
    s.chars().next().is_some_and(char::is_lowercase)
}

/// One or two words left with the next speaker at a sentence's end go back
/// to the sentence they finish (notizli.ch's `attachStrays`).
pub fn attach_strays(pieces: &[StrayLine]) -> Vec<Option<usize>> {
    let answers: Vec<&str> = ANSWERS.split(' ').collect();
    let mut out: Vec<Option<usize>> = Vec::with_capacity(pieces.len());
    for (i, p) in pieces.iter().enumerate() {
        let text = p.text.trim();
        let words: Vec<&str> = text.split_whitespace().collect();
        let is_answer = words.iter().any(|w| {
            let bare: String = w.to_lowercase().chars().filter(|c| c.is_alphabetic() || *c == '\'').collect();
            answers.contains(&bare.as_str())
        });
        let stray = match (i.checked_sub(1).map(|k| (&pieces[k], out[k])), pieces.get(i + 1)) {
            (Some((prev, prev_spk)), next) => {
                let pt = prev.text.trim();
                prev_spk != p.speaker
                    && words.len() <= 2
                    && p.start - prev.end < 0.1
                    && starts_lower(text)
                    && !sentence_end(pt)
                    && !pt.ends_with([',', ';', ':'])
                    && (sentence_end(text) || !next.is_some_and(|n| n.speaker == p.speaker && starts_lower(n.text.trim())))
                    && !is_answer
            }
            _ => false,
        };
        out.push(if stray { out[i - 1] } else { p.speaker });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same grouping, comparing every pair again at each step (as the
    /// website does): slow, but easy to check.
    fn cluster_plainly(items: &[Item], thr: f32) -> (Vec<Turn>, usize) {
        let idx: Vec<usize> = (0..items.len()).filter(|i| items[*i].vec.is_some()).collect();
        if idx.is_empty() {
            return (Vec::new(), 0);
        }
        let vec = |i: usize| items[idx[i]].vec.as_deref().unwrap_or(&[]);
        let sim: Vec<Vec<f64>> = (0..idx.len()).map(|a| (0..idx.len()).map(|b| dot(vec(a), vec(b))).collect()).collect();
        let mut groups: Vec<Vec<usize>> = (0..idx.len()).map(|a| vec![a]).collect();
        let gsim = |g: &[usize], h: &[usize]| {
            let mut s = 0f64;
            for a in g {
                for b in h {
                    s += sim[*a][*b];
                }
            }
            s / (g.len() * h.len()) as f64
        };
        while groups.len() > 1 {
            let (mut best, mut bi, mut bj) = (-2f64, 0, 1);
            for i in 0..groups.len() {
                for j in i + 1..groups.len() {
                    let s = gsim(&groups[i], &groups[j]);
                    if s > best {
                        best = s;
                        bi = i;
                        bj = j;
                    }
                }
            }
            if best < f64::from(thr) {
                break;
            }
            let g = groups.remove(bj);
            groups[bi].extend(g);
        }
        let dur_of = |g: &[usize]| g.iter().map(|a| items[idx[*a]].dur).sum::<f64>();
        let total: f64 = groups.iter().map(|g| dur_of(g)).sum();
        let min_dur = 4f64.max(0.03 * total);
        while groups.len() > 1 {
            let mut si: Option<usize> = None;
            for (i, g) in groups.iter().enumerate() {
                if dur_of(g) < min_dur && si.is_none_or(|s| dur_of(g) < dur_of(&groups[s])) {
                    si = Some(i);
                }
            }
            let Some(si) = si else { break };
            let (mut bj, mut bs) = (usize::MAX, -2f64);
            for (j, g) in groups.iter().enumerate() {
                if j == si {
                    continue;
                }
                let s = gsim(&groups[si], g);
                if s > bs {
                    bs = s;
                    bj = j;
                }
            }
            let g = groups.remove(si);
            let bj = if bj > si { bj - 1 } else { bj };
            groups[bj].extend(g);
        }
        let mut label: Vec<Option<usize>> = vec![None; items.len()];
        for (gi, g) in groups.iter().enumerate() {
            for a in g {
                label[idx[*a]] = Some(gi);
            }
        }
        let first_t: Vec<f64> = groups
            .iter()
            .map(|g| g.iter().map(|a| items[idx[*a]].intervals[0].0).fold(f64::INFINITY, f64::min))
            .collect();
        let mut order: Vec<usize> = (0..groups.len()).collect();
        order.sort_by(|a, b| first_t[*a].total_cmp(&first_t[*b]));
        let mut remap = vec![0; groups.len()];
        for (n, g) in order.iter().enumerate() {
            remap[*g] = n;
        }
        for l in label.iter_mut().flatten() {
            *l = remap[*l];
        }
        // Short voices without a fingerprint: the speaker nearest in time.
        let mid = |it: &Item| (it.intervals[0].0 + it.intervals[it.intervals.len() - 1].1) / 2.0;
        for i in 0..items.len() {
            if label[i].is_some() {
                continue;
            }
            let mut bd = 1e9;
            for j in 0..items.len() {
                if items[j].vec.is_some() && (mid(&items[j]) - mid(&items[i])).abs() < bd {
                    bd = (mid(&items[j]) - mid(&items[i])).abs();
                    label[i] = label[j];
                }
            }
        }
        let mut timeline: Vec<Turn> = Vec::new();
        for (i, it) in items.iter().enumerate() {
            let Some(spk) = label[i] else { continue };
            for (a, b) in &it.intervals {
                timeline.push(Turn { start: *a, end: *b, spk });
            }
        }
        timeline.sort_by(|a, b| a.start.total_cmp(&b.start));
        (timeline, groups.len())
    }

    #[test]
    fn grouping_matches_comparing_every_pair() {
        let mut seed = 7u64;
        let mut r = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 2000) as f32 / 1000.0 - 1.0
        };
        for round in 0..60usize {
            let n = 1 + round * 3;
            let noise = 0.4 + (round % 8) as f32 * 0.3;
            let voices: Vec<Vec<f32>> = (0..1 + round % 6).map(|_| (0..16).map(|_| r()).collect()).collect();
            let items: Vec<Item> = (0..n)
                .map(|i| {
                    let mut v: Vec<f32> = voices[(i * 7 + i / 5) % voices.len()].iter().map(|x| x + noise * r()).collect();
                    let l = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                    v.iter_mut().for_each(|x| *x /= l);
                    let t = i as f64 * 5.0;
                    let dur = 0.5 + f64::from(r().abs()) * 4.0;
                    Item { intervals: vec![(t, t + dur)], dur, vec: (i % 9 != 4).then_some(v) }
                })
                .collect();
            let show = |(t, n): (Vec<Turn>, usize)| (t.iter().map(|t| format!("{:.2} {:.2} {}", t.start, t.end, t.spk)).collect::<Vec<_>>(), n);
            assert_eq!(show(cluster(&items, 0.5)), show(cluster_plainly(&items, 0.5)), "round {round}, {n} pieces");
        }
    }
}
