//! Transcription on this computer (0.6.0): the speech models are downloaded
//! once from notizli.ch into `<data>/models`; after a recording stops, the
//! uploader has it transcribed here and sends only the text. The audio stays
//! on this computer for 24 hours after that (see core's store.rs), so the
//! meeting can be transcribed again another way.
//!
//! A recording that starts while a transcription runs stops it (the recording
//! must not lose sound to a busy processor); it starts again afterwards.
//!
//! Recordings made with the models already here are also transcribed during
//! the meeting (live.rs); then only the end is left when the meeting stops.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notizli_asr::{models, pipeline, Backend, Engine, EngineConfig, Language};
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
    /// Transcription during a meeting (see live.rs).
    pub live: Mutex<Option<crate::live::LiveJob>>,
    /// `working` is the end of a transcription made during the meeting.
    pub working_live: AtomicBool,
    /// That transcription's progress, so the window can keep showing its draft.
    pub finishing: Mutex<Option<Arc<crate::live::Progress>>>,
    /// The last finished text, in memory only: the window shows it until the
    /// user closes that screen, also after the copy on disk was sent and deleted.
    pub last_text: Mutex<Option<(String, serde_json::Value)>>,
}

/// A sentence of a finished text, for the window.
#[derive(Serialize, Debug, PartialEq)]
pub struct TextLine {
    pub who: String,
    pub start: f64,
    pub text: String,
}

/// The finished text with the speakers' names as the meeting page shows them:
/// "You" for the microphone in a call, else "Speaker 2", and no name when one
/// voice is all there is.
pub fn text_lines(transcript: &serde_json::Value) -> Vec<TextLine> {
    let empty = Vec::new();
    let u = transcript["utterances"].as_array().unwrap_or(&empty);
    let call = u.iter().any(|l| l["source"].is_string());
    let others: std::collections::HashSet<u64> = u.iter().filter(|l| l["source"] != "mic").filter_map(|l| l["speaker"].as_u64()).collect();
    u.iter()
        .map(|l| TextLine {
            who: match l["speaker"].as_u64().unwrap_or(0) {
                _ if l["source"] == "mic" => "You".into(),
                _ if others.len() < 2 => if call { "Other side" } else { "" }.into(),
                n => format!("Speaker {}", n + 1),
            },
            start: l["start"].as_f64().unwrap_or(0.0),
            text: l["transcript"].as_str().unwrap_or_default().to_string(),
        })
        .collect()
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
    /// Being transcribed during the meeting.
    pub live: Option<crate::live::LiveView>,
    pub working_live: bool,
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
        live: state.local.live.lock().unwrap().as_ref().map(|j| j.view()),
        working_live: state.local.working_live.load(Ordering::Relaxed),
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

/// Still waiting to be sent (transcribing again can be cancelled meanwhile).
pub fn queued(state: &AppState, id: &str) -> bool {
    state.store.get(id).is_some_and(|m| m.status == notizli_core::store::Status::Ready)
}

/// Transcribe a finished recording here; returns the text to send. Err(None):
/// stopped by a recording (try again later, not a failure).
pub async fn transcribe(app: &AppHandle, meta: &Meta) -> Result<serde_json::Value, Option<String>> {
    let state = app.state::<AppState>();
    let lang = language(meta.language.as_deref());
    download(app, lang).await.map_err(Some)?;
    if !queued(&state, &meta.id) {
        return Err(None);
    }

    if let Some(t) = from_live(app, meta).await {
        return Ok(t);
    }
    let path = state.store.audio_path(&meta.id);
    let dir = models_dir(&state);
    let sides = meta.channel_layout == "mic_remote";
    state.local.cancel.store(false, Ordering::SeqCst);
    *state.local.working.lock().unwrap() = Some((meta.id.clone(), 0.0));
    changed(app);

    let (app2, id, cancel) = (app.clone(), meta.id.clone(), state.local.cancel.clone());
    let ran = tauri::async_runtime::spawn_blocking(move || -> Result<(pipeline::Output, f64), notizli_asr::Error> {
        let mut engine = Engine::load(&dir, EngineConfig::full(lang, Backend::Cpu, true))?;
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
        let out = pipeline::transcribe_webm(&mut engine, &path, &pipeline::Options { language: lang, sides, speakers: true, progress: &progress, cancel: &cancel })?;
        let seconds = out.stats.audio_s;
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
    Ok(transcript_json(lang, meta, &out, seconds, false))
}

fn transcript_json(lang: Language, meta: &Meta, out: &pipeline::Output, seconds: f64, live: bool) -> serde_json::Value {
    serde_json::json!({
        "language": lang.as_str(),
        "duration_sec": (meta.duration_ms as f64 / 1000.0).max(seconds),
        "utterances": out.utterances(),
        "stats": out.stats,
        "live": live,
    })
}

/// The transcript made during the meeting, once its last part is done; None:
/// there is none (or it fell too far behind, or failed), so transcribe the file.
async fn from_live(app: &AppHandle, meta: &Meta) -> Option<serde_json::Value> {
    let state = app.state::<AppState>();
    let job = {
        let mut slot = state.local.live.lock().unwrap();
        if slot.as_ref().is_none_or(|j| j.id != meta.id) {
            return None;
        }
        slot.take()?
    };
    let v = job.view();
    // Far behind (a slow computer during a long call): the file, with all processor threads, is quicker.
    if !job.is_finished() && v.behind_s > (v.recorded_s * 0.5).max(5.0 * 60.0) {
        log::info!("live transcription of {} was {:.0} s behind at the end: transcribing the file instead", meta.id, v.behind_s);
        job.cancel();
        return None;
    }
    let lang = language(meta.language.as_deref());
    let progress = job.progress.clone();
    state.local.working_live.store(true, Ordering::Relaxed);
    *state.local.finishing.lock().unwrap() = Some(progress.clone());
    *state.local.working.lock().unwrap() = Some((meta.id.clone(), 0.0));
    changed(app);
    let ticker = {
        let (app, id) = (app.clone(), meta.id.clone());
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let total = progress.recorded_ms.load(Ordering::Relaxed).max(1) as f64;
                let p = (progress.done_ms.load(Ordering::Relaxed) as f64 / total).min(0.99);
                *app.state::<AppState>().local.working.lock().unwrap() = Some((id.clone(), p));
                changed(&app);
            }
        })
    };
    let ran = tauri::async_runtime::spawn_blocking(move || job.join()).await;
    ticker.abort();
    state.local.working_live.store(false, Ordering::Relaxed);
    *state.local.finishing.lock().unwrap() = None;
    *state.local.working.lock().unwrap() = None;
    changed(app);
    match ran {
        Ok(Ok(out)) => {
            log::info!("transcribed {} during the meeting: {} lines, {:.0} s left at the end", meta.id, out.lines.len(), v.behind_s);
            Some(transcript_json(lang, meta, &out, out.stats.audio_s, true))
        }
        Ok(Err(e)) => {
            log::warn!("live transcription of {} failed ({e}): transcribing the file instead", meta.id);
            None
        }
        Err(e) => {
            log::warn!("live transcription of {} stopped ({e}): transcribing the file instead", meta.id);
            None
        }
    }
}

