//! Log-mel features for Parakeet, computed exactly like parakeet.js's
//! `JsPreprocessor` (which notizli.ch runs in the browser): NeMo's
//! AudioToMelSpectrogramPreprocessor with 128 Slaney mel bins, 25 ms Hann
//! window, 10 ms hop, pre-emphasis 0.97, per-feature normalisation.
//!
//! Same arithmetic as the browser (f64 FFT, f32 power and output), so the
//! encoder sees the same numbers and the text matches.

use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

pub const N_MELS: usize = 128;
const SAMPLE_RATE: f64 = 16_000.0;
const N_FFT: usize = 512;
const WIN_LENGTH: usize = 400;
pub const HOP_LENGTH: usize = 160;
const PREEMPH: f64 = 0.97;
const LOG_ZERO_GUARD: f64 = 5.960_464_477_539_063e-8; // 2^-24
const N_FREQ_BINS: usize = N_FFT / 2 + 1;

// Slaney mel scale (torchaudio.functional.melscale_fbanks).
const F_SP: f64 = 200.0 / 3.0;
const MIN_LOG_HZ: f64 = 1000.0;
const MIN_LOG_MEL: f64 = MIN_LOG_HZ / F_SP;

fn log_step() -> f64 {
    6.4f64.ln() / 27.0
}

fn hz_to_mel(f: f64) -> f64 {
    if f >= MIN_LOG_HZ {
        MIN_LOG_MEL + (f / MIN_LOG_HZ).ln() / log_step()
    } else {
        f / F_SP
    }
}

fn mel_to_hz(m: f64) -> f64 {
    if m >= MIN_LOG_MEL {
        MIN_LOG_HZ * (log_step() * (m - MIN_LOG_MEL)).exp()
    } else {
        m * F_SP
    }
}

pub struct Mel {
    /// [N_MELS × N_FREQ_BINS], row-major.
    fb: Vec<f32>,
    /// Non-zero range of each filter: (start, end exclusive).
    bounds: Vec<(usize, usize)>,
    window: Vec<f64>,
    fft: Arc<dyn Fft<f64>>,
}

impl Default for Mel {
    fn default() -> Self {
        Self::new()
    }
}

impl Mel {
    pub fn new() -> Self {
        let f_max = SAMPLE_RATE / 2.0;
        let all: Vec<f64> = (0..N_FREQ_BINS).map(|i| f_max * i as f64 / (N_FREQ_BINS - 1) as f64).collect();
        let (mel_min, mel_max) = (hz_to_mel(0.0), hz_to_mel(f_max));
        let n_points = N_MELS + 2;
        let f_pts: Vec<f64> =
            (0..n_points).map(|i| mel_to_hz(mel_min + (mel_max - mel_min) * i as f64 / (n_points - 1) as f64)).collect();
        let f_diff: Vec<f64> = f_pts.windows(2).map(|w| w[1] - w[0]).collect();
        let mut fb = vec![0f32; N_MELS * N_FREQ_BINS];
        for m in 0..N_MELS {
            let enorm = 2.0 / (f_pts[m + 2] - f_pts[m]);
            for (k, f) in all.iter().enumerate() {
                let down = (f - f_pts[m]) / f_diff[m];
                let up = (f_pts[m + 2] - f) / f_diff[m + 1];
                fb[m * N_FREQ_BINS + k] = (0f64.max(down.min(up)) * enorm) as f32;
            }
        }
        let bounds = (0..N_MELS)
            .map(|m| {
                let row = &fb[m * N_FREQ_BINS..(m + 1) * N_FREQ_BINS];
                match (row.iter().position(|v| *v > 0.0), row.iter().rposition(|v| *v > 0.0)) {
                    (Some(s), Some(e)) => (s, e + 1),
                    _ => (0, 0),
                }
            })
            .collect();
        // Symmetric Hann of 400 samples, zero-padded to 512.
        let pad = (N_FFT - WIN_LENGTH) / 2;
        let mut window = vec![0f64; N_FFT];
        for n in 0..WIN_LENGTH {
            window[pad + n] = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * n as f64 / (WIN_LENGTH - 1) as f64).cos());
        }
        let fft = FftPlanner::new().plan_fft_forward(N_FFT);
        Mel { fb, bounds, window, fft }
    }

    /// Normalised features, [N_MELS × frames] row-major, and the frame count
    /// (one frame per 10 ms).
    pub fn features(&self, audio: &[f32]) -> (Vec<f32>, usize) {
        let n = audio.len();
        let frames = n / HOP_LENGTH;
        if frames == 0 {
            return (Vec::new(), 0);
        }
        let pad = N_FFT / 2;
        let mut padded = vec![0f64; n + 2 * pad];
        padded[pad] = f64::from(audio[0]);
        for i in 1..n {
            padded[pad + i] = (f64::from(audio[i]) - PREEMPH * f64::from(audio[i - 1])) as f32 as f64;
        }
        let mut raw = vec![0f32; N_MELS * frames];
        let mut buf = vec![Complex::new(0f64, 0f64); N_FFT];
        let mut scratch = vec![Complex::new(0f64, 0f64); self.fft.get_inplace_scratch_len()];
        let mut power = [0f32; N_FREQ_BINS];
        for t in 0..frames {
            let off = t * HOP_LENGTH;
            for (k, c) in buf.iter_mut().enumerate() {
                *c = Complex::new(padded[off + k] * self.window[k], 0.0);
            }
            self.fft.process_with_scratch(&mut buf, &mut scratch);
            for (k, p) in power.iter_mut().enumerate() {
                *p = buf[k].norm_sqr() as f32;
            }
            for m in 0..N_MELS {
                let (s, e) = self.bounds[m];
                let row = &self.fb[m * N_FREQ_BINS..];
                let mut v = 0f64;
                for k in s..e {
                    v += f64::from(power[k]) * f64::from(row[k]);
                }
                raw[m * frames + t] = (v + LOG_ZERO_GUARD).ln() as f32;
            }
        }
        for m in 0..N_MELS {
            let row = &mut raw[m * frames..(m + 1) * frames];
            let mean = row.iter().map(|v| f64::from(*v)).sum::<f64>() / frames as f64;
            let var = row.iter().map(|v| (f64::from(*v) - mean).powi(2)).sum::<f64>();
            let inv = if frames > 1 { 1.0 / ((var / (frames - 1) as f64).sqrt() + 1e-5) } else { 0.0 };
            for v in row.iter_mut() {
                *v = ((f64::from(*v) - mean) * inv) as f32;
            }
        }
        (raw, frames)
    }
}
