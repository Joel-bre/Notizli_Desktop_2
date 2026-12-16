//! What the window can ask for. The device token never leaves this process:
//! the window only gets results.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use notizli_core::api::{self, ApiError};
use notizli_core::pairing;
use notizli_core::store::{now_unix, Meta, Method, Status, CLOUD_MAX_BYTES};
use notizli_engine::{input_devices, InputDevice, Recorder, RecorderConfig, RecorderEvent};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::prompt;
use crate::state::{Active, AppState, Awake, Labels, PendingPair};

type Res<T> = Result<T, String>;

#[derive(Serialize)]
pub struct StateView {
    version: String,
    os: &'static str,
    paired: bool,
    email: Option<String>,
    label: Option<String>,
    token_error: Option<String>,
    mic_device: Option<String>,
    ask_on_calls: bool,
    echo_cancellation: bool,
    open_at_login: bool,
    /// "cloud" or "device", and "any" or "swiss-german".
    transcribe_on: String,
    language: String,
    local: crate::local::LocalView,
    /// A downloaded update's version, ready to install.
    update_ready: Option<String>,
    recording: Option<RecordingView>,
    unsent: Vec<UnsentView>,
    /// Texts made here that the user hasn't sent, newest first.
    held: Vec<HeldView>,
    ask_before_sending: bool,
    /// Sent recordings whose sound is still here, newest first.
    kept: Vec<KeptView>,
    keep_sound_hours: u32,
    upload: Option<UploadView>,
    pair_request: Option<PairRequestView>,
    last_done: Option<DoneView>,
    folder: String,
    /// The calendar lines for the idle window; None: nothing to show.
    calendar: Option<crate::calendar::CalendarView>,
    /// "In person" is selected until the user picks.
    suggest_in_person: bool,
}

#[derive(Serialize, Clone)]
pub struct RecordingView {
    id: String,
    title: String,
    elapsed_ms: u64,
    layout: &'static str,
    in_person: bool,
    labels: Labels,
    /// "Weekly sync · 14:00 · Teams": the calendar meeting this recording is for.
    meeting: Option<String>,
    /// The user said "Not this meeting".
    not_linked: bool,
}

#[derive(Serialize)]
pub struct UnsentView {
    id: String,
    title: String,
    started_at: String,
    duration_ms: u64,
    size: u64,
    status: Status,
    last_error: Option<String>,
    recovered: bool,
    /// Transcribed on this computer; only the text is sent.
    on_device: bool,
    /// Already on notizli.ch, being transcribed again.
    again: bool,
    /// Too large for the cloud, but can be transcribed on this computer.
    can_go_on_device: bool,
}

/// A text that stays on this computer until the user sends or deletes it.
#[derive(Serialize)]
pub struct HeldView {
    id: String,
    title: String,
    started_at: String,
    duration_ms: u64,
    copied: bool,
    /// Nothing was said: there is no text.
    silent: bool,
}

/// A recording that is on notizli.ch and can be transcribed again.
#[derive(Serialize)]
pub struct KeptView {
    id: String,
    title: String,
    started_at: String,
    duration_ms: u64,
    meeting_id: String,
    /// Unix time.
    kept_until: u64,
    /// How its text was made: "cloud", "any" or "swiss-german".
    method: &'static str,
    /// Late in the day the cloud no longer has time to transcribe it.
    cloud: bool,
    /// The sound is over the cloud's size limit.
    too_large: bool,
    /// Why transcribing again didn't work.
    last_error: Option<String>,
}

/// The cloud deletes sound 24 hours after the meeting arrived there, so it is
/// only offered until this long before the end (notizli.ch checks it too).
const CLOUD_MARGIN_S: u64 = 3 * 3600;

fn kept_views(list: &[Meta], account: Option<&str>, now: u64) -> Vec<KeptView> {
    list.iter()
        .rev()
        .filter(|m| m.status == Status::Sent && m.account.as_deref() == account)
        .filter_map(|m| {
            let until = m.kept_until.filter(|t| *t > now)?;
            Some(KeptView {
                id: m.id.clone(),
                title: m.title.clone(),
                started_at: m.started_at.clone(),
                duration_ms: m.duration_ms,
                meeting_id: m.meeting_id.clone()?,
                kept_until: until,
                method: if !m.on_device() {
                    "cloud"
                } else if m.language.as_deref() == Some("swiss-german") {
                    "swiss-german"
                } else {
                    "any"
                },
                cloud: until > now + CLOUD_MARGIN_S && m.size <= CLOUD_MAX_BYTES,
                too_large: m.size > CLOUD_MAX_BYTES,
                last_error: m.last_error.clone(),
            })
        })
        .collect()
}

#[derive(Serialize)]
pub struct UploadView {
    id: String,
    sent: u64,
    total: u64,
}