/// The recording was thrown away: stop its live transcription.
pub fn drop_live(state: &AppState, id: &str) {
    let mut slot = state.local.live.lock().unwrap();
    if slot.as_ref().is_some_and(|j| j.id == id) {
        if let Some(j) = slot.take() {
            j.cancel();
        }
    }
}

/// How long the text is, counted like notizli.ch does (one space per line).
pub fn chars(transcript: &serde_json::Value) -> usize {
    transcript["utterances"].as_array().map_or(0, |u| u.iter().filter_map(|l| l["transcript"].as_str()).map(|t| t.encode_utf16().count() + 1).sum())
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
    if let Some(m) = &meta.meeting_id {
        body["meeting_id"] = serde_json::json!(m);
    }
    if let Some(c) = &meta.calendar_ref {
        body["calendar_event_id"] = serde_json::json!(c);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(v: serde_json::Value) -> Vec<String> {
        text_lines(&serde_json::json!({ "utterances": v })).into_iter().map(|l| l.who).collect()
    }

    #[test]
    fn the_finished_text_names_its_speakers() {
        let l = |speaker: u64, source: Option<&str>| serde_json::json!({ "speaker": speaker, "source": source, "start": 1.0, "transcript": "x" });
        assert_eq!(who(serde_json::json!([l(0, Some("mic")), l(1, Some("remote")), l(2, Some("remote"))])), ["You", "Speaker 2", "Speaker 3"]);
        assert_eq!(who(serde_json::json!([l(0, Some("mic")), l(1, Some("remote"))])), ["You", "Other side"]);
        assert_eq!(who(serde_json::json!([l(0, None), l(1, None)])), ["Speaker 1", "Speaker 2"]);
        assert_eq!(who(serde_json::json!([l(0, None)])), [""]);
        assert!(text_lines(&serde_json::json!({})).is_empty());
    }
}
