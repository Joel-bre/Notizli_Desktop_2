//! Transcription on this computer, for the "On this computer" choice: the
//! recording never leaves the machine, only the text is sent to notizli.ch.
//!
//! The same models and rules as notizli.ch's in-browser transcription
//! (`src/lib/browserAsr/` in the web app), run natively through ONNX Runtime:
//! - Parakeet TDT 0.6B v3 for "Any language", Flurin17's Swiss German
//!   Parakeet for "Swiss German" (the int8 "v2" files the website uses on the
//!   processor);
//! - Silero VAD v5 to cut at pauses;
//! - pyannote segmentation 3.0 + WeSpeaker ResNet34 to tell voices apart.
//!
//! Model files are not in this repository: [`models`] downloads them from
//! notizli.ch the first time.

pub mod audio;
pub mod diar;
pub mod mel;
pub mod models;
pub mod parakeet;
pub mod pipeline;
pub mod priority;
pub mod vad;

use std::path::Path;

use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;

pub use audio::Audio;
pub use pipeline::{Line, Live, Options, Output, Side, Stats, Utterance};

pub const SR: usize = 16_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("transcription engine: {0}")]
    Ort(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("audio: {0}")]
    Audio(String),
    #[error("model files: {0}")]
    Models(String),
    #[error("stopped")]
    Cancelled,
}

impl<R> From<ort::Error<R>> for Error {
    fn from(e: ort::Error<R>) -> Self {
        Error::Ort(e.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    /// Parakeet v3: 25 European languages, detected by itself.
    Any,
    /// Flurin17's Swiss German Parakeet: Swiss German in, standard German out.
    SwissGerman,
}

impl Language {
    pub fn as_str(self) -> &'static str {
        match self {
            Language::Any => "any",
            Language::SwissGerman => "swiss-german",
        }
    }
}

/// Where the speech model runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// The processor (works everywhere).
    Cpu,
    /// macOS: Core ML (Neural Engine / graphics chip), falling back to the processor per layer.
    CoreMl,
    /// Windows: DirectML (any DirectX 12 graphics chip).
    DirectMl,
}

impl Backend {
    pub fn parse(s: &str) -> Option<Backend> {
        match s {
            "cpu" => Some(Backend::Cpu),
            "coreml" => Some(Backend::CoreMl),
            "directml" | "dml" => Some(Backend::DirectMl),
            _ => None,
        }
    }
}

pub struct EngineConfig {
    pub language: Language,
    pub backend: Backend,
    /// Processor threads for the speech model; 0 = ONNX Runtime's choice.
    pub threads: usize,
    /// Load the speaker models too.
    pub speakers: bool,
    /// Processor threads for the speaker models; 0 = ONNX Runtime's choice (all cores).
    pub speaker_threads: usize,
    /// During a call: low-priority threads that sleep when idle, so the call
    /// and the recording always come first.
    pub low_priority: bool,
}

impl EngineConfig {
    /// After the meeting: as fast as the computer allows.
    pub fn full(language: Language, backend: Backend, speakers: bool) -> EngineConfig {
        EngineConfig { language, backend, threads: 0, speakers, speaker_threads: 0, low_priority: false }
    }

    /// During the meeting: a quarter of the processor (2 to 4 threads), low priority.
    pub fn live(language: Language, speakers: bool) -> EngineConfig {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        EngineConfig { language, backend: Backend::Cpu, threads: (cores / 4).clamp(2, 4), speakers, speaker_threads: 1, low_priority: true }
    }
}

/// Loaded models, ready to transcribe. Loading takes a few seconds and about
/// 1 GB of memory; keep it only while transcribing.
pub struct Engine {
    pub parakeet: parakeet::Parakeet,
    pub vad: Session,
    pub diarizer: Option<diar::Diarizer>,
    pub config: EngineConfig,
    _env: ort::environment::Environment,
}