#[derive(Serialize, Clone)]
pub struct PairRequestView {
    email: String,
    current_email: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct DoneView {
    id: String,
    meeting_id: String,
    meeting_url: String,
    title: String,
}

fn recording_view(a: &Active) -> RecordingView {
    RecordingView {
        id: a.meta.id.clone(),
        title: a.meta.title.clone(),
        elapsed_ms: a.started.elapsed().as_millis() as u64,
        layout: a.recorder.layout().as_str(),
        in_person: a.in_person,
        labels: a.labels.lock().unwrap().clone(),
        meeting: a.meta.calendar_line.clone().filter(|_| a.meta.calendar_ref.as_deref() != Some("none")),
        not_linked: a.meta.calendar_ref.as_deref() == Some("none"),
    }
}

#[tauri::command]
pub fn get_state(app: AppHandle, state: State<'_, AppState>) -> StateView {
    let settings = state.settings.lock().unwrap().clone();
    let recording = state.recording.lock().unwrap().as_ref().map(recording_view);
    let current_upload = state.upload.current.lock().unwrap().clone();
    let all = state.store.list();
    StateView {
        kept: if state.token().is_some() { kept_views(&all, settings.paired_email.as_deref(), now_unix()) } else { Vec::new() },
        keep_sound_hours: settings.keep_sound_hours,
        ask_before_sending: settings.ask_before_sending,
        held: all
            .iter()
            .rev()
            .filter(|m| m.status == Status::Held)
            .map(|m| HeldView {
                id: m.id.clone(),
                title: m.title.clone(),
                started_at: m.started_at.clone(),
                duration_ms: m.duration_ms,
                copied: m.copied,
                silent: m.last_error.is_some(),
            })
            .collect(),
        version: app.package_info().version.to_string(),
        os: std::env::consts::OS,
        paired: state.token().is_some(),
        email: settings.paired_email.clone(),
        label: settings.device_label.clone(),
        token_error: state.token_error.lock().unwrap().clone(),
        mic_device: settings.mic_device.clone(),
        ask_on_calls: settings.ask_on_calls,
        echo_cancellation: settings.echo_cancellation,
        open_at_login: settings.open_at_login.unwrap_or(false),
        transcribe_on: settings.transcribe_on.clone(),
        language: settings.language.clone(),
        local: crate::local::view(&state),
        update_ready: crate::updates::ready(&app),
        recording,
        unsent: all
            .into_iter()
            .filter(|m| !matches!(m.status, Status::Recording | Status::Sent | Status::Held))
            .map(|m| UnsentView {
                on_device: m.on_device(),
                again: m.again(),
                can_go_on_device: m.can_go_on_device(),
                id: m.id,
                title: m.title,
                started_at: m.started_at,
                duration_ms: m.duration_ms,
                size: m.size,
                status: m.status,
                last_error: m.last_error,
                recovered: m.recovered,
            })
            .collect(),
        upload: current_upload.map(|id| UploadView {
            id,
            sent: state.upload.sent.load(Ordering::Relaxed),
            total: state.upload.total.load(Ordering::Relaxed),
        }),
        pair_request: state.pair.lock().unwrap().as_ref().map(|p| PairRequestView {
            email: p.preview.email.clone(),
            current_email: settings.paired_email.clone().filter(|_| state.token().is_some()),
        }),
        last_done: state.upload.last_done.lock().unwrap().as_ref().map(|(id, meeting_id, title)| DoneView {
            id: id.clone(),
            meeting_id: meeting_id.clone(),
            meeting_url: api::meeting_url(meeting_id),
            title: title.clone(),
        }),
        folder: state.store.folder().display().to_string(),
        calendar: crate::calendar::view(&app),
        suggest_in_person: crate::calendar::suggests_in_person(&app),
    }
}

pub fn notice(app: &AppHandle, text: impl Into<String>) {
    let _ = app.emit("notice", serde_json::json!({ "text": text.into() }));
}

pub fn changed(app: &AppHandle) {
    crate::tray::refresh(app);
    let _ = app.emit("state", ());
}

/// Show the window and bring it to the front.
pub fn focus(app: &AppHandle) {
    set_dock(app, true);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// Show the window without taking the keyboard from the call.
pub fn reveal(app: &AppHandle) {
    set_dock(app, true);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
    }
}

/// macOS: the Dock icon only while the window is open.
pub fn set_dock(app: &AppHandle, visible: bool) {
    #[cfg(target_os = "macos")]
    let _ = app.set_dock_visibility(visible);
    #[cfg(not(target_os = "macos"))]
    let _ = (app, visible);
}

// ---- microphone -------------------------------------------------------------

#[tauri::command]
pub async fn list_mics() -> Res<Vec<InputDevice>> {
    tauri::async_runtime::spawn_blocking(|| input_devices().map_err(|e| e.to_string())).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn set_mic(state: State<'_, AppState>, device: Option<String>) {
    state.update_settings(|s| s.mic_device = device.filter(|d| !d.is_empty()));
}

// ---- links --------------------------------------------------------------------

#[tauri::command]
pub fn open_pair_page(app: AppHandle) -> Res<()> {
    crate::links::claim(&app);
    app.opener().open_url(api::pair_page_url(), None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn open_meeting(app: AppHandle, meeting_id: String) -> Res<()> {
    if meeting_id.is_empty() || !meeting_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("invalid meeting".into());
    }
    app.opener().open_url(api::meeting_url(&meeting_id), None::<&str>).map_err(|e| e.to_string())
}

/// The window got focus: a list older than 2 minutes is fetched again.
#[tauri::command]
pub async fn calendar_refresh(app: AppHandle) {
    let before = crate::calendar::view(&app);
    crate::calendar::upcoming(&app, crate::calendar::FRESH).await;
    if crate::calendar::view(&app) != before {
        changed(&app);
    }
}

#[tauri::command]
pub fn open_calendar_settings(app: AppHandle) -> Res<()> {
    app.opener().open_url(api::settings_url(), None::<&str>).map_err(|e| e.to_string())
}

// ---- pairing ------------------------------------------------------------------

/// A notizli-sh:// link arrived (app started by it, or a second launch).
pub fn handle_link(app: &AppHandle, link: &str) {
    focus(app);
    let Some(token) = pairing::token_from_link(link) else {
        log::warn!("ignored a link that is not a pairing link");
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = request_pairing(&app, token).await {
            notice(&app, e);
        }
    });
}

async fn request_pairing(app: &AppHandle, token: String) -> Res<PairRequestView> {
    let state = app.state::<AppState>();
    if state.is_recording() {
        return Err("Finish the recording before pairing this recorder.".into());
    }
    let preview = state.api.pair_preview(&token).await.map_err(|e| e.to_string())?;
    let view = PairRequestView {
        email: preview.email.clone(),
        current_email: state.settings.lock().unwrap().paired_email.clone().filter(|_| state.token().is_some()),
    };
    *state.pair.lock().unwrap() = Some(PendingPair { token, preview });
    let _ = app.emit("pair-request", view.clone());
    Ok(view)
}

/// The user pasted a pairing token (or link).
#[tauri::command]
pub async fn submit_pair_text(app: AppHandle, text: String) -> Res<PairRequestView> {
    let token = pairing::token_from_paste(&text).ok_or("That doesn't look like a pairing token. It starts with ccp_pair_.")?;
    request_pairing(&app, token).await
}

#[tauri::command]
pub fn cancel_pair(state: State<'_, AppState>) {
    *state.pair.lock().unwrap() = None;
}

/// The user confirmed "Pair this recorder with …?".
#[tauri::command]
pub async fn confirm_pair(app: AppHandle) -> Res<String> {
    let state = app.state::<AppState>();
    if state.is_recording() {
        return Err("Finish the recording before pairing this recorder.".into());
    }
    let pending = state.pair.lock().unwrap().take().ok_or("Start pairing again from notizli.ch/pair.")?;
    let label = pairing::device_label();
    let paired = state.api.pair(&pending.token, &label).await.map_err(|e| e.to_string())?;
    state.set_token(Some(paired.device_token.clone())).map_err(|e| format!("Couldn't store the pairing securely: {e}"))?;
    state.update_settings(|s| {
        s.paired_email = Some(pending.preview.email.clone());
        s.device_label = paired.label.clone().or(Some(label.clone()));
        s.upload_url = paired.upload_url.clone();
    });
    changed(&app);
    state.upload.kick.notify_one();
    Ok(pending.preview.email)
}

#[tauri::command]
pub fn unpair(app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    state.set_token(None)?;
    state.update_settings(|s| {
        s.paired_email = None;
        s.device_label = None;
        s.upload_url = None;
    });
    changed(&app);
    Ok(())
}

// ---- recording ----------------------------------------------------------------

fn now_text() -> String {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let f = time::macros::format_description!("[day] [month repr:short] [year], [hour]:[minute]");
    now.format(&f).unwrap_or_default()
}

/// The microphone and echo setting for a new recording, read under one lock:
/// two `lock()` calls in one statement would deadlock (the first guard lives
/// until the statement ends).
fn recorder_settings(settings: &Mutex<notizli_core::account::Settings>) -> (Option<String>, bool) {
    let s = settings.lock().unwrap();
    (s.mic_device.clone(), s.echo_cancellation)
}

fn default_title() -> String {
    format!("Desktop recording — {}", now_text())
}

fn call_title(app: &str) -> String {
    format!("{app} call — {}", now_text())
}

/// The title a recording from the box gets: the in-person box keeps the
/// desktop default, which the server replaces with "Customer — Project — …".
fn record_title(from_calendar: bool, app: Option<String>) -> String {
    if from_calendar {
        default_title()
    } else {
        call_title(&app.unwrap_or_else(|| "Call".into()))
    }
}

/// The window or the menu bar: `calendar` is the meeting the user picked
/// ("g:…"/"m:…", or "none"); its line comes from the list the window showed.
/// `in_person`: record the microphone only; None: as the calendar suggests.
#[tauri::command]
pub async fn start_recording(app: AppHandle, title: Option<String>, calendar: Option<String>, in_person: Option<bool>) -> Res<RecordingView> {
    let pick = calendar.map(|id| {
        let line = app.state::<AppState>().calendar.cached().and_then(|u| u.meeting(&id).map(crate::calendar::line));
        (id, line)
    });
    let in_person = in_person.unwrap_or_else(|| crate::calendar::suggests_in_person(&app));
    start(app, title, pick, in_person).await
}

/// `pick`: the meeting the recording is for and its line, or None to ask
/// notizli.ch once the recording runs.
async fn start(app: AppHandle, title: Option<String>, pick: Option<(String, Option<String>)>, in_person: bool) -> Res<RecordingView> {
    let state = app.state::<AppState>();
    if state.is_recording() {
        return Err("Already recording.".into());
    }
    let title = title.map(|t| t.trim().chars().take(200).collect::<String>()).filter(|t| !t.is_empty()).unwrap_or_else(default_title);
    let mut meta = state.store.create(&title, time::OffsetDateTime::now_utc()).map_err(|e| format!("Can't save recordings: {e}"))?;
    // Where this recording is transcribed is fixed now, so a recording made
    // for "On this computer" never goes to the cloud, even after a crash.
    {
        let s = state.settings.lock().unwrap();
        if s.transcribe_on == "device" {
            meta.transcribe = Some("device".into());
            meta.language = Some(s.language.clone());
        }
    }
    let _ = state.store.save(&meta);
    *state.local.last_text.lock().unwrap() = None;
    // A transcription running now would take processor time from the recording.
    state.local.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let labels = Arc::new(Mutex::new(Labels::default()));
    let (ev_app, ev_labels) = (app.clone(), labels.clone());
    let events = Arc::new(move |e: RecorderEvent| {
        match &e {
            RecorderEvent::Hearing { label } => ev_labels.lock().unwrap().hearing = label.clone(),
            RecorderEvent::Microphone { label } => ev_labels.lock().unwrap().microphone = label.clone(),
            RecorderEvent::OtherSideSilent { silent, .. } => ev_labels.lock().unwrap().warning = *silent,
            _ => {}
        }
        let _ = ev_app.emit("rec", &e);
    });
    let (mic_device, echo_cancellation) = recorder_settings(&state.settings);
    let cfg = RecorderConfig {
        path: state.store.audio_path(&meta.id),
        mic_device,
        capture_other_side: !in_person,
        echo_cancellation,
        writing_app: format!("Notizli {}", app.package_info().version),
        tap: None,
    };
    // "On this computer" with the models here: also transcribe during the meeting.
    let mut cfg = cfg;
    let live = crate::live::prepare(&state, &meta);
    if let Some((tx, _)) = &live {
        cfg.tap = Some(tx.clone());
    }
    let live_rx = live.map(|(_, rx)| rx);
    let started = tauri::async_runtime::spawn_blocking(move || {
        // macOS: make sure the permission prompt is answered before opening devices.
        if !notizli_engine::request_microphone_access().unwrap_or(true) {
            return Err(notizli_engine::Error::Microphone(
                "Notizli isn't allowed to use the microphone. Allow it in System Settings → Privacy & Security → Microphone, then try again.".into(),
            ));
        }
        Recorder::start(cfg, events)
    })
    .await
    .map_err(|e| e.to_string())?;
    let recorder = match started {
        Ok(r) => r,
        Err(e) => {
            log::warn!("recording did not start: {e}");
            let _ = state.store.discard(&meta.id);
            return Err(e.to_string());
        }
    };
    log::info!("recording {} started ({}{})", meta.id, recorder.layout().as_str(), if in_person { ", in person" } else { "" });
    if let Some(rx) = live_rx {
        let channels = if recorder.layout() == notizli_engine::ChannelLayout::MicRemote { 2 } else { 1 };
        crate::live::spawn(&state, &meta, rx, channels);
    }
    meta.channel_layout = recorder.layout().as_str().to_string();
    // The meeting the user picked ("g:…"/"m:…", or "none"); without a pick,
    // attach_now below asks notizli.ch once the recording runs.
    let picked = pick.is_some();
    if let Some((id, line)) = pick {
        meta.calendar_ref = Some(id);
        meta.calendar_line = line;
    }
    let _ = state.store.save(&meta);
    let active = Active { recorder, meta, started: Instant::now(), labels, in_person, _awake: Awake::start() };
    let view = recording_view(&active);
    *state.recording.lock().unwrap() = Some(active);
    prompt::hide_in_person(&app);
    changed(&app);
    if !picked {
        crate::calendar::attach_now(&app, view.id.clone());
    }
    Ok(view)
}

#[derive(Serialize, Clone)]
pub struct FinishView {
    id: String,
    title: String,
    paired: bool,
    saved_elsewhere: Option<String>,
    /// Both sides were heard, and the engine's plain-language verdict.
    heard_ok: bool,
    verdict: String,
}

/// Stop, save to disk, and hand the recording to the uploader.
#[tauri::command]
pub async fn finish_recording(app: AppHandle) -> Res<FinishView> {
    let state = app.state::<AppState>();
    let active = state.recording.lock().unwrap().take().ok_or("Not recording.")?;
    let Active { recorder, mut meta, .. } = active;
    let result = tauri::async_runtime::spawn_blocking(move || recorder.stop()).await.map_err(|e| e.to_string())?;
    let rec = result.map_err(|e| format!("The recording could not be finished: {e}"))?;
    let (heard_ok, verdict) = (rec.health.ok, rec.health.verdict.clone());
    log::info!("recording {} finished: {} s, {} bytes; {}", meta.id, rec.duration_ms / 1000, rec.size, verdict);
    if let Some(e) = &rec.disk_error {
        log::warn!("disk error during recording {}: {e}", meta.id);
    }
    meta.channel_layout = rec.layout.as_str().to_string();
    meta.duration_ms = rec.duration_ms;
    meta.size = rec.size;
    meta.status = Status::Ready;
    let _ = std::fs::rename(&rec.health_path, state.store.health_path(&meta.id));

    let mut saved_elsewhere = None;
    if let Some(bytes) = rec.unsaved {
        // The disk failed during the meeting: the whole file is in memory.
        let target = state.store.audio_path(&meta.id);
        if std::fs::write(&target, &bytes).is_err() {
            let dir = app.path().download_dir().or_else(|_| app.path().desktop_dir()).unwrap_or_else(|_| state.data_dir.clone());
            let fallback = dir.join(format!("Notizli recording {}.webm", meta.id));
            std::fs::write(&fallback, &bytes).map_err(|e| format!("The recording could not be saved anywhere: {e}"))?;
            saved_elsewhere = Some(fallback.display().to_string());
            crate::local::drop_live(&state, &meta.id);
            let _ = state.store.discard(&meta.id);
        }
    }
    if saved_elsewhere.is_none() {
        state.store.save(&meta).map_err(|e| format!("Couldn't save the recording's details: {e}"))?;
        state.upload.kick.notify_one();
    }
    changed(&app);
    Ok(FinishView { id: meta.id, title: meta.title, paired: state.token().is_some(), saved_elsewhere, heard_ok, verdict })
}

#[tauri::command]
pub async fn discard_recording(app: AppHandle) -> Res<()> {
    let state = app.state::<AppState>();
    let active = state.recording.lock().unwrap().take().ok_or("Not recording.")?;
    let Active { recorder, meta, .. } = active;
    log::info!("recording {} discarded", meta.id);
    crate::local::drop_live(&state, &meta.id);
    let _ = tauri::async_runtime::spawn_blocking(move || recorder.discard()).await;
    let _ = state.store.discard(&meta.id);
    changed(&app);
    Ok(())
}

/// "Not this meeting" while recording: upload with calendar_event_id=none.
#[tauri::command]
pub fn not_this_meeting(app: AppHandle, state: State<'_, AppState>) {
    if let Some(a) = state.recording.lock().unwrap().as_mut() {
        a.meta.calendar_ref = Some("none".into());
        a.meta.calendar_line = None;
        let _ = state.store.save(&a.meta);
    }
    changed(&app);
}

/// Quit, saving a recording in progress first (it uploads on next start).
#[tauri::command]
pub async fn quit_app(app: AppHandle) -> Res<()> {
    if app.state::<AppState>().is_recording() {
        finish_recording(app.clone()).await?;
    }
    app.exit(0);
    Ok(())
}

// ---- updates --------------------------------------------------------------------

/// "Restart to update": installs and restarts (refused while recording).
#[tauri::command]
pub fn install_update(app: AppHandle) -> Res<()> {
    crate::updates::install(&app)
}

// ---- settings -------------------------------------------------------------------

#[tauri::command]
pub fn set_ask_on_calls(app: AppHandle, state: State<'_, AppState>, on: bool) {
    state.update_settings(|s| s.ask_on_calls = on);
    log::info!("ask to record when a call or meeting starts: {on}");
    changed(&app);
}

/// "Remove the call's sound from my microphone"; applies from the next recording.
#[tauri::command]
pub fn set_echo_cancellation(app: AppHandle, state: State<'_, AppState>, on: bool) {
    state.update_settings(|s| s.echo_cancellation = on);
    log::info!("echo cancellation: {on}");
    changed(&app);
}

/// "On this computer" / "Notizli cloud (EU)" and the language; applies from
/// the next recording. Swiss German is on this computer only. Choosing this
/// computer starts the model download.
#[tauri::command]
pub fn set_transcription(app: AppHandle, state: State<'_, AppState>, on: String, language: String) {
    let language = if language == "swiss-german" { "swiss-german" } else { "any" }.to_string();
    let on = if on == "device" || language == "swiss-german" { "device" } else { "cloud" }.to_string();
    log::info!("transcription: {on}, {language}");
    state.update_settings(|s| {
        s.transcribe_on = on.clone();
        s.language = language.clone();
    });
    if on == "device" {
        let app2 = app.clone();
        let lang = crate::local::language(Some(&language));
        tauri::async_runtime::spawn(async move {
            let _ = crate::local::download(&app2, lang).await;
        });
    }
    changed(&app);
}

/// "Keep the sound after transcribing": 24 hours, or 0 to delete it right
/// away (also what is here now).
#[tauri::command]
pub fn set_keep_sound(app: AppHandle, state: State<'_, AppState>, hours: u32) {
    let hours = if hours == 0 { 0 } else { 24 };
    log::info!("keep the sound for {hours} hours");
    state.update_settings(|s| s.keep_sound_hours = hours);
    if hours == 0 {
        crate::uploader::expire_sound(&app, true);
    }
    changed(&app);
}

/// "When a transcript is ready": ask first, or send it by itself. Texts that
/// already wait keep waiting for a click.
#[tauri::command]
pub fn set_ask_before_sending(app: AppHandle, state: State<'_, AppState>, on: bool) {
    log::info!("ask before sending a text: {on}");
    state.update_settings(|s| s.ask_before_sending = on);
    changed(&app);
}

/// "Try again" after a failed model download.
#[tauri::command]
pub fn download_models(app: AppHandle, state: State<'_, AppState>) {
    let lang = crate::local::language(Some(state.settings.lock().unwrap().language.as_str()));
    tauri::async_runtime::spawn(async move {
        let _ = crate::local::download(&app, lang).await;
    });
}

#[tauri::command]
pub fn set_open_at_login(app: AppHandle, on: bool) -> Res<()> {
    apply_open_at_login(&app, on)?;
    changed(&app);
    Ok(())
}

/// Register (or remove) Notizli as a login item, started with --hidden.
pub fn apply_open_at_login(app: &AppHandle, on: bool) -> Res<()> {
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app.autolaunch();
    if on { launcher.enable() } else { launcher.disable() }.map_err(|e| format!("Couldn't change the login item: {e}"))?;
    app.state::<AppState>().update_settings(|s| s.open_at_login = Some(on));
    log::info!("open at login: {on}");
    Ok(())
}

// ---- call detection -----------------------------------------------------------

#[tauri::command]
pub fn prompt_view(app: AppHandle) -> Option<prompt::View> {
    prompt::current(&app)
}

/// "Record" in the box.
#[tauri::command]
pub async fn prompt_record(app: AppHandle) -> Res<()> {
    let user = app.state::<AppState>().watcher.lock().unwrap().answered();
    let view = prompt::current(&app);
    let from_calendar = view.as_ref().is_some_and(|v| v.asks_about_meeting());
    // The meeting and its line as the box showed them: the list may have
    // been refreshed (or failed) since.
    let meeting = view.and_then(|v| v.meeting()).map(|(id, line)| (id, Some(line)));
    prompt::hide(&app);
    let app_name = user.map(|u| u.app);
    if from_calendar {
        log::info!("record (calendar meeting)");
    } else {
        log::info!("record ({})", app_name.as_deref().unwrap_or("Call"));
    }
    // The calendar box is about a meeting in a room, unless a call is running.
    let in_person = from_calendar && notizli_engine::mic_users().is_empty();
    match start(app.clone(), Some(record_title(from_calendar, app_name)), meeting, in_person).await {
        Ok(_) => {
            reveal(&app);
            Ok(())
        }
        Err(e) => {
            focus(&app);
            notice(&app, e.clone());
            Err(e)
        }
    }
}

/// "Not now" in the box.
#[tauri::command]
pub fn prompt_dismiss(app: AppHandle) {
    if let Some(u) = app.state::<AppState>().watcher.lock().unwrap().answered() {
        log::info!("not now ({})", u.app);
    }
    prompt::hide(&app);
}

/// "Keep recording" in the countdown or under "Still recording?".
#[tauri::command]
pub fn prompt_keep(app: AppHandle) {
    let state = app.state::<AppState>();
    // Under "Still recording?" a running call is still watched for its end.
    if !prompt::current(&app).is_some_and(|v| v.still_recording()) {
        state.watcher.lock().unwrap().stop_countdown();
    }
    state.long.lock().unwrap().keep();
    log::info!("keep recording");
    prompt::hide(&app);
}

/// "Finish now" in the countdown.
#[tauri::command]
pub fn prompt_finish_now(app: AppHandle) {
    let state = app.state::<AppState>();
    state.watcher.lock().unwrap().stop_countdown();
    state.long.lock().unwrap().keep();
    log::info!("finish now");
    prompt::hide(&app);
    finish_in_background(&app);
}

/// Finish without the window asking (countdown, tray menu). The window
/// learns the result from the "finished" event.
pub fn finish_in_background(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        match finish_recording(app.clone()).await {
            Ok(view) => {
                let _ = app.emit("finished", view);
            }
            Err(e) => {
                log::warn!("finishing: {e}");
                notice(&app, e);
            }
        }
    });
}

