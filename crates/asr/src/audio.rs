//! Reads a recording into 16 kHz float channels: the app's own WebM/Opus files
//! (channel 0 = microphone, channel 1 = the call) or a WAV file.

use std::path::Path;

use rubato::{FftFixedInOut, Resampler};

use crate::{Error, SR};

/// One list of 16 kHz samples per channel.
pub struct Audio {
    pub channels: Vec<Vec<f32>>,
}

impl Audio {
    pub fn seconds(&self) -> f64 {
        self.channels.first().map_or(0.0, |c| c.len() as f64 / SR as f64)
    }

    /// All channels mixed down to one.
    pub fn mono(&self) -> Vec<f32> {
        let n = self.channels.len().max(1) as f32;
        let len = self.channels.iter().map(Vec::len).max().unwrap_or(0);
        let mut out = vec![0f32; len];
        for c in &self.channels {
            for (o, v) in out.iter_mut().zip(c) {
                *o += v / n;
            }
        }
        out
    }
}

pub fn load(path: &Path) -> Result<Audio, Error> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let (rate, channels) = match ext.as_str() {
        "wav" => read_wav(path)?,
        "webm" => read_webm(path)?,
        _ => return Err(Error::Audio(format!("can't read .{ext} files (WebM from the app, or WAV)"))),
    };
    let channels = if rate == SR { channels } else { resample(&channels, rate)? };
    Ok(Audio { channels })
}

fn read_wav(path: &Path) -> Result<(usize, Vec<Vec<f32>>), Error> {
    let mut r = hound::WavReader::open(path).map_err(|e| Error::Audio(e.to_string()))?;
    let spec = r.spec();
    let n = usize::from(spec.channels);
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().collect::<Result<_, _>>().map_err(|e| Error::Audio(e.to_string()))?,
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            r.samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<Result<_, _>>()
                .map_err(|e| Error::Audio(e.to_string()))?
        }
    };
    Ok((spec.sample_rate as usize, deinterleave(&samples, n)))
}

/// The app's WebM: decoded and brought to 16 kHz piece by piece, so a long
/// meeting never sits in memory at 48 kHz (2 h of stereo would be 2.7 GB).
#[cfg(feature = "opus")]
fn read_webm(path: &Path) -> Result<(usize, Vec<Vec<f32>>), Error> {
    let mut pieces = WebmPieces::open(path)?;
    let mut out = vec![Vec::new(); pieces.channels];
    while let Some(piece) = pieces.next()? {
        for (o, p) in out.iter_mut().zip(piece) {
            o.extend(p);
        }
    }
    Ok((SR, out))
}

/// The app's WebM as 16 kHz samples, about 10 s at a time: the decoded sound
/// of a 12-hour call would be 5.5 GB.
#[cfg(feature = "opus")]
pub struct WebmPieces {
    pub channels: usize,
    /// Length of the recording.
    pub seconds: f64,
    packets: std::vec::IntoIter<(u64, Vec<u8>)>,
    dec: opus::Decoder,
    conv: Option<Converter>,
    buf: Vec<f32>,
    expected_ms: u64,
    skip: usize,
}

#[cfg(feature = "opus")]
impl WebmPieces {
    pub fn open(path: &Path) -> Result<WebmPieces, Error> {
        let (ch, pre_skip, packets) = notizli_engine::webm::read_packets(path)?;
        let n = usize::from(ch.max(1));
        let layout = if n >= 2 { opus::Channels::Stereo } else { opus::Channels::Mono };
        Ok(WebmPieces {
            channels: n,
            seconds: packets.last().map_or(0.0, |(ts, _)| *ts as f64 / 1000.0),
            packets: packets.into_iter(),
            dec: opus::Decoder::new(48_000, layout).map_err(|e| Error::Audio(e.to_string()))?,
            conv: Some(Converter::new(48_000, n)?),
            buf: vec![0f32; 5760 * n],
            expected_ms: 0,
            skip: usize::from(pre_skip) * n,
        })
    }

