//! Recordings on disk until the server has accepted them.
//!
//! `<data>/unsent/<id>.webm` is the audio, `<id>.json` its metadata and
//! `<id>.health.json` the engine's health report. Once the server answered 202
//! the health report moves to `logs/` (the last 30 are kept) and the sound
//! stays for 24 hours (status Sent), so the meeting can be transcribed again
//! another way; `expire` then deletes it. With "Delete right away" in
//! Settings it is deleted at once.
//!
//! With "Ask me first" a text made on this computer (`<id>.transcript.json`)
//! waits here (status Held) until the user sends or deletes it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use notizli_engine::webm;

const KEEP_LOGS: usize = 30;

/// The largest sound file the cloud takes (notizli.ch: recordingLimits.ts).
pub const CLOUD_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// The longest meeting, and the longest text, notizli.ch keeps when the text
/// was made on this computer (notizli.ch: browserAsr/limits.ts).
pub const TEXT_MAX_MS: u64 = 12 * 3600 * 1000;
pub const TEXT_MAX_CHARS: usize = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Being recorded (or the app stopped while recording).
    Recording,
    /// Complete, waiting to be uploaded.
    Ready,
    /// Over a limit (the sound for the cloud, or the text): kept, not retried.
    TooLarge,
    /// The server has it; only the sound is kept, until `kept_until`.
    Sent,
    /// The text is made and stays on this computer until the user sends or
    /// deletes it; the sound goes at `kept_until`.
    Held,
}

/// How a recording is (or was) transcribed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Method {
    pub transcribe: Option<String>,
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub title: String,
    /// ISO-8601 (UTC) time the recording started.
    pub started_at: String,
    pub channel_layout: String,
    pub mime: String,
    pub status: Status,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Unix time before which no automatic retry happens.
    #[serde(default)]
    pub retry_after: u64,
    /// Recovered after the app stopped mid-recording.
    #[serde(default)]
    pub recovered: bool,
    /// The calendar meeting this recording is for: "g:…"/"m:…", or "none"
    /// when the user said "Not this meeting". None: the server matches by time.
    #[serde(default)]
    pub calendar_ref: Option<String>,
    /// That meeting's line ("Weekly sync · 14:00 · Teams"), shown while
    /// recording; never uploaded.
    #[serde(default)]
    pub calendar_line: Option<String>,
    /// "device": transcribed on this computer, only the text is sent; None or
    /// "cloud": the audio is uploaded. Fixed when the recording starts.
    #[serde(default)]
    pub transcribe: Option<String>,
    /// "any" or "swiss-german".
    #[serde(default)]
    pub language: Option<String>,
    /// The meeting on notizli.ch, once accepted. A recording that is Ready
    /// and has one is being transcribed again: it replaces that meeting's text.
    #[serde(default)]
    pub meeting_id: Option<String>,
    /// Unix time at which the sound is deleted, once accepted.
    #[serde(default)]
    pub kept_until: Option<u64>,
    /// The account that has the meeting.
    #[serde(default)]
    pub account: Option<String>,
    /// While transcribing again: how the text on notizli.ch was made.
    #[serde(default)]
    pub before: Option<Method>,
    /// The user clicked "Send to Notizli": don't hold the text again.
    #[serde(default)]
    pub send: bool,
    /// The user copied the text while it was held.
    #[serde(default)]
    pub copied: bool,
}

impl Meta {
    pub fn method(&self) -> Method {
        Method { transcribe: self.transcribe.clone(), language: self.language.clone() }
    }

    fn set_method(&mut self, m: Method) {
        self.transcribe = m.transcribe;
        self.language = m.language;
    }

    /// Being transcribed again (the meeting is already on notizli.ch).
    pub fn again(&self) -> bool {
        self.meeting_id.is_some() && self.status != Status::Sent
    }


    /// Too large for the cloud, but short enough to be transcribed on this computer.
    pub fn can_go_on_device(&self) -> bool {
        self.status == Status::TooLarge && !self.on_device() && self.duration_ms <= TEXT_MAX_MS
    }

    pub fn on_device(&self) -> bool {
        self.transcribe.as_deref() == Some("device")
    }
}

pub struct Store {
    unsent: PathBuf,
    logs: PathBuf,
}

pub fn now_unix() -> u64 {
    OffsetDateTime::now_utc().unix_timestamp().max(0) as u64
}

