//! The pairing: the device token lives in the OS credential store (Windows
//! Credential Manager, macOS Keychain); who it belongs to and where to upload
//! are ordinary settings.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Development builds keep their own pairing, so they never read (macOS would
/// ask for the password) or overwrite the installed app's.
const SERVICE: &str = if cfg!(debug_assertions) { "ch.notizli.recorder.dev" } else { "ch.notizli.recorder" };
const TOKEN_USER: &str = "device-token";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// The account this recorder is paired with (shown, never used to authenticate).
    #[serde(default)]
    pub paired_email: Option<String>,
    #[serde(default)]
    pub device_label: Option<String>,
    #[serde(default)]
    pub upload_url: Option<String>,
    /// Microphone device id; None follows the system default.
    #[serde(default)]
    pub mic_device: Option<String>,
    /// Ask "Record this call?" when a call app or browser uses the microphone.
    #[serde(default = "yes")]
    pub ask_on_calls: bool,
    /// Start at login; `None` until decided (turned on at the first start).
    #[serde(default)]
    pub open_at_login: Option<bool>,
    /// Remove the call's sound from the microphone while recording.
    #[serde(default = "yes")]
    pub echo_cancellation: bool,
    /// Where recordings are transcribed: "cloud" (the audio goes to notizli.ch)
    /// or "device" (on this computer; only the text is sent).
    #[serde(default = "cloud")]
    pub transcribe_on: String,
    /// "any" or "swiss-german" (Swiss German is on this computer only).
    #[serde(default = "any")]
    pub language: String,
    /// Hours the sound stays on this computer after it was transcribed, so it
    /// can be transcribed again; 0 deletes it right away.
    #[serde(default = "a_day")]
    pub keep_sound_hours: u32,
    /// Show a text made on this computer and wait for "Send to Notizli",
    /// instead of sending it by itself.
    #[serde(default)]
    pub ask_before_sending: bool,
}

fn a_day() -> u32 {
    24
}

fn cloud() -> String {
    "cloud".into()
}

fn any() -> String {
    "any".into()
}

fn yes() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Settings { paired_email: None, device_label: None, upload_url: None, mic_device: None, ask_on_calls: true, open_at_login: None, echo_cancellation: true, transcribe_on: cloud(), language: any(), keep_sound_hours: a_day(), ask_before_sending: false }
    }
}

pub struct SettingsFile(PathBuf);

impl SettingsFile {
    pub fn new(data_dir: &Path) -> Self {
        SettingsFile(data_dir.join("settings.json"))
    }

    pub fn load(&self) -> Settings {
        fs::read(&self.0).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }

    pub fn save(&self, s: &Settings) -> io::Result<()> {
        if let Some(dir) = self.0.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.0.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(s)?)?;
        fs::rename(tmp, &self.0)
    }
}

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, TOKEN_USER).map_err(|e| e.to_string())
}

/// The device token, if paired.
pub fn load_token() -> Result<Option<String>, String> {
    // Development builds only: a test pairing without the credential store
    // (end-to-end tests against a local server). Release builds ignore it.
    if cfg!(debug_assertions) {
        if let Some(t) = std::env::var("NOTIZLI_DEV_TOKEN").ok().filter(|t| !t.is_empty()) {
            return Ok(Some(t));
        }
    }
    match entry()?.get_password() {
        Ok(t) if !t.is_empty() => Ok(Some(t)),
        Ok(_) => Ok(None),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

pub fn save_token(token: &str) -> Result<(), String> {
    entry()?.set_password(token).map_err(|e| e.to_string())
}

pub fn delete_token() -> Result<(), String> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_settings_ask_on_calls() {
        assert!(Settings::default().ask_on_calls);
        let old: Settings = serde_json::from_str(r#"{"paired_email":"a@b.ch"}"#).unwrap();
        assert!(old.ask_on_calls);
        assert_eq!(old.open_at_login, None);
    }

    #[test]
    fn texts_are_sent_by_themselves_unless_asked_otherwise() {
        assert!(!Settings::default().ask_before_sending);
        let old: Settings = serde_json::from_str(r#"{"paired_email":"a@b.ch"}"#).unwrap();
        assert!(!old.ask_before_sending);
    }

    #[test]
    fn echo_cancellation_is_on_unless_turned_off() {
        assert!(Settings::default().echo_cancellation);
        let old: Settings = serde_json::from_str(r#"{"paired_email":"a@b.ch"}"#).unwrap();
        assert!(old.echo_cancellation, "settings saved before 0.5.0 get it on");
        let off: Settings = serde_json::from_str(r#"{"echo_cancellation":false}"#).unwrap();
        assert!(!off.echo_cancellation);
    }
}