    /// The next samples, one list per channel; None at the end.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Vec<Vec<f32>>>, Error> {
        let n = self.channels;
        let Some(conv) = self.conv.as_mut() else { return Ok(None) };
        let until = self.expected_ms + 10_000;
        for (ts, p) in self.packets.by_ref() {
            // A gap in the file (should not happen: the mixer writes silence) stays a gap in time.
            if ts > self.expected_ms + 40 {
                conv.push(&vec![0.0; ((ts - self.expected_ms) as usize * 48) * n])?;
            }
            let got = self.dec.decode_float(&p, &mut self.buf, false).map_err(|e| Error::Audio(e.to_string()))?;
            let frame = &self.buf[..got * n];
            let drop = self.skip.min(frame.len());
            self.skip -= drop;
            conv.push(&frame[drop..])?;
            self.expected_ms = ts + (got as u64 / 48);
            if self.expected_ms >= until {
                return Ok(Some(conv.ready()));
            }
        }
        self.conv.take().map(Converter::finish).transpose()
    }
}

/// Interleaved samples at `rate` in, one 16 kHz list per channel out; take
/// the output as it comes ([`Converter::ready`]) or all at the end.
pub struct Converter {
    r: FftFixedInOut<f32>,
    n: usize,
    pending: Vec<Vec<f32>>,
    out: Vec<Vec<f32>>,
    frames_in: u64,
    rate: usize,
    /// The resampler's delay is still at the front of `out`.
    delayed: bool,
    /// Samples per channel already handed out by `ready`.
    taken: usize,
}

impl Converter {
    pub fn new(rate: usize, n: usize) -> Result<Converter, Error> {
        let r = FftFixedInOut::<f32>::new(rate, SR, 1024, n).map_err(|e| Error::Audio(e.to_string()))?;
        Ok(Converter { r, n, pending: vec![Vec::new(); n], out: vec![Vec::new(); n], frames_in: 0, rate, delayed: true, taken: 0 })
    }

    pub fn push(&mut self, interleaved: &[f32]) -> Result<(), Error> {
        for frame in interleaved.chunks_exact(self.n) {
            for (c, v) in frame.iter().enumerate() {
                self.pending[c].push(*v);
            }
        }
        self.frames_in += (interleaved.len() / self.n) as u64;
        self.run()
    }

    fn run(&mut self) -> Result<(), Error> {
        loop {
            let need = self.r.input_frames_next();
            if self.pending[0].len() < need {
                break;
            }
            let chunk: Vec<Vec<f32>> = self.pending.iter_mut().map(|p| p.drain(..need).collect()).collect();
            let res = self.r.process(&chunk, None).map_err(|e| Error::Audio(e.to_string()))?;
            for (o, c) in self.out.iter_mut().zip(res) {
                o.extend_from_slice(&c);
            }
        }
        let delay = self.r.output_delay();
        if self.delayed && self.out[0].len() >= delay {
            for o in &mut self.out {
                o.drain(..delay);
            }
            self.delayed = false;
        }
        Ok(())
    }

    /// The 16 kHz samples ready so far, one list per channel.
    pub fn ready(&mut self) -> Vec<Vec<f32>> {
        if self.delayed {
            return vec![Vec::new(); self.n];
        }
        let out: Vec<Vec<f32>> = self.out.iter_mut().map(std::mem::take).collect();
        self.taken += out[0].len();
        out
    }

    /// End of the input: the rest, so that everything taken adds up to the input's length at 16 kHz.
    pub fn finish(mut self) -> Result<Vec<Vec<f32>>, Error> {
        let want = (self.frames_in * SR as u64 / self.rate as u64) as usize;
        // Feed silence until the delayed tail has come out.
        while self.delayed || self.taken + self.out[0].len() < want {
            let need = self.r.input_frames_next();
            for p in &mut self.pending {
                p.resize(need.max(p.len()), 0.0);
            }
            self.run()?;
        }
        let keep = want.saturating_sub(self.taken);
        for o in &mut self.out {
            o.truncate(keep);
        }
        Ok(self.out)
    }
}