// ---- transcribing again ---------------------------------------------------------

/// The text of the recording in progress (or being finished), when it changed
/// since `version`.
#[tauri::command]
pub fn live_text(state: State<'_, AppState>, version: u64) -> Option<crate::live::LiveText> {
    let progress = state.local.live.lock().unwrap().as_ref().map(|j| j.progress.clone());
    let progress = progress.or_else(|| state.local.finishing.lock().unwrap().clone())?;
    progress.text_since(version)
}

// ---- finished texts -------------------------------------------------------------

/// A finished text: the copy on disk while it isn't sent, else the last one in memory.
#[tauri::command]
pub fn transcript_text(state: State<'_, AppState>, id: String) -> Option<Vec<crate::local::TextLine>> {
    let meta = state.store.get(&id); // also: only ids of recordings here reach the disk
    let on_disk = meta.and_then(|m| std::fs::read(state.store.transcript_path(&m.id)).ok()).and_then(|d| serde_json::from_slice(&d).ok());
    let text = on_disk.or_else(|| state.local.last_text.lock().unwrap().as_ref().filter(|(i, _)| *i == id).map(|(_, t)| t.clone()))?;
    Some(crate::local::text_lines(&text))
}

/// The user closed the finished text: forget the copy in memory.
#[tauri::command]
pub fn close_text(state: State<'_, AppState>) {
    *state.local.last_text.lock().unwrap() = None;
}

