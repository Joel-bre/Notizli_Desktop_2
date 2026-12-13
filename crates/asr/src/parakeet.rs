//! Parakeet TDT 0.6B (NVIDIA's multilingual v3, or Flurin17's Swiss German
//! fine-tune): encoder + decoder/joiner, greedy TDT decoding. Port of
//! parakeet.js 1.4.4 (`ParakeetModel.transcribe`) plus notizli.ch's worker
//! (`src/lib/browserAsr/asr.worker.ts`): silence in front to a multiple of
//! 5 s, and the Unicode-aware decode fix.

use std::path::Path;

use ort::session::Session;
use ort::value::Tensor;

use crate::mel::{Mel, N_MELS};
use crate::{Error, SR};

const PRED_HIDDEN: usize = 640;
const PRED_LAYERS: usize = 2;
const MAX_TOKENS_PER_STEP: usize = 10;
/// Seconds per encoder frame: subsampling 8 × 10 ms.
const TIME_STRIDE: f64 = 0.08;
/// Every piece is filled up with silence in front to a multiple of this.
const PAD_STEP_S: usize = 5;

#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Transcript {
    pub text: String,
    pub words: Vec<Word>,
}

pub struct Vocab {
    tokens: Vec<String>,
    blank: usize,
}

impl Vocab {
    pub fn load(path: &Path) -> Result<Vocab, Error> {
        let text = std::fs::read_to_string(path)?;
        let mut tokens: Vec<String> = Vec::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let mut it = line.split_whitespace();
            let (Some(tok), Some(id)) = (it.next(), it.next()) else { continue };
            let Ok(id) = id.parse::<usize>() else { continue };
            if tokens.len() <= id {
                tokens.resize(id + 1, String::new());
            }
            tokens[id] = tok.to_string();
        }
        let blank = tokens.iter().position(|t| t == "<blk>").unwrap_or(1024);
        Ok(Vocab { tokens, blank })
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Text of a token sequence. notizli.ch's fixed decode: no space before
    /// anything that is not a letter, digit or space (Unicode-aware, so words
    /// starting with ä ö ü é à keep their space).
    pub fn decode(&self, ids: &[usize]) -> String {
        let joined: String = ids
            .iter()
            .filter(|id| **id != self.blank)
            .filter_map(|id| self.tokens.get(*id))
            .map(|t| t.replace('\u{2581}', " "))
            .collect();
        tidy(&joined)
    }
}

/// Leading space off, no space before punctuation, single spaces.
pub fn tidy(s: &str) -> String {
    let chars: Vec<char> = s.trim_start().chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let next = chars.get(j);
            let before_punct = next.is_some_and(|c| !c.is_alphanumeric() && !c.is_whitespace());
            if !before_punct && next.is_some() {
                out.push(' ');
            }
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out.trim().to_string()
}

pub struct Parakeet {
    encoder: Session,
    decoder: Session,
    vocab: Vocab,
    mel: Mel,
}

impl Parakeet {
    pub fn new(encoder: Session, decoder: Session, vocab: Vocab) -> Parakeet {
        Parakeet { encoder, decoder, vocab, mel: Mel::new() }
    }

    /// One piece of speech (16 kHz mono). Word times are in seconds from the
    /// start of `audio`.
    pub fn transcribe(&mut self, audio: &[f32]) -> Result<Transcript, Error> {
        // Silence goes before the speech: with silence after it the model
        // sometimes returns nothing; fewer distinct lengths also run faster.
        let step = PAD_STEP_S * SR;
        let len = audio.len().div_ceil(step) * step;
        let pad = len - audio.len();
        let mut padded = vec![0f32; len];
        padded[pad..].copy_from_slice(audio);
        let pad_s = pad as f64 / SR as f64;
        let mut t = self.run(&padded)?;
        if std::env::var_os("NOTIZLI_ASR_DEBUG").is_some() {
            eprintln!("piece {:.1} s -> {} words", audio.len() as f64 / SR as f64, t.words.len());
        }
        for w in &mut t.words {
            w.start = (w.start - pad_s).max(0.0);
            w.end = (w.end - pad_s).max(0.0);
        }
        Ok(t)
    }

