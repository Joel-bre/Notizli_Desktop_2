//! Uploads waiting recordings: at start, after each recording, every minute
//! (for the ones whose back-off has passed), and on "Upload now".
//! After the server answered 202 the sound stays for 24 hours (or is deleted
//! right away, see Settings); this loop also deletes it when its time is over.

use std::sync::atomic::Ordering;
use std::time::Duration;

use notizli_core::api::{self, ApiError, UploadMeta};
use notizli_core::store::{now_unix, Status, CLOUD_MAX_BYTES, TEXT_MAX_CHARS, TEXT_MAX_MS};
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{changed, retry_later, upload_error_view};
use crate::state::AppState;

pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            expire_sound(&app, false);
            upload_due(&app).await;
            let state = app.state::<AppState>();
            tokio::select! {
                _ = state.upload.kick.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            }
        }
    });
}

/// Delete the sound of sent recordings whose time is over (`all`: of every one).
pub fn expire_sound(app: &AppHandle, all: bool) {
    let state = app.state::<AppState>();
    let mut busy: Vec<String> = state.upload.current.lock().unwrap().iter().cloned().collect();
    busy.extend(state.local.working.lock().unwrap().iter().map(|(id, _)| id.clone()));
    let mut gone = state.store.expire(now_unix(), all, &busy);
    gone.extend(state.store.expire_held_sound(now_unix(), all));
    if !gone.is_empty() {
        log::info!("deleted the sound of {}", gone.join(", "));
        changed(app);
    }
}

async fn upload_due(app: &AppHandle) {
    let state = app.state::<AppState>();
    let Some(token) = state.token() else { return };
    let recording = state.recording_id();
    for meta in state.store.list() {
        if meta.status != Status::Ready || meta.retry_after > now_unix() || Some(&meta.id) == recording.as_ref() {
            continue;
        }
        let keep_going = if meta.on_device() { send_text(app, &token, meta.id.clone()).await } else { upload_one(app, &token, meta.id.clone()).await };
        if !keep_going {
            break;
        }
    }
}

/// Returns false when uploading should stop for now (token revoked).
async fn upload_one(app: &AppHandle, token: &str, id: String) -> bool {
    let state = app.state::<AppState>();
    let Some(meta) = state.store.get(&id) else { return true };
    let path = state.store.audio_path(&id);
    let total = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(meta.size);
    if total > CLOUD_MAX_BYTES {
        return settle(app, id, meta, Err(ApiError::TooLarge)); // without uploading it first
    }
    *state.upload.current.lock().unwrap() = Some(id.clone());
    state.upload.total.store(total, Ordering::Relaxed);
    state.upload.sent.store(0, Ordering::Relaxed);
    let _ = app.emit("upload", serde_json::json!({ "id": id, "phase": "start", "sent": 0, "total": total, "title": meta.title }));

    // Progress for the window while the upload runs.
    let ticker = {
        let app = app.clone();
        let id = id.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let state = app.state::<AppState>();
                let sent = state.upload.sent.load(Ordering::Relaxed);
                let _ = app.emit("upload", serde_json::json!({ "id": id, "phase": "progress", "sent": sent, "total": total }));
            }
        })
    };

    let upload_url = state.settings.lock().unwrap().upload_url.clone();
    let fields = UploadMeta {
        title: meta.title.clone(),
        started_at: meta.started_at.clone(),
        channel_layout: meta.channel_layout.clone(),
        calendar_event_id: meta.calendar_ref.clone(),
        meeting_id: meta.meeting_id.clone(),
    };
    let result = state.api.upload(upload_url.as_deref(), token, &path, &meta.mime, &fields, state.upload.sent.clone()).await;
    ticker.abort();
    *state.upload.current.lock().unwrap() = None;
    settle(app, id, meta, result)
}

