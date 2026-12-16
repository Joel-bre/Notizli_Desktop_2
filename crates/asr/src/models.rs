//! The model files: where they live on notizli.ch, their sizes and checksums.
//! The same files the website's "On this computer" transcription downloads
//! (folder names are neutral on purpose, see the web app's
//! docs/browser-transcription.md). Kept in the app's data folder.

use std::path::Path;

use crate::{Backend, Language};

pub const VAD: &str = "v1/model.onnx";
pub const SEGMENTATION: &str = "s1/onnx/model.onnx";
pub const EMBEDDING: &str = "s2/onnx/model.onnx";

#[derive(Clone, Copy, Debug)]
pub struct File {
    /// Path under `<base>/asr-assets/m/` on notizli.ch and under the local folder.
    pub path: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

const fn f(path: &'static str, size: u64, sha256: &'static str) -> File {
    File { path, size, sha256 }
}

const ANY: [File; 3] = [
    f("a1/encoder-model.int8.v2.onnx", 655_064_271, "b76d5180c6fca0879c2cdc241a4fc460fbb46cb0fddabb833b02705938df615d"),
    f("a1/decoder_joint-model.int8.onnx", 18_202_004, "eea7483ee3d1a30375daedc8ed83e3960c91b098812127a0d99d1c8977667a70"),
    f("a1/vocab.txt", 102_132, "ba8e4007c65f4bb4358ffe2ecc13d9ccc7a10351151065242b5c3a943e685742"),
];
const SWISS: [File; 3] = [
    f("a2/encoder-model.int8.v2.onnx", 655_161_983, "e0eb3806a9e52346b66c53c4452b9b96b8fc6d0b8f2e35c02fdeb02d32469e38"),
    f("a2/decoder_joint-model.int8.onnx", 18_202_004, "da60ffd19551b98bb96776cfc4793c3fd9aefee8ca2b88909f84d672eda2e75f"),
    f("a2/vocab.txt", 93_939, "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d"),
];
// Graphics chip / Neural Engine: the fp16 encoder (graph + weights).
const ANY_FP16: [File; 2] = [
    f("a1/encoder-model.fp16.onnx", 21_297_991, "f2a1e5869297852be470fa238d6d9d9ed63010fda9005b2ff43503085b2cd4a3"),
    f("a1/encoder-model.fp16.onnx.data", 1_217_707_520, "79b6e158888d157ca63b08f3218240ba8dfffa70224161afe9f90d0fb79567fa"),
];
const SWISS_FP16: [File; 2] = [
    f("a2/encoder-model.fp16.onnx", 21_681_654, "da0f7b7b38baf96e1eda0c0bc218d23a376d3832c689c5f77a233cd3bf9387b2"),
    f("a2/encoder-model.fp16.onnx.data", 1_217_707_520, "5f2c2868e2bcef0885eebfa4c6c0c13e746ebac31b6fa654f1f9b818d83dbe0a"),
];
const SHARED: [File; 3] = [
    f(VAD, 2_327_524, "2623a2953f6ff3d2c1e61740c6cdb7168133479b267dfef114a4a3cc5bdd788f"),
    f(SEGMENTATION, 5_986_908, "057ee564753071c0b09b5b611648b50ac188d50846bff5f01e9f7bbf1591ea25"),
    f(EMBEDDING, 26_535_549, "3955447b0499dc9e0a4541a895df08b03c69098eba4e56c02b5603e9f7f4fcbb"),
];

pub struct ModelFiles {
    pub encoder: &'static str,
    pub decoder: &'static str,
    pub vocab: &'static str,
}

/// Which encoder file a backend loads.
pub fn files_for(lang: Language, backend: Backend) -> ModelFiles {
    let (set, fp16) = match lang {
        Language::Any => (&ANY, &ANY_FP16),
        Language::SwissGerman => (&SWISS, &SWISS_FP16),
    };
    ModelFiles {
        encoder: if backend == Backend::Cpu { set[0].path } else { fp16[0].path },
        decoder: set[1].path,
        vocab: set[2].path,
    }
}

/// Every file one language needs on one backend.
pub fn needed(lang: Language, backend: Backend) -> Vec<File> {
    let (set, fp16) = match lang {
        Language::Any => (&ANY, &ANY_FP16),
        Language::SwissGerman => (&SWISS, &SWISS_FP16),
    };
    let mut out = Vec::new();
    if backend == Backend::Cpu {
        out.push(set[0]);
    } else {
        out.extend_from_slice(fp16);
    }
    out.extend_from_slice(&set[1..]);
    out.extend_from_slice(&SHARED);
    out
}

/// Files not on disk yet (or of the wrong size: an interrupted download).
pub fn missing(dir: &Path, lang: Language, backend: Backend) -> Vec<File> {
    needed(lang, backend)
        .into_iter()
        .filter(|f| std::fs::metadata(dir.join(f.path)).map(|m| m.len() != f.size).unwrap_or(true))
        .collect()
}

pub fn total_size(files: &[File]) -> u64 {
    files.iter().map(|f| f.size).sum()
}

/// `<app data>/models`, as the app keeps them (Tauri's app_data_dir for
/// ch.notizli.recorder). Used by the test tool when no folder is given.
pub fn default_dir() -> std::path::PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(std::path::PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share"))
    };
    base.unwrap_or_default().join("ch.notizli.recorder").join("models")
}