    fn run(&mut self, audio: &[f32]) -> Result<Transcript, Error> {
        let (features, frames) = self.mel.features(audio);
        if frames == 0 {
            return Ok(Transcript::default());
        }
        let (enc, d, t_enc) = {
            let outs = self.encoder.run(ort::inputs![
                "audio_signal" => Tensor::from_array(([1usize, N_MELS, frames], features))?,
                "length" => Tensor::from_array(([1usize], vec![frames as i64]))?,
            ])?;
            let (shape, data) = outs["outputs"].try_extract_tensor::<f32>()?;
            let (d, t_enc) = (shape[1] as usize, shape[2] as usize);
            // [1, D, T] -> [T, D]
            let mut tr = vec![0f32; d * t_enc];
            for t in 0..t_enc {
                for k in 0..d {
                    tr[t * d + k] = data[k * t_enc + t];
                }
            }
            (tr, d, t_enc)
        };
        debug_mem("after encoder");

        let vocab_n = self.vocab.len();
        let zero = vec![0f32; PRED_LAYERS * PRED_HIDDEN];
        let (mut s1, mut s2) = (zero.clone(), zero);
        let mut ids: Vec<usize> = Vec::new();
        let mut times: Vec<(f64, f64)> = Vec::new();
        let mut emitted = 0;
        let mut t = 0usize;
        while t < t_enc {
            let prev = ids.last().copied().unwrap_or(self.vocab.blank);
            let frame = enc[t * d..(t + 1) * d].to_vec();
            let outs = self.decoder.run(ort::inputs![
                "encoder_outputs" => Tensor::from_array(([1usize, d, 1], frame))?,
                "targets" => Tensor::from_array(([1usize, 1], vec![prev as i32]))?,
                "target_length" => Tensor::from_array(([1usize], vec![1i32]))?,
                "input_states_1" => Tensor::from_array(([PRED_LAYERS, 1, PRED_HIDDEN], s1.clone()))?,
                "input_states_2" => Tensor::from_array(([PRED_LAYERS, 1, PRED_HIDDEN], s2.clone()))?,
            ])?;
            let (_, logits) = outs["outputs"].try_extract_tensor::<f32>()?;
            let (tok, dur) = logits.split_at(vocab_n.min(logits.len()));
            let best = argmax(tok);
            let step = if dur.is_empty() { 0 } else { argmax(dur) };
            if best != self.vocab.blank {
                let (_, n1) = outs["output_states_1"].try_extract_tensor::<f32>()?;
                let (_, n2) = outs["output_states_2"].try_extract_tensor::<f32>()?;
                s1.copy_from_slice(n1);
                s2.copy_from_slice(n2);
                ids.push(best);
                let end = t_enc.min(t + step.max(1));
                times.push((t as f64 * TIME_STRIDE, end as f64 * TIME_STRIDE));
                emitted += 1;
            }
            if step > 0 {
                t += step;
                emitted = 0;
            } else if best == self.vocab.blank || emitted >= MAX_TOKENS_PER_STEP {
                t += 1;
                emitted = 0;
            }
        }

        debug_mem("after decoder");
        let text = self.vocab.decode(&ids);
        let mut words: Vec<Word> = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            let raw = &self.vocab.tokens[*id];
            if *id == self.vocab.blank {
                continue;
            }
            let (s, e) = times[i];
            match raw.strip_prefix('\u{2581}') {
                Some(clean) => words.push(Word { text: clean.to_string(), start: round3(s), end: round3(e) }),
                None => match words.last_mut() {
                    Some(w) => {
                        w.text.push_str(raw);
                        w.end = round3(e);
                    }
                    // parakeet.js starts such a word at 0 (rare: only a first token without ▁).
                    None => words.push(Word { text: raw.clone(), start: 0.0, end: round3(e) }),
                },
            }
        }
        words.retain(|w| !w.text.is_empty());
        Ok(Transcript { text, words })
    }
}

fn debug_mem(what: &str) {
    if std::env::var_os("NOTIZLI_ASR_DEBUG").is_none() {
        return;
    }
    let mut sys = sysinfo::System::new();
    if let Ok(pid) = sysinfo::get_current_pid() {
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
        if let Some(p) = sys.process(pid) {
            eprintln!("  {what}: {} MB", p.memory() / 1_000_000);
        }
    }
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn argmax(v: &[f32]) -> usize {
    let mut best = 0;
    let mut max = f32::NEG_INFINITY;
    for (i, x) in v.iter().enumerate() {
        if *x > max {
            max = *x;
            best = i;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::tidy;

    #[test]
    fn tidy_keeps_space_before_umlauts_and_drops_it_before_punctuation() {
        assert_eq!(tidy(" wurde über den Text ."), "wurde über den Text.");
        assert_eq!(tidy("il va à Paris , oui"), "il va à Paris, oui");
        assert_eq!(tidy("  a   b "), "a b");
    }
}