/// "Send to Notizli" for a text that waits here.
#[tauri::command]
pub fn send_transcript(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    if state.token().is_none() {
        return Err("Pair this computer with your Notizli account first.".into());
    }
    state.store.release(&id).map_err(|e| e.to_string())?;
    log::info!("sending the text of {id} on request");
    changed(&app);
    state.upload.kick.notify_one();
    Ok(())
}

/// "Copy text", through the system rather than the web view's clipboard.
#[tauri::command]
pub fn copy_transcript(app: AppHandle, state: State<'_, AppState>, id: String, text: String) -> Res<()> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard().write_text(text).map_err(|e| format!("The text couldn't be copied: {e}"))?;
    if let Some(mut m) = state.store.get(&id).filter(|m| m.status == Status::Held && !m.copied) {
        m.copied = true;
        let _ = state.store.save(&m);
        changed(&app);
    }
    Ok(())
}

/// Transcribe a sent recording again: `method` is "any" or "swiss-german" (on
/// this computer) or "cloud". The new text replaces the meeting's.
#[tauri::command]
pub async fn transcribe_again(app: AppHandle, id: String, method: String) -> Res<()> {
    let state = app.state::<AppState>();
    let how = method_of(&method).ok_or("Unknown way to transcribe.")?;
    let meta = state.store.get(&id).filter(|m| m.status == Status::Sent).ok_or("The sound of this meeting is no longer on this computer.")?;
    let meeting = meta.meeting_id.clone().ok_or("This recording isn't on Notizli yet.")?;
    let token = state.token().ok_or("Pair this computer with your Notizli account first.")?;
    let to = if method == "cloud" { "cloud" } else { "device" };
    state.api.check_again(&token, &meeting, to).await.map_err(|e| e.to_string())?;
    state.store.again(&id, how).map_err(|e| e.to_string())?;
    log::info!("transcribing {id} again: {method}");
    changed(&app);
    state.upload.kick.notify_one();
    Ok(())
}

