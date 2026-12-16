//! The menu bar (macOS) / notification area (Windows) icon: start or finish
//! a recording, open the window, quit.

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use std::sync::Mutex;

use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::commands;
use crate::state::AppState;
use crate::updates;

const ID: &str = "main";

pub struct Tray {
    menu: Menu<Wry>,
    record: MenuItem<Wry>,
    /// "Restart to update to …", in the menu only while an update is ready.
    update: MenuItem<Wry>,
    update_shown: Mutex<bool>,
    /// "Now: …" / "Next: …", greyed out, only while there is one.
    calendar: MenuItem<Wry>,
    calendar_shown: Mutex<bool>,
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let record = MenuItem::with_id(app, "record", "Start recording", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open Notizli", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Notizli", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&record, &open, &PredefinedMenuItem::separator(app)?, &quit])?;
    let mut tray = TrayIconBuilder::with_id(ID).menu(&menu).tooltip("Notizli").on_menu_event(|app, event| match event.id().as_ref() {
        "record" => toggle_recording(app),
        "open" => commands::focus(app),
        "quit" => quit_app(app),
        "update" => {
            if let Err(e) = updates::install(app) {
                commands::notice(app, e);
            }
        }
        _ => {}
    });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    let update = MenuItem::with_id(app, "update", "Restart to update", true, None::<&str>)?;
    let calendar = MenuItem::with_id(app, "calendar", "", false, None::<&str>)?;
    app.manage(Tray { menu, record, update, update_shown: Mutex::new(false), calendar, calendar_shown: Mutex::new(false) });
    Ok(())
}

/// Keep the menu in step with the recording. Menu changes wait for the main
/// thread, so they all happen there: a background thread holding a lock
/// below while waiting for it would hang a command running there that wants
/// the same lock. On the main thread this runs at once.
pub fn refresh(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || apply(&handle));
}

fn apply(app: &AppHandle) {
    let recording = app.state::<AppState>().is_recording();
    if let Some(t) = app.try_state::<Tray>() {
        let _ = t.record.set_text(if recording { "Finish recording" } else { "Start recording" });
        let ready = updates::ready(app).filter(|_| !recording);
        if let Some(v) = &ready {
            let _ = t.update.set_text(format!("Restart to update to {v}"));
        }
        let mut shown = t.update_shown.lock().unwrap();
        if ready.is_some() != *shown {
            let changed = if ready.is_some() { t.menu.insert(&t.update, 0) } else { t.menu.remove(&t.update) };
            if changed.is_ok() {
                *shown = ready.is_some();
            }
        }
        // After the update line when there is one.
        let line = crate::calendar::view(app).and_then(|v| crate::calendar::menu_line(&v));
        if let Some(l) = &line {
            let _ = t.calendar.set_text(l);
        }
        let mut cal_shown = t.calendar_shown.lock().unwrap();
        if line.is_some() != *cal_shown {
            let changed = if line.is_some() { t.menu.insert(&t.calendar, usize::from(*shown)) } else { t.menu.remove(&t.calendar) };
            if changed.is_ok() {
                *cal_shown = line.is_some();
            }
        }
    }
    if let Some(tray) = app.tray_by_id(ID) {
        let _ = tray.set_tooltip(Some(if recording { "Notizli — recording" } else { "Notizli" }));
    }
}

fn toggle_recording(app: &AppHandle) {
    if app.state::<AppState>().is_recording() {
        commands::finish_in_background(app);
        return;
    }
    commands::focus(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = commands::start_recording(app.clone(), None, None, None).await {
            commands::notice(&app, e);
        }
    });
}

fn quit_app(app: &AppHandle) {
    if app.state::<AppState>().is_recording() {
        commands::focus(app);
        let _ = app.emit("confirm-quit", ());
    } else {
        app.exit(0);
    }
}