/// Seconds to wait before the next automatic try, after `attempts` failures.
pub fn backoff_secs(attempts: u32) -> u64 {
    const STEPS: [u64; 7] = [0, 60, 120, 300, 600, 1_800, 3_600];
    STEPS[(attempts as usize).min(STEPS.len() - 1)]
}

impl Store {
    pub fn open(data_dir: &Path) -> io::Result<Store> {
        let s = Store { unsent: data_dir.join("unsent"), logs: data_dir.join("logs") };
        fs::create_dir_all(&s.unsent)?;
        fs::create_dir_all(&s.logs)?;
        Ok(s)
    }

    pub fn folder(&self) -> &Path {
        &self.unsent
    }

    pub fn audio_path(&self, id: &str) -> PathBuf {
        self.unsent.join(format!("{id}.webm"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.unsent.join(format!("{id}.json"))
    }

    pub fn health_path(&self, id: &str) -> PathBuf {
        self.unsent.join(format!("{id}.health.json"))
    }

    /// The text made on this computer, kept until the server accepted it.
    pub fn transcript_path(&self, id: &str) -> PathBuf {
        self.unsent.join(format!("{id}.transcript.json"))
    }

    /// Reserve a new recording (status Recording) and return its metadata.
    pub fn create(&self, title: &str, started: OffsetDateTime) -> io::Result<Meta> {
        let stamp = started.to_offset(time::UtcOffset::UTC);
        let base = format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            stamp.year(),
            stamp.month() as u8,
            stamp.day(),
            stamp.hour(),
            stamp.minute(),
            stamp.second()
        );
        let mut id = base.clone();
        let mut n = 1;
        while self.meta_path(&id).exists() || self.audio_path(&id).exists() {
            n += 1;
            id = format!("{base}-{n}");
        }
        let meta = Meta {
            id,
            title: title.to_string(),
            started_at: stamp.format(&Rfc3339).unwrap_or_default(),
            channel_layout: "mono".into(),
            mime: webm::MIME.into(),
            status: Status::Recording,
            duration_ms: 0,
            size: 0,
            attempts: 0,
            last_error: None,
            retry_after: 0,
            recovered: false,
            calendar_ref: None,
            calendar_line: None,
            transcribe: None,
            language: None,
            meeting_id: None,
            kept_until: None,
            account: None,
            before: None,
            send: false,
            copied: false,
        };
        self.save(&meta)?;
        Ok(meta)
    }

    /// Write metadata atomically (temp file + rename).
    pub fn save(&self, meta: &Meta) -> io::Result<()> {
        let tmp = self.unsent.join(format!("{}.json.tmp", meta.id));
        fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
        fs::rename(&tmp, self.meta_path(&meta.id))
    }

    pub fn get(&self, id: &str) -> Option<Meta> {
        let data = fs::read(self.meta_path(id)).ok()?;
        serde_json::from_slice(&data).ok()
    }

    /// Every recording on this computer, oldest first (also the sent ones whose sound is kept).
    pub fn list(&self) -> Vec<Meta> {
        let mut out: Vec<Meta> = fs::read_dir(&self.unsent)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?;
                if id.ends_with(".health") || id.ends_with(".transcript") {
                    return None;
                }
                self.get(id)
            })
            .collect();
        out.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
        out
    }

    /// The server accepted the recording as `meeting_id`: keep its sound for
    /// `keep_secs` more (0: delete it now), and its health report in the logs.
    /// Transcribing again doesn't make it stay longer.
    pub fn accepted(&self, id: &str, meeting_id: &str, account: Option<String>, keep_secs: u64) -> io::Result<()> {
        let health = self.health_path(id);
        if health.exists() {
            let _ = fs::rename(&health, self.logs.join(format!("{id}.health.json")));
            self.prune_logs();
        }
        if let Some(mut meta) = self.get(id).filter(|_| keep_secs > 0 && self.audio_path(id).exists()) {
            let until = meta.kept_until.unwrap_or_else(|| now_unix() + keep_secs);
            if until > now_unix() {
                meta.status = Status::Sent;
                meta.meeting_id = Some(meeting_id.to_string());
                meta.account = account;
                meta.kept_until = Some(until);
                meta.before = None;
                meta.attempts = 0;
                meta.last_error = None;
                meta.retry_after = 0;
                self.save(&meta)?;
                let _ = fs::remove_file(self.transcript_path(id));
                return Ok(());
            }
        }
        self.discard(id)
    }

    /// The text is made, but not sent: keep it here for the user (`why`:
    /// there is nothing to send). The sound stays `keep_secs` more.
    pub fn hold(&self, id: &str, keep_secs: u64, why: Option<String>) -> io::Result<()> {
        let mut meta = self.get(id).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "that recording no longer exists"))?;
        meta.status = Status::Held;
        meta.kept_until = Some(now_unix() + keep_secs);
        meta.attempts = 0;
        meta.retry_after = 0;
        meta.last_error = why;
        self.save(&meta)?;
        if keep_secs == 0 {
            let _ = fs::remove_file(self.audio_path(id));
        }
        Ok(())
    }

    /// "Send to Notizli": queue a held text.
    pub fn release(&self, id: &str) -> io::Result<()> {
        let mut meta = self
            .get(id)
            .filter(|m| m.status == Status::Held && self.transcript_path(id).exists())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "this transcript is no longer on this computer"))?;
        meta.status = Status::Ready;
        meta.send = true;
        self.save(&meta)
    }

    /// Delete the sound of held texts whose time is over (`all`: of every
    /// one); the texts stay. Returns their ids.
    pub fn expire_held_sound(&self, now: u64, all: bool) -> Vec<String> {
        self.list()
            .into_iter()
            .filter(|m| m.status == Status::Held && (all || m.kept_until.is_none_or(|t| t <= now)))
            .filter(|m| fs::remove_file(self.audio_path(&m.id)).is_ok())
            .map(|m| m.id)
            .collect()
    }

    /// Queue a sent recording to be transcribed again as `method`.
    pub fn again(&self, id: &str, method: Method) -> io::Result<Meta> {
        let gone = || io::Error::new(io::ErrorKind::NotFound, "the sound of this recording is no longer on this computer");
        let mut meta = self.get(id).filter(|m| m.status == Status::Sent && m.meeting_id.is_some()).ok_or_else(gone)?;
        if !self.audio_path(id).exists() {
            return Err(gone());
        }
        let _ = fs::remove_file(self.transcript_path(id));
        meta.before = Some(meta.method());
        meta.set_method(method);
        meta.status = Status::Ready;
        meta.attempts = 0;
        meta.last_error = None;
        meta.retry_after = 0;
        self.save(&meta)?;
        Ok(meta)
    }

    /// A recording too large for the cloud: transcribe it on this computer instead.
    pub fn use_this_computer(&self, id: &str, language: &str) -> io::Result<()> {
        let mut meta = self
            .get(id)
            .filter(|m| m.can_go_on_device() && self.audio_path(id).exists())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "this recording can't be transcribed on this computer"))?;
        meta.set_method(Method { transcribe: Some("device".into()), language: Some(language.into()) });
        meta.status = Status::Ready;
        meta.attempts = 0;
        meta.last_error = None;
        meta.retry_after = 0;
        self.save(&meta)
    }

    /// Transcribing again was cancelled or refused: the text on notizli.ch
    /// stays, and so does the sound until its time.
    pub fn undo_again(&self, id: &str, why: Option<String>) -> io::Result<()> {
        let Some(mut meta) = self.get(id).filter(Meta::again) else { return Ok(()) };
        let _ = fs::remove_file(self.transcript_path(id));
        if let Some(m) = meta.before.take() {
            meta.set_method(m);
        }
        meta.status = Status::Sent;
        meta.attempts = 0;
        meta.retry_after = 0;
        meta.last_error = why;
        self.save(&meta)
    }

    /// Delete the sound whose time is over (`all`: every sent recording's),
    /// except of the recordings in `busy`. Returns the deleted ids.
    pub fn expire(&self, now: u64, all: bool, busy: &[String]) -> Vec<String> {
        self.list()
            .into_iter()
            .filter(|m| m.meeting_id.is_some() && !busy.contains(&m.id))
            .filter(|m| m.kept_until.is_none_or(|t| t <= now) || (all && m.status == Status::Sent))
            .filter(|m| self.discard(&m.id).is_ok())
            .map(|m| m.id)
            .collect()
    }

    /// Delete a recording on the user's request.
    pub fn discard(&self, id: &str) -> io::Result<()> {
        for p in [self.audio_path(id), self.health_path(id), self.transcript_path(id), self.meta_path(id)] {
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn prune_logs(&self) {
        let mut logs: Vec<PathBuf> = fs::read_dir(&self.logs).into_iter().flatten().flatten().map(|e| e.path()).collect();
        logs.sort();
        while logs.len() > KEEP_LOGS {
            let _ = fs::remove_file(logs.remove(0));
        }
    }

    /// At startup: recordings still marked Recording were interrupted (crash,
    /// power loss). Make their files complete and queue them for upload.
    /// Returns the recovered ones.
    pub fn recover(&self) -> Vec<Meta> {
        let mut recovered = Vec::new();
        for mut meta in self.list().into_iter().filter(|m| m.status == Status::Recording) {
            let audio = self.audio_path(&meta.id);
            match webm::repair(&audio, 20) {
                Ok(r) if r.duration_ms > 0 => {
                    meta.status = Status::Ready;
                    meta.duration_ms = r.duration_ms;
                    meta.size = fs::metadata(&audio).map(|m| m.len()).unwrap_or(0);
                    meta.recovered = true;
                    if self.save(&meta).is_ok() {
                        recovered.push(meta);
                    }
                }
                // Nothing usable was written (stopped within the first seconds).
                _ => {
                    let _ = self.discard(&meta.id);
                }
            }
        }
        recovered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!("notizli-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (Store::open(&dir).unwrap(), dir)
    }

    #[test]
    fn lifecycle() {
        let (s, _) = store("life");
        let t = OffsetDateTime::from_unix_timestamp(1_790_000_000).unwrap();
        let mut a = s.create("Weekly", t).unwrap();
        let b = s.create("Second", t).unwrap();
        assert_ne!(a.id, b.id);
        assert_eq!(a.started_at, "2026-09-21T14:13:20Z");
        fs::write(s.audio_path(&a.id), b"x").unwrap();
        fs::write(s.health_path(&a.id), b"{}").unwrap();
        fs::write(s.transcript_path(&a.id), b"{}").unwrap();
        a.status = Status::Ready;
        s.save(&a).unwrap();
        assert_eq!(s.list().len(), 2);
        assert_eq!(s.get(&a.id).unwrap().status, Status::Ready);
        s.accepted(&a.id, "m1", None, 0).unwrap();
        assert_eq!(s.list().len(), 1);
        assert!(!s.transcript_path(&a.id).exists());
        s.discard(&b.id).unwrap();
        assert!(s.list().is_empty());
    }

    #[test]
    fn a_held_text_stays_until_it_is_sent_and_only_its_sound_expires() {
        let (s, _) = store("held");
        let mut m = s.create("Weekly", OffsetDateTime::now_utc()).unwrap();
        m.status = Status::Ready;
        m.transcribe = Some("device".into());
        s.save(&m).unwrap();
        fs::write(s.audio_path(&m.id), b"x").unwrap();
        fs::write(s.transcript_path(&m.id), b"{}").unwrap();
        s.hold(&m.id, 100, None).unwrap();
        let until = s.get(&m.id).unwrap().kept_until.unwrap();
        assert!(s.expire(until + 1, true, &[]).is_empty(), "never deleted like a sent one");
        assert!(s.expire_held_sound(until - 1, false).is_empty());
        assert_eq!(s.expire_held_sound(until, false), vec![m.id.clone()]);
        assert!(s.transcript_path(&m.id).exists() && !s.audio_path(&m.id).exists());
        s.release(&m.id).unwrap();
        let r = s.get(&m.id).unwrap();
        assert_eq!((r.status, r.send), (Status::Ready, true));
        assert!(s.release(&m.id).is_err(), "already queued");
        s.accepted(&m.id, "m1", None, 86_400).unwrap();
        assert!(s.list().is_empty(), "sent, and no sound left to keep");
        assert!(!s.transcript_path(&m.id).exists());
    }

    #[test]
    fn a_sent_recording_keeps_its_sound_until_its_time() {
        let (s, _) = store("kept");
        let mut m = s.create("Weekly", OffsetDateTime::now_utc()).unwrap();
        m.status = Status::Ready;
        m.transcribe = Some("device".into());
        m.language = Some("swiss-german".into());
        s.save(&m).unwrap();
        fs::write(s.audio_path(&m.id), b"x").unwrap();
        fs::write(s.transcript_path(&m.id), b"{}").unwrap();
        s.accepted(&m.id, "m1", Some("a@example.com".into()), 86_400).unwrap();
        let sent = s.get(&m.id).unwrap();
        assert_eq!((sent.status, sent.meeting_id.as_deref()), (Status::Sent, Some("m1")));
        assert!(!s.transcript_path(&m.id).exists() && s.audio_path(&m.id).exists());
        let until = sent.kept_until.unwrap();
        assert!(s.expire(until - 1, false, &[]).is_empty());

        // Again, another way; refused: back to how it was.
        let any = Method { transcribe: Some("device".into()), language: Some("any".into()) };
        assert!(s.again(&m.id, any.clone()).unwrap().again());
        assert!(s.again(&m.id, any.clone()).is_err(), "already queued");
        s.undo_again(&m.id, Some("no".into())).unwrap();
        let back = s.get(&m.id).unwrap();
        assert_eq!((back.status, back.language.as_deref(), back.last_error.as_deref()), (Status::Sent, Some("swiss-german"), Some("no")));

        // Again, accepted: the new method, and no extra time.
        s.again(&m.id, any).unwrap();
        s.accepted(&m.id, "m1", None, 999_999).unwrap();
        let done = s.get(&m.id).unwrap();
        assert_eq!((done.language.as_deref(), done.kept_until, done.before), (Some("any"), Some(until), None));

        assert!(s.expire(until, false, std::slice::from_ref(&m.id)).is_empty(), "busy");
        assert_eq!(s.expire(until, false, &[]), vec![m.id.clone()]);
        assert!(!s.audio_path(&m.id).exists() && s.list().is_empty());
    }

    #[test]
    fn a_recording_too_large_for_the_cloud_can_be_transcribed_here() {
        let (s, _) = store("large");
        let mut m = s.create("Workshop", OffsetDateTime::now_utc()).unwrap();
        fs::write(s.audio_path(&m.id), b"x").unwrap();
        m.status = Status::Ready;
        m.duration_ms = 6 * 3600 * 1000;
        s.save(&m).unwrap();
        assert!(s.use_this_computer(&m.id, "any").is_err(), "not refused by the cloud");
        m.status = Status::TooLarge;
        m.last_error = Some("too large".into());
        m.attempts = 1;
        s.save(&m).unwrap();
        s.use_this_computer(&m.id, "swiss-german").unwrap();
        let now = s.get(&m.id).unwrap();
        assert!(now.on_device() && now.status == Status::Ready && now.last_error.is_none() && now.attempts == 0);
        assert_eq!(now.language.as_deref(), Some("swiss-german"));

        // Over 12 hours notizli.ch wouldn't take the text either.
        m.duration_ms = TEXT_MAX_MS + 1;
        s.save(&m).unwrap();
        assert!(!m.can_go_on_device() && s.use_this_computer(&m.id, "any").is_err());
        // Nor can it go the same way twice.
        m.duration_ms = 1;
        m.transcribe = Some("device".into());
        assert!(!m.can_go_on_device());
    }

    #[test]
    fn only_sent_recordings_expire() {
        let (s, _) = store("expire");
        let mut m = s.create("Not sent", OffsetDateTime::now_utc()).unwrap();
        m.status = Status::Ready;
        s.save(&m).unwrap();
        assert!(s.expire(u64::MAX, true, &[]).is_empty());
        assert!(s.again(&m.id, m.method()).is_err());
        assert_eq!(s.list().len(), 1);
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_secs(0), 0);
        assert_eq!(backoff_secs(1), 60);
        assert_eq!(backoff_secs(50), 3_600);
    }

    #[test]
    fn recovers_an_interrupted_recording() {
        let (s, _) = store("recover");
        let meta = s.create("Crashed", OffsetDateTime::now_utc()).unwrap();
        let mut w = webm::WebmWriter::create(&s.audio_path(&meta.id), 1, 312, 20, "test").unwrap();
        for i in 0..250u64 {
            w.write_packet(i * 20, &[0xF8, 0xFF, 0xFE]);
        }
        std::mem::forget(w); // the app died here
        let empty = s.create("Nothing", OffsetDateTime::now_utc()).unwrap();

        let rec = s.recover();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].id, meta.id);
        assert_eq!(rec[0].duration_ms, 4_000);
        assert!(rec[0].recovered);
        assert_eq!(s.get(&meta.id).unwrap().status, Status::Ready);
        assert!(s.get(&empty.id).is_none(), "an empty interrupted recording is dropped");
    }

    #[test]
    fn old_meta_without_calendar_fields_loads() {
        let m: Meta = serde_json::from_str(
            r#"{"id":"a","title":"Zoom call — 1 Oct 2026, 09:00","started_at":"2026-10-01T07:00:00Z","channel_layout":"mono","mime":"audio/webm","status":"ready"}"#,
        )
        .unwrap();
        assert_eq!(m.calendar_ref, None);
        assert_eq!(m.calendar_line, None);
    }
}