fn method_of(name: &str) -> Option<Method> {
    match name {
        "cloud" => Some(Method { transcribe: None, language: None }),
        "any" | "swiss-german" => Some(Method { transcribe: Some("device".into()), language: Some(name.into()) }),
        _ => None,
    }
}

/// "Delete now": the sound of a sent recording. The meeting on notizli.ch stays.
#[tauri::command]
pub fn delete_sound(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    if state.store.get(&id).is_some_and(|m| m.status == Status::Sent) {
        state.store.discard(&id).map_err(|e| e.to_string())?;
        log::info!("deleted the sound of {id} on request");
    }
    changed(&app);
    Ok(())
}

// ---- unsent recordings --------------------------------------------------------

/// Try now instead of waiting for the next automatic retry.
#[tauri::command]
pub fn upload_now(state: State<'_, AppState>, id: Option<String>) {
    for mut m in state.store.list() {
        if m.status == Status::Ready && id.as_deref().is_none_or(|i| i == m.id) {
            m.retry_after = 0;
            let _ = state.store.save(&m);
        }
    }
    state.upload.kick.notify_one();
}

/// "Transcribe on this computer" for a recording too large for the cloud, in
/// the language chosen in the window.
#[tauri::command]
pub fn use_this_computer(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    let language = state.settings.lock().unwrap().language.clone();
    state.store.use_this_computer(&id, &language).map_err(|e| e.to_string())?;
    log::info!("{id} is too large for the cloud: transcribing it here ({language})");
    changed(&app);
    state.upload.kick.notify_one();
    Ok(())
}