/// A recording transcribed on this computer: transcribe it (once), then send
/// the text. Returns false when uploading should stop for now.
async fn send_text(app: &AppHandle, token: &str, id: String) -> bool {
    let state = app.state::<AppState>();
    let Some(mut meta) = state.store.get(&id) else { return true };
    if meta.duration_ms > TEXT_MAX_MS {
        crate::local::drop_live(&state, &id);
        return settle(app, id, meta, Err(ApiError::TooLong)); // without hours of transcribing
    }
    let saved = state.store.transcript_path(&id);
    let transcript: serde_json::Value = match std::fs::read(&saved).ok().and_then(|d| serde_json::from_slice(&d).ok()) {
        Some(t) => t,
        None => {
            if state.is_recording() {
                return true; // after the recording
            }
            let made = crate::local::transcribe(app, &meta).await;
            if !crate::local::queued(&state, &id) {
                return true; // cancelled meanwhile
            }
            match made {
                Ok(t) => {
                    let tmp = saved.with_extension("json.tmp");
                    if let Err(e) = std::fs::write(&tmp, serde_json::to_vec(&t).unwrap_or_default()).and_then(|_| std::fs::rename(&tmp, &saved)) {
                        log::warn!("couldn't keep the transcript of {id}: {e}");
                    }
                    t
                }
                Err(None) => {
                    log::info!("transcription of {id} paused");
                    return true;
                }
                Err(Some(message)) => {
                    log::warn!("{id}: {message}");
                    retry_later(&mut meta, &message);
                    let _ = state.store.save(&meta);
                    let _ = app.emit("upload", serde_json::json!({ "id": id, "phase": "failed", "kind": "retry", "error": message, "title": meta.title }));
                    changed(app);
                    return true;
                }
            }
        }
    };
    *state.local.last_text.lock().unwrap() = Some((id.clone(), transcript.clone()));
    // Nothing was said: there is no meeting to make of it.
    let silent = !meta.again() && crate::local::chars(&transcript) == 0;
    let (ask, hours) = {
        let s = state.settings.lock().unwrap();
        (s.ask_before_sending, s.keep_sound_hours)
    };
    if silent || (ask && !meta.send && !meta.again()) {
        log::info!("{id}: {}", if silent { "no speech, nothing to send" } else { "the text waits for the user to send it" });
        if let Err(e) = state.store.hold(&id, u64::from(hours) * 3600, silent.then(|| "No speech was recognised.".to_string())) {
            log::warn!("couldn't keep the text of {id}: {e}");
        }
        let _ = app.emit("upload", serde_json::json!({ "id": id, "phase": "held", "title": meta.title }));
        changed(app);
        return true;
    }
    if crate::local::chars(&transcript) > TEXT_MAX_CHARS {
        return settle(app, id, meta, Err(ApiError::TooLong));
    }
    *state.upload.current.lock().unwrap() = Some(id.clone());
    state.upload.total.store(0, Ordering::Relaxed);
    state.upload.sent.store(0, Ordering::Relaxed);
    let _ = app.emit("upload", serde_json::json!({ "id": id, "phase": "start", "sent": 0, "total": 0, "title": meta.title }));
    let body = crate::local::upload_body(app, &meta, &transcript);
    let result = state.api.upload_transcript(token, &body).await;
    *state.upload.current.lock().unwrap() = None;
    settle(app, id, meta, result)
}

/// After an upload (audio or text): keep only the sound for a day, or keep it all and say why.
fn settle(app: &AppHandle, id: String, mut meta: notizli_core::store::Meta, result: Result<api::Uploaded, ApiError>) -> bool {
    let state = app.state::<AppState>();
    let keep_going = match result {
        Ok(done) => {
            log::info!("uploaded {} as meeting {}", id, done.meeting_id);
            let (account, hours) = {
                let s = state.settings.lock().unwrap();
                (s.paired_email.clone(), s.keep_sound_hours)
            };
            if let Err(e) = state.store.accepted(&id, &done.meeting_id, account, u64::from(hours) * 3600) {
                log::warn!("uploaded, but could not update the local copy: {e}");
            }
            *state.upload.last_done.lock().unwrap() = Some((id.clone(), done.meeting_id.clone(), meta.title.clone()));
            let _ = app.emit(
                "upload",
                serde_json::json!({ "id": id, "phase": "done", "meeting_id": done.meeting_id, "meeting_url": api::meeting_url(&done.meeting_id), "title": meta.title }),
            );
            true
        }
        Err(e) => {
            let (kind, message) = upload_error_view(&e);
            let again = meta.again();
            log::warn!("upload of {id} failed ({kind}): {e:?}");
            match e {
                // Transcribing again, and Notizli won't take it: the text there stays.
                _ if meta.again() && !e.retryable() && e != ApiError::Unauthorized => {
                    let _ = state.store.undo_again(&id, Some(message.clone()));
                }
                ApiError::Unauthorized => {
                    meta.last_error = Some(message.clone());
                    let _ = state.store.save(&meta);
                    // The token was revoked: forget it; the recording stays.
                    let _ = state.set_token(None);
                    state.update_settings(|s| s.paired_email = None);
                }
                ApiError::TooLarge | ApiError::TooLong => {
                    meta.status = Status::TooLarge;
                    meta.last_error = Some(message.clone());
                    let _ = state.store.save(&meta);
                }
                _ => {
                    retry_later(&mut meta, &message);
                    let _ = state.store.save(&meta);
                }
            }
            let _ = app.emit("upload", serde_json::json!({ "id": id, "phase": "failed", "kind": kind, "error": message, "title": meta.title, "again": again }));
            !matches!(kind, "unauthorized")
        }
    };
    changed(app);
    keep_going
}
