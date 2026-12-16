//! Once a second: which call apps and browsers use the microphone, and
//! whether to ask "Record this call?" or count down after the call ended.
//! Only while paired and "Ask me to record when a call or meeting starts" is on.
//! Always: "Still recording?" after 4 hours, so a forgotten recording ends.

use std::time::{Duration, Instant};

use notizli_engine::{mic_users, CallWatcher, LongEvent, MicUser, WatchEvent};
use tauri::{AppHandle, Manager};

use crate::state::AppState;
use crate::{commands, prompt};

const EVERY: Duration = Duration::from_secs(1);

pub fn spawn(app: AppHandle) {
    let started = Instant::now();
    if let Err(e) = std::thread::Builder::new().name("notizli-detect".into()).spawn(move || run(&app, started)) {
        log::warn!("call detection did not start: {e}");
    }
}

fn run(app: &AppHandle, started: Instant) {
    let mut last: Vec<String> = Vec::new();
    let mut call_s = 0;
    loop {
        std::thread::sleep(EVERY);
        let state = app.state::<AppState>();
        watch_length(app, &state);
        let fake = fake_users(started);
        let in_person = watch_in_person(app, &state, &mut call_s, || fake.clone().unwrap_or_else(mic_users));
        let enabled = (state.token().is_some() || fake.is_some()) && state.settings.lock().unwrap().ask_on_calls;
        if !enabled {
            *state.watcher.lock().unwrap() = CallWatcher::default();
            if prompt::current(app).is_some_and(|v| !v.still_recording()) {
                prompt::hide(app);
            }
            continue;
        }
        let users = fake.unwrap_or_else(mic_users);
        let names: Vec<String> = users.iter().map(|u| u.app.clone()).collect();
        if names != last {
            log::info!("using the microphone: {}", if names.is_empty() { "no call app or browser".to_string() } else { names.join(", ") });
            last = names;
        }
        let recording = state.is_recording();
        let event = state.watcher.lock().unwrap().update(Instant::now(), &users, recording);
        match event {
            Some(WatchEvent::Ask(user)) => {
                log::info!("asking whether to record ({})", user.app);
                prompt::ask(app, &user);
            }
            // In a room, an app letting go of the microphone doesn't end the meeting.
            Some(WatchEvent::Countdown { .. }) if in_person => state.watcher.lock().unwrap().stop_countdown(),
            Some(WatchEvent::Countdown { seconds }) => {
                log::info!("the call ended: finishing in {seconds} s unless kept");
                state.long.lock().unwrap().step_aside();
                prompt::countdown(app, seconds);
            }
            Some(WatchEvent::Hide) => prompt::hide(app),
            Some(WatchEvent::Finish) => {
                log::info!("finishing: nobody answered the countdown");
                prompt::hide(app);
                commands::finish_in_background(app);
            }
            None => {}
        }
    }
}

/// How long a call app or browser holds the microphone before an in-person
/// recording says that the other side isn't recorded.
const CALL_IN_ROOM_S: u32 = 10;

/// Whether an in-person recording runs. If a call starts meanwhile, the
/// window warns: only the microphone is being recorded.
fn watch_in_person(app: &AppHandle, state: &AppState, held_s: &mut u32, users: impl FnOnce() -> Vec<MicUser>) -> bool {
    let labels = state.recording.lock().unwrap().as_ref().filter(|a| a.in_person).map(|a| a.labels.clone());
    let Some(labels) = labels else {
        *held_s = 0;
        return false;
    };
    let user = users().into_iter().next();
    *held_s = if user.is_some() { *held_s + 1 } else { 0 };
    let name = user.filter(|_| *held_s >= CALL_IN_ROOM_S).map(|u| u.app).unwrap_or_default();
    let mut l = labels.lock().unwrap();
    if l.call_app != name {
        l.call_app = name;
        drop(l);
        commands::changed(app);
    }
    true
}

/// "Still recording?" after 4 hours; without an answer the recording finishes.
fn watch_length(app: &AppHandle, state: &AppState) {
    let elapsed = state.recording.lock().unwrap().as_ref().map(|a| running_for(a.started));
    let free = prompt::current(app).is_none();
    let event = state.long.lock().unwrap().update(elapsed, free);
    match event {
        Some(LongEvent::Ask { hours, seconds }) => {
            log::info!("recording for {hours} h: finishing in {seconds} s unless kept");
            prompt::still_recording(app, hours, seconds);
        }
        Some(LongEvent::Hide) => {
            if prompt::current(app).is_some_and(|v| v.still_recording()) {
                prompt::hide(app);
            }
        }
        Some(LongEvent::Finish) => {
            log::info!("finishing: nobody answered \"Still recording?\"");
            prompt::hide(app);
            commands::finish_in_background(app);
        }
        None => {}
    }
}

/// Debug builds: `NOTIZLI_FAKE_HOURS=<h>` pretends every recording started
/// that much earlier, to try "Still recording?" without waiting.
fn running_for(started: Instant) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(h) = std::env::var("NOTIZLI_FAKE_HOURS").ok().and_then(|h| h.parse::<f64>().ok()) {
        return started.elapsed() + Duration::from_secs_f64(h * 3600.0);
    }
    started.elapsed()
}

/// Debug builds only: `NOTIZLI_FAKE_CALL=<seconds>` pretends Zoom uses the
/// microphone for that long after start, to try the box without a call
/// (also unpaired).
#[cfg(debug_assertions)]
fn fake_users(started: Instant) -> Option<Vec<MicUser>> {
    let secs: u64 = std::env::var("NOTIZLI_FAKE_CALL").ok()?.parse().ok()?;
    let zoom = MicUser { app: "Zoom".into(), kind: notizli_engine::AppKind::Call };
    Some(if started.elapsed() < Duration::from_secs(secs) { vec![zoom] } else { Vec::new() })
}

#[cfg(not(debug_assertions))]
fn fake_users(_: Instant) -> Option<Vec<MicUser>> {
    None
}