#[tauri::command]
pub fn show_in_folder(app: AppHandle, state: State<'_, AppState>, id: Option<String>) -> Res<()> {
    let target = match id {
        Some(id) => state.store.audio_path(&id),
        None => state.store.folder().to_path_buf(),
    };
    if target.is_file() {
        app.opener().reveal_item_in_dir(&target).map_err(|e| e.to_string())
    } else {
        app.opener().open_path(target.display().to_string(), None::<&str>).map_err(|e| e.to_string())
    }
}

#[tauri::command]
pub async fn save_copy(app: AppHandle, id: String) -> Res<Option<String>> {
    let state = app.state::<AppState>();
    let meta: Meta = state.store.get(&id).ok_or("That recording no longer exists.")?;
    let source = state.store.audio_path(&id);
    let name: String = meta.title.chars().map(|c| if "\\/:*?\"<>|".contains(c) { '-' } else { c }).collect();
    let dialog = app.dialog().file().set_file_name(format!("{name}.webm")).add_filter("WebM audio", &["webm"]);
    let chosen = tauri::async_runtime::spawn_blocking(move || dialog.blocking_save_file()).await.map_err(|e| e.to_string())?;
    let Some(path) = chosen.and_then(|p| p.into_path().ok()) else { return Ok(None) };
    std::fs::copy(&source, &path).map_err(|e| format!("Couldn't save the copy: {e}"))?;
    Ok(Some(path.display().to_string()))
}