#[cfg(not(feature = "opus"))]
fn read_webm(_path: &Path) -> Result<(usize, Vec<Vec<f32>>), Error> {
    Err(Error::Audio("built without the Opus decoder".into()))
}

fn deinterleave(samples: &[f32], n: usize) -> Vec<Vec<f32>> {
    let n = n.max(1);
    let mut out = vec![Vec::with_capacity(samples.len() / n); n];
    for frame in samples.chunks_exact(n) {
        for (c, v) in frame.iter().enumerate() {
            out[c].push(*v);
        }
    }
    out
}

/// Any rate to 16 kHz (FFT resampler; 48 kHz -> 16 kHz is an exact 3:1).
#[allow(dead_code)]
pub fn resample(channels: &[Vec<f32>], rate: usize) -> Result<Vec<Vec<f32>>, Error> {
    let n = channels.len();
    let len = channels.iter().map(Vec::len).max().unwrap_or(0);
    if n == 0 || len == 0 {
        return Ok(vec![Vec::new(); n]);
    }
    let mut r = FftFixedInOut::<f32>::new(rate, SR, 1024, n).map_err(|e| Error::Audio(e.to_string()))?;
    let delay = r.output_delay();
    let want = (len as u64 * SR as u64 / rate as u64) as usize;
    let mut out = vec![Vec::with_capacity(want + delay + 2048); n];
    let mut pos = 0;
    let mut chunk = vec![Vec::new(); n];
    // Past the end, feed silence until the delayed tail has come out.
    while out[0].len() < want + delay {
        let need = r.input_frames_next();
        for (c, ch) in chunk.iter_mut().enumerate() {
            ch.clear();
            let src = &channels[c];
            let end = (pos + need).min(src.len());
            if pos < end {
                ch.extend_from_slice(&src[pos..end]);
            }
            ch.resize(need, 0.0);
        }
        pos += need;
        let res = r.process(&chunk, None).map_err(|e| Error::Audio(e.to_string()))?;
        for (o, c) in out.iter_mut().zip(res) {
            o.extend_from_slice(&c);
        }
    }
    for o in &mut out {
        o.drain(..delay.min(o.len()));
        o.truncate(want);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_conversion_matches_converting_at_once() {
        // 3.3 s of a 440 Hz tone, stereo, 48 kHz.
        let n = 158_400;
        let left: Vec<f32> = (0..n).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5).collect();
        let right: Vec<f32> = left.iter().map(|v| v * 0.25).collect();
        let whole = resample(&[left.clone(), right.clone()], 48_000).unwrap();
        let mut c = Converter::new(48_000, 2).unwrap();
        let inter: Vec<f32> = left.iter().zip(&right).flat_map(|(a, b)| [*a, *b]).collect();
        for piece in inter.chunks(1_918) {
            c.push(piece).unwrap();
        }
        let streamed = c.finish().unwrap();
        assert_eq!(streamed[0].len(), n / 3);
        assert_eq!(streamed[0].len(), whole[0].len());
        let diff = streamed[0].iter().zip(&whole[0]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert!(diff < 1e-4, "{diff}");

        // Taking the output as it comes gives the same samples.
        let mut c = Converter::new(48_000, 2).unwrap();
        let mut got = vec![Vec::new(), Vec::new()];
        for piece in inter.chunks(9_600) {
            c.push(piece).unwrap();
            for (g, t) in got.iter_mut().zip(c.ready()) {
                g.extend(t);
            }
        }
        for (g, t) in got.iter_mut().zip(c.finish().unwrap()) {
            g.extend(t);
        }
        assert_eq!(got[0].len(), n / 3);
        assert_eq!(got[1], streamed[1]);
    }
}
