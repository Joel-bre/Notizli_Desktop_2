//! Transcription on this computer (0.6.0): the speech models are downloaded
//! once from notizli.ch into `<data>/models`; after a recording stops, the
//! uploader has it transcribed here and sends only the text. The audio is
//! deleted once notizli.ch has accepted the text, as with a cloud upload.
//!
//! A recording that starts while a transcription runs stops it (the recording
//! must not lose sound to a busy processor); it starts again afterwards.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notizli_asr::{audio, models, pipeline, Backend, Engine, EngineConfig, Language};
use notizli_core::store::Meta;
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::commands::changed;
use crate::state::AppState;

#[derive(Default)]
pub struct LocalState {
    /// A model download is running.
    pub downloading: AtomicBool,
    pub dl_done: Arc<AtomicU64>,
    pub dl_total: AtomicU64,
    pub dl_error: Mutex<Option<String>>,
    /// The recording being transcribed and how far (0..1).
    pub working: Mutex<Option<(String, f64)>>,
    /// Set to stop the running transcription (a recording started, the app quits).
    pub cancel: Arc<AtomicBool>,
}

#[derive(Serialize)]
pub struct LocalView {
    /// The speech models for the chosen language are on this computer.
    pub models_ready: bool,
    /// Still to download, in bytes.
    pub models_missing: u64,
    pub downloading: bool,
    pub dl_done: u64,
    pub dl_total: u64,
    pub dl_error: Option<String>,
    /// Being transcribed: recording id and progress 0..1.
    pub working: Option<(String, f64)>,
}

pub fn language(code: Option<&str>) -> Language {
    match code {
        Some("swiss-german") => Language::SwissGerman,
        _ => Language::Any,
    }
}

pub fn models_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("models")
}

pub fn view(state: &AppState) -> LocalView {
    let lang = language(Some(state.settings.lock().unwrap().language.as_str()));
    let missing = models::missing(&models_dir(state), lang, Backend::Cpu);
    LocalView {
        models_ready: missing.is_empty(),
        models_missing: models::total_size(&missing),
        downloading: state.local.downloading.load(Ordering::Relaxed),
        dl_done: state.local.dl_done.load(Ordering::Relaxed),
        dl_total: state.local.dl_total.load(Ordering::Relaxed),
        dl_error: state.local.dl_error.lock().unwrap().clone(),
        working: state.local.working.lock().unwrap().clone(),
    }
}

/// Download what `lang` still needs. Returns at once if a download runs.
pub async fn download(app: &AppHandle, lang: Language) -> Result<(), String> {
    let state = app.state::<AppState>();
    let dir = models_dir(&state);
    let missing = models::missing(&dir, lang, Backend::Cpu);
    if missing.is_empty() {
        return Ok(());
    }
    if state.local.downloading.swap(true, Ordering::SeqCst) {
        return Err("The speech models are still downloading.".into());
    }
    *state.local.dl_error.lock().unwrap() = None;
    state.local.dl_done.store(0, Ordering::Relaxed);
    state.local.dl_total.store(models::total_size(&missing), Ordering::Relaxed);
    log::info!("downloading {} speech model files ({} MB) for {}", missing.len(), models::total_size(&missing) / 1_000_000, lang.as_str());
    let ticker = {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                changed(&app);
            }
        })
    };
    let base = notizli_core::api::base_url();
    let mut result = Ok(());
    for f in &missing {
        let url = format!("{base}/asr-assets/m/{}", f.path);
        // Only the bytes of this file count from the partial copy on.
        if let Err(e) = state.api.download_checked(&url, &dir.join(f.path), f.size, f.sha256, state.local.dl_done.clone()).await {
            log::warn!("model download {} failed: {e}", f.path);
            result = Err(format!("Couldn't download the speech models: {e}"));
            break;
        }
    }
    ticker.abort();
    if let Err(e) = &result {
        *state.local.dl_error.lock().unwrap() = Some(e.clone());
    } else {
        log::info!("speech models ready for {}", lang.as_str());
    }
    state.local.downloading.store(false, Ordering::SeqCst);
    changed(app);
    result
}

/// Transcribe a finished recording here; returns the text to send. Err(None):
/// stopped by a recording (try again later, not a failure).
pub async fn transcribe(app: &AppHandle, meta: &Meta) -> Result<serde_json::Value, Option<String>> {
    let state = app.state::<AppState>();
    let lang = language(meta.language.as_deref());
    download(app, lang).await.map_err(Some)?;

    let path = state.store.audio_path(&meta.id);
    let dir = models_dir(&state);
    let sides = meta.channel_layout == "mic_remote";
    state.local.cancel.store(false, Ordering::SeqCst);
    *state.local.working.lock().unwrap() = Some((meta.id.clone(), 0.0));
    changed(app);

    let (app2, id, cancel) = (app.clone(), meta.id.clone(), state.local.cancel.clone());
    let ran = tauri::async_runtime::spawn_blocking(move || -> Result<(pipeline::Output, f64), notizli_asr::Error> {
        let audio = audio::load(&path)?;
        let seconds = audio.seconds();
        let mut engine = Engine::load(&dir, EngineConfig { language: lang, backend: Backend::Cpu, threads: 0, speakers: true })?;
        let last = Mutex::new(std::time::Instant::now());
        let progress = |p: f64| {
            let st = app2.state::<AppState>();
            *st.local.working.lock().unwrap() = Some((id.clone(), p));
            let mut l = last.lock().unwrap();
            if l.elapsed() > Duration::from_millis(500) {
                *l = std::time::Instant::now();
                changed(&app2);
            }
        };
        let out = pipeline::transcribe(&mut engine, &audio, &pipeline::Options { language: lang, sides, speakers: true, progress: &progress, cancel: &cancel })?;
        Ok((out, seconds))
    })
    .await;
    *state.local.working.lock().unwrap() = None;
    changed(app);

    let (out, seconds) = match ran {
        Ok(Ok(r)) => r,
        Ok(Err(notizli_asr::Error::Cancelled)) => return Err(None),
        Ok(Err(e)) => return Err(Some(format!("Transcription on this computer failed: {e}"))),
        Err(e) => return Err(Some(format!("Transcription on this computer stopped: {e}"))),
    };
    let s = &out.stats;
    log::info!(
        "transcribed {} here: {:.0} s of audio in {:.0} s ({:.1}x), {} lines{}",
        meta.id,
        s.audio_s,
        s.total_ms / 1000.0,
        s.audio_s / (s.total_ms / 1000.0).max(0.001),
        out.lines.len(),
        if s.speakers_failed { ", speakers not separated" } else { "" }
    );
    Ok(serde_json::json!({
        "language": lang.as_str(),
        "duration_sec": (meta.duration_ms as f64 / 1000.0).max(seconds),
        "utterances": out.utterances(),
        "stats": out.stats,
    }))
}

/// What is sent to notizli.ch: the recording's fields and the text.
pub fn upload_body(app: &AppHandle, meta: &Meta, transcript: &serde_json::Value) -> serde_json::Value {
    let mut body = serde_json::json!({
        "title": meta.title.chars().take(200).collect::<String>(),
        "started_at": meta.started_at,
        "channel_layout": if meta.channel_layout == "mic_remote" { "mic_remote" } else { "mono" },
        "language": transcript["language"],
        "duration_sec": transcript["duration_sec"],
        "utterances": transcript["utterances"],
        "engine": format!("notizli-desktop {} ({})", app.package_info().version, std::env::consts::OS),
    });
    if let Some(c) = &meta.calendar_ref {
        body["calendar_event_id"] = serde_json::json!(c);
    }
    body
}