/// The folder with the log file and the health reports of past recordings.
#[tauri::command]
pub fn open_diagnostics(app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    let dir = state.data_dir.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    app.opener().open_path(dir.display().to_string(), None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn discard_unsent(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    if state.upload.current.lock().unwrap().as_deref() == Some(id.as_str()) {
        return Err("This recording is uploading right now.".into());
    }
    let working = state.local.working.lock().unwrap().as_ref().is_some_and(|(w, _)| *w == id);
    // Transcribing again: only that is cancelled, the meeting and the sound stay.
    if state.store.get(&id).is_some_and(|m| m.again()) {
        state.store.undo_again(&id, None).map_err(|e| e.to_string())?;
        if working {
            state.local.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        log::info!("transcribing {id} again was cancelled");
        changed(&app);
        return Ok(());
    }
    if working {
        return Err("This recording is being transcribed right now.".into());
    }
    crate::local::drop_live(&state, &id);
    state.store.discard(&id).map_err(|e| e.to_string())?;
    changed(&app);
    Ok(())
}

/// Message for a failed upload, and whether it is final.
pub fn upload_error_view(e: &ApiError) -> (&'static str, String) {
    let kind = match e {
        ApiError::Unauthorized => "unauthorized",
        ApiError::TooLarge => "too_large",
        ApiError::TooLong => "too_long",
        e if e.retryable() => "retry",
        _ => "rejected",
    };
    (kind, e.to_string())
}

pub fn retry_later(meta: &mut Meta, error: &str) {
    meta.attempts += 1;
    meta.last_error = Some(error.to_string());
    meta.retry_after = now_unix() + notizli_core::store::backoff_secs(meta.attempts);
}

#[cfg(test)]
mod tests {

    #[test]
    fn recording_reads_the_settings_under_one_lock() {
        let settings = std::sync::Mutex::new(notizli_core::account::Settings { mic_device: Some("usb".into()), echo_cancellation: false, ..Default::default() });
        assert_eq!(recorder_settings(&settings), (Some("usb".to_string()), false));
        // Locking twice in one statement used to deadlock Record; the lock is free again.
        assert!(settings.try_lock().is_ok());
    }

    use super::*;

    #[test]
    fn kept_recordings_of_this_account_only_and_the_cloud_only_in_time() {
        let m: Meta = serde_json::from_value(serde_json::json!({
            "id": "a", "title": "Weekly", "started_at": "2026-12-15T07:00:00Z", "channel_layout": "mono", "mime": "audio/webm",
            "status": "sent", "transcribe": "device", "language": "swiss-german", "meeting_id": "m1", "kept_until": 100_000, "account": "a@example.com"
        }))
        .unwrap();
        let list = vec![m];
        let v = kept_views(&list, Some("a@example.com"), 50_000);
        assert_eq!((v.len(), v[0].method, v[0].cloud), (1, "swiss-german", true));
        assert!(!kept_views(&list, Some("a@example.com"), 95_000)[0].cloud);
        assert!(kept_views(&list, Some("a@example.com"), 100_000).is_empty(), "its time is over");
        assert!(kept_views(&list, Some("b@example.com"), 50_000).is_empty(), "another account");
        assert!(method_of("cloud").is_some_and(|m| m.transcribe.is_none()) && method_of("x").is_none());
    }

    #[test]
    fn a_recording_from_the_in_person_box_keeps_the_desktop_default_title() {
        assert!(record_title(true, None).starts_with("Desktop recording — "));
        assert!(record_title(true, Some("Zoom".into())).starts_with("Desktop recording — "));
        assert!(record_title(false, Some("Zoom".into())).starts_with("Zoom call — "));
    }
}
