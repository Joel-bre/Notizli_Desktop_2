//! Silero VAD v5 cuts a 16 kHz stream into sentences at pauses. Port of
//! notizli.ch's `src/lib/browserAsr/vad.ts`, with the same rules, so the
//! pieces the model hears are the same as in the browser.

use ort::session::Session;
use ort::value::Tensor;

use crate::{Error, SR};

const FRAME: usize = 512; // 32 ms
const CONTEXT: usize = 64;

#[derive(Clone, Debug)]
pub struct Segment {
    /// Seconds from the start of the recording.
    pub start: f64,
    pub end: f64,
    pub audio: Vec<f32>,
}

/// Cutting rules (`new Segmenter(cb, 600, 15, 0.5, softMaxS)` in session.ts).
#[derive(Clone, Copy, Debug)]
pub struct Rules {
    pub silence_ms: f64,
    pub max_seg_s: f64,
    pub threshold: f32,
    /// Past this length, cut at the next short breath (3 frames) instead of a full pause.
    pub soft_max_s: f64,
}

pub struct Segmenter {
    rules: Rules,
    state: Vec<f32>,
    context: [f32; CONTEXT],
    pending: Vec<f32>,
    /// Samples consumed so far.
    t: usize,
    pre: Vec<Vec<f32>>,
    speech: Option<Vec<Vec<f32>>>,
    speech_start: usize,
    silent_frames: usize,
    out: Vec<Segment>,
}

impl Segmenter {
    pub fn new(rules: Rules) -> Self {
        Segmenter {
            rules,
            state: vec![0.0; 2 * 128],
            context: [0.0; CONTEXT],
            pending: Vec::new(),
            t: 0,
            pre: Vec::new(),
            speech: None,
            speech_start: 0,
            silent_frames: 0,
            out: Vec::new(),
        }
    }

    /// Feeds 16 kHz mono samples; finished sentences are collected for [`Self::take`].
    pub fn push(&mut self, vad: &mut Session, samples: &[f32]) -> Result<(), Error> {
        self.pending.extend_from_slice(samples);
        let mut off = 0;
        while off + FRAME <= self.pending.len() {
            let frame: Vec<f32> = self.pending[off..off + FRAME].to_vec();
            let mut input = Vec::with_capacity(CONTEXT + FRAME);
            input.extend_from_slice(&self.context);
            input.extend_from_slice(&frame);
            self.context.copy_from_slice(&frame[FRAME - CONTEXT..]);
            let p = {
                let outs = vad.run(ort::inputs![
                    "input" => Tensor::from_array(([1usize, CONTEXT + FRAME], input))?,
                    "state" => Tensor::from_array(([2usize, 1, 128], self.state.clone()))?,
                    "sr" => Tensor::from_array(([1usize], vec![SR as i64]))?,
                ])?;
                let (_, st) = outs["stateN"].try_extract_tensor::<f32>()?;
                self.state.copy_from_slice(st);
                let (_, o) = outs["output"].try_extract_tensor::<f32>()?;
                o[0]
            };
            self.frame(frame, p);
            self.t += FRAME;
            off += FRAME;
        }
        self.pending.drain(..off);
        Ok(())
    }

    /// End of the stream: what is left becomes the last sentence.
    pub fn flush(&mut self) {
        self.emit();
    }

    pub fn take(&mut self) -> Vec<Segment> {
        std::mem::take(&mut self.out)
    }

    fn frame(&mut self, frame: Vec<f32>, p: f32) {
        let silence_frames = ((self.rules.silence_ms / 1000.0) * SR as f64 / FRAME as f64).ceil() as usize;
        let max_frames = ((self.rules.max_seg_s * SR as f64) / FRAME as f64).floor() as usize;
        let soft_frames = ((self.rules.soft_max_s * SR as f64) / FRAME as f64).floor() as usize;
        let Some(speech) = self.speech.as_mut() else {
            self.pre.push(frame);
            if self.pre.len() > 10 {
                self.pre.remove(0);
            }
            if p >= self.rules.threshold {
                self.speech_start = self.t - (self.pre.len() - 1) * FRAME;
                self.speech = Some(std::mem::take(&mut self.pre));
                self.silent_frames = 0;
            }
            return;
        };
        speech.push(frame);
        if p < self.rules.threshold - 0.15 {
            self.silent_frames += 1;
        } else {
            self.silent_frames = 0;
        }
        let n = speech.len();
        if self.silent_frames >= silence_frames || n >= max_frames || (n >= soft_frames && self.silent_frames >= 3) {
            self.emit();
        }
    }

    fn emit(&mut self) {
        let Some(frames) = self.speech.take() else { return };
        self.silent_frames = 0;
        // Too short to be words (a click, a cough).
        if frames.len() * FRAME < SR / 4 {
            return;
        }
        let audio: Vec<f32> = frames.concat();
        let start = self.speech_start as f64 / SR as f64;
        self.out.push(Segment { start, end: start + audio.len() as f64 / SR as f64, audio });
    }
}