fn session(env: &ort::environment::Environment, path: &Path, backend: Backend, threads: usize, low: bool) -> Result<Session, Error> {
    if !path.exists() {
        return Err(Error::Models(format!("{} is missing", path.display())));
    }
    let level = match std::env::var("NOTIZLI_ASR_OPT").as_deref() {
        Ok("disable") => GraphOptimizationLevel::Disable,
        Ok("basic") => GraphOptimizationLevel::Level1,
        Ok("extended") => GraphOptimizationLevel::Level2,
        _ => GraphOptimizationLevel::All,
    };
    let mut b = Session::builder(env)?.with_optimization_level(level)?;
    if threads > 0 {
        b = b.with_intra_threads(threads)?;
    }
    if low {
        b = b.with_thread_manager(priority::LowPriority)?.with_intra_op_spinning(false)?;
    }
    // Every piece has its own length: ONNX Runtime's memory arena and memory
    // pattern keep a buffer per length and grew to 15 GB on a 5-minute file.
    // Without them, memory stays near the model's size.
    b = b.with_memory_pattern(false)?;
    // ort turns on automatic hardware choice by default ("max efficiency"),
    // which hands the encoder to Core ML on a Mac: Core ML compiles a copy
    // per input length and grew to 15 GB on a 5-minute file. Only use other
    // hardware when asked for.
    b = b.with_auto_device(ort::session::builder::AutoDevicePolicy::PreferCPU)?;
    // Test switch: NOTIZLI_ASR_CONFIG="key=value,key=value" (ONNX Runtime session config entries).
    let enc_only = std::env::var("NOTIZLI_ASR_ENC_CONFIG").ok().filter(|_| path.to_string_lossy().contains("encoder"));
    if let Some(extra) = std::env::var("NOTIZLI_ASR_CONFIG").ok().or(enc_only) {
        for kv in extra.split(',').filter(|s| !s.is_empty()) {
            if let Some((k, v)) = kv.split_once('=') {
                b = b.with_config_entry(k, v)?;
            }
        }
    }
    let cpu = ort::ep::CPU::default().with_arena_allocator(false).build();
    match backend {
        Backend::Cpu => {
            b = b.with_execution_providers([cpu])?;
        }
        other => return Err(Error::Ort(format!("{other:?} is not built into this version"))),
    }
    Ok(b.commit_from_file(path)?)
}

/// ONNX Runtime allows one environment per process, ever (even after it is
/// dropped): made once and kept, shared by every engine (live and after the meeting).
fn environment() -> Result<ort::environment::Environment, Error> {
    static ENV: std::sync::OnceLock<ort::environment::Environment> = std::sync::OnceLock::new();
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = ENV.get() {
        return Ok(e.clone());
    }
    let e = ort::init().with_name("notizli-asr").build()?;
    Ok(ENV.get_or_init(|| e).clone())
}

impl Engine {
    pub fn load(dir: &Path, config: EngineConfig) -> Result<Engine, Error> {
        let files = models::files_for(config.language, config.backend);
        let m = |p: &str| dir.join(p);
        let env = environment()?;
        let low = config.low_priority;
        let encoder = session(&env, &m(files.encoder), config.backend, config.threads, low)?;
        // The decoder runs once per frame on tiny inputs: always the processor, one thread.
        let decoder = session(&env, &m(files.decoder), Backend::Cpu, 1, low)?;
        let vocab = parakeet::Vocab::load(&m(files.vocab))?;
        let vad = session(&env, &m(models::VAD), Backend::Cpu, 1, low)?;
        let diarizer = if config.speakers {
            // Test switch: NOTIZLI_ASR_SPK_THREADS.
            let st = std::env::var("NOTIZLI_ASR_SPK_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(config.speaker_threads);
            match (session(&env, &m(models::SEGMENTATION), Backend::Cpu, st, low), session(&env, &m(models::EMBEDDING), Backend::Cpu, st, low)) {
                (Ok(s), Ok(e)) => Some(diar::Diarizer::new(s, e)),
                (Err(e), _) | (_, Err(e)) => {
                    log::warn!("speaker separation is off: {e}");
                    None
                }
            }
        } else {
            None
        };
        Ok(Engine { parakeet: parakeet::Parakeet::new(encoder, decoder, vocab), vad, diarizer, config, _env: env })
    }
}

#[cfg(test)]
mod tests {
    /// Two engines, one after the other and at once (live during a meeting while an older one finishes).
    #[test]
    fn engines_can_be_made_more_than_once() {
        let a = super::environment().unwrap();
        let b = super::environment().unwrap();
        drop(a);
        let c = super::environment().unwrap();
        drop((b, c));
        assert!(super::environment().is_ok());
    }
}
