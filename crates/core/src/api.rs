//! The Notizli server API: pairing, upload and upcoming meetings (contract fixed by the server).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::io::ReaderStream;

use crate::calendar::Upcoming;

/// Base URL of the Notizli server; override at build time with
/// `NOTIZLI_BASE_URL=https://staging.example cargo build`.
pub fn base_url() -> String {
    option_env!("NOTIZLI_BASE_URL").unwrap_or("https://notizli.ch").trim_end_matches('/').to_string()
}

pub fn pair_page_url() -> String {
    format!("{}/pair", base_url())
}

pub fn meeting_url(meeting_id: &str) -> String {
    format!("{}/meetings/{meeting_id}", base_url())
}

pub fn settings_url() -> String {
    format!("{}/settings", base_url())
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ApiError {
    #[error("Can't reach Notizli. Check the internet connection.")]
    Network(String),
    #[error("This recorder is no longer paired with your Notizli account.")]
    Unauthorized,
    #[error("The recording is larger than the 200 MB Notizli accepts.")]
    TooLarge,
    /// Text made on this computer that is over notizli.ch's limits.
    #[error("This recording is too long for one meeting: 12 hours or about 1 million characters at most.")]
    TooLong,
    #[error("This pairing link has expired or was already used. Start pairing again.")]
    PairingExpired,
    #[error("{0}")]
    PairingRejected(String),
    /// The server's own plain answer why a meeting can't be transcribed again.
    #[error("{0}")]
    Refused(String),
    #[error("Notizli didn't accept the request ({0}).")]
    BadRequest(String),
    #[error("Notizli had a problem ({0}). The recording is kept and will be sent again.")]
    Server(String),
}

impl ApiError {
    /// Worth trying again later with the same file and token.
    pub fn retryable(&self) -> bool {
        matches!(self, ApiError::Network(_) | ApiError::Server(_))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairPreview {
    pub email: String,
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Paired {
    pub device_token: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub upload_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Uploaded {
    pub meeting_id: String,
}

/// Form fields sent with a recording.
#[derive(Debug, Clone)]
pub struct UploadMeta {
    pub title: String,
    /// ISO-8601 time the recording started.
    pub started_at: String,
    pub channel_layout: String,
    /// The calendar meeting ("g:…"/"m:…"), or "none" for "Not this meeting";
    /// None lets the server match by `started_at`.
    pub calendar_event_id: Option<String>,
    /// Transcribing again: the meeting whose text this replaces.
    pub meeting_id: Option<String>,
}

#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    base: String,
}

impl Default for Api {
    fn default() -> Self {
        Self::new(&base_url())
    }
}

/// A short, plain message from a response body; never raw HTML (a proxy's
/// error page must not end up on screen).
fn plain(body: &str, content_type: &str) -> String {
    let t = body.trim();
    if content_type.contains("html") || t.starts_with('<') || t.is_empty() {
        return String::new();
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
        if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
            return e.chars().take(200).collect();
        }
    }
    t.chars().take(200).collect()
}

async fn read_error(resp: reqwest::Response) -> (u16, String) {
    let status = resp.status().as_u16();
    let ct = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let body = resp.text().await.unwrap_or_default();
    (status, plain(&body, &ct))
}

fn network(e: reqwest::Error) -> ApiError {
    ApiError::Network(e.to_string())
}

fn server_detail(status: u16, msg: &str) -> String {
    if msg.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {msg}")
    }
}

impl Api {
    pub fn new(base: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(120))
            .user_agent(concat!("NotizliRecorder/", env!("CARGO_PKG_VERSION")))
            .https_only(!base.starts_with("http://127.0.0.1") && !base.starts_with("http://localhost"))
            .build()
            .expect("HTTP client");
        Api { http, base: base.trim_end_matches('/').to_string() }
    }

    /// Who a pairing token belongs to, without using it up.
    pub async fn pair_preview(&self, pairing_token: &str) -> Result<PairPreview, ApiError> {
        let resp = self
            .http
            .post(format!("{}/api/public/recorder/pair-preview", self.base))
            .json(&serde_json::json!({ "pairing_token": pairing_token }))
            .send()
            .await
            .map_err(network)?;
        if resp.status().is_success() {
            return resp.json::<PairPreview>().await.map_err(|e| ApiError::Server(e.to_string()));
        }
        let (status, msg) = read_error(resp).await;
        Err(match status {
            404 => ApiError::PairingExpired,
            400 => ApiError::BadRequest(server_detail(status, &msg)),
            _ => ApiError::Server(server_detail(status, &msg)),
        })
    }

    /// Exchange a pairing token for this recorder's device token.
    pub async fn pair(&self, pairing_token: &str, device_label: &str) -> Result<Paired, ApiError> {
        let label: String = device_label.chars().take(80).collect();
        let resp = self
            .http
            .post(format!("{}/api/public/recorder/pair", self.base))
            .json(&serde_json::json!({ "pairing_token": pairing_token, "device_label": label }))
            .send()
            .await
            .map_err(network)?;
        if resp.status().is_success() {
            return resp.json::<Paired>().await.map_err(|e| ApiError::Server(e.to_string()));
        }
        let (status, msg) = read_error(resp).await;
        Err(match status {
            401 => {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("used") || lower.contains("expired") {
                    ApiError::PairingExpired
                } else {
                    ApiError::PairingRejected("This pairing token isn't valid. Start pairing again from notizli.ch/pair.".into())
                }
            }
            400 => ApiError::BadRequest(server_detail(status, &msg)),
            _ => ApiError::Server(server_detail(status, &msg)),
        })
    }

    /// The user's meetings in progress or within 3 hours: titles and times
    /// only. Any failure, including a server that predates the route, is an
    /// error the caller treats as "no calendar".
    pub async fn upcoming_meetings(&self, device_token: &str) -> Result<Upcoming, ApiError> {
        let resp = self
            .http
            .get(format!("{}/api/public/recorder/upcoming-meetings", self.base))
            .bearer_auth(device_token)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(network)?;
        if resp.status().is_success() {
            return resp.json::<Upcoming>().await.map_err(|e| ApiError::Server(format!("unexpected answer: {e}")));
        }
        let (status, msg) = read_error(resp).await;
        Err(match status {
            401 => ApiError::Unauthorized,
            _ => ApiError::Server(server_detail(status, &msg)),
        })
    }

    /// Upload a recording from disk, streaming it (never all in memory).
    /// `sent` is updated with the bytes sent so far.
    pub async fn upload(
        &self,
        upload_url: Option<&str>,
        device_token: &str,
        file: &Path,
        mime: &str,
        meta: &UploadMeta,
        sent: Arc<AtomicU64>,
    ) -> Result<Uploaded, ApiError> {
        let url = upload_url.map(str::to_string).unwrap_or_else(|| format!("{}/api/public/recorder/upload", self.base));
        let f = tokio::fs::File::open(file).await.map_err(|e| ApiError::Network(format!("can't read the recording: {e}")))?;
        let len = f.metadata().await.map_err(|e| ApiError::Network(e.to_string()))?.len();
        sent.store(0, Ordering::Relaxed);
        let counter = sent.clone();
        let stream = ReaderStream::with_capacity(f, 256 * 1024).map(move |chunk| {
            if let Ok(c) = &chunk {
                counter.fetch_add(c.len() as u64, Ordering::Relaxed);
            }
            chunk
        });
        let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("webm");
        let part = reqwest::multipart::Part::stream_with_length(reqwest::Body::wrap_stream(stream), len)
            .file_name(format!("recording.{ext}"))
            .mime_str(mime)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        let title: String = meta.title.chars().take(200).collect();
        let mut form = reqwest::multipart::Form::new()
            .text("title", title)
            .text("started_at", meta.started_at.clone())
            .text("channel_layout", meta.channel_layout.clone());
        if let Some(id) = &meta.calendar_event_id {
            form = form.text("calendar_event_id", id.clone());
        }
        if let Some(id) = &meta.meeting_id {
            form = form.text("meeting_id", id.clone());
        }
        let form = form.part("audio", part);
        let resp = self.http.post(url).bearer_auth(device_token).multipart(form).send().await.map_err(network)?;
        if resp.status().is_success() {
            return resp.json::<Uploaded>().await.map_err(|e| ApiError::Server(format!("unexpected answer: {e}")));
        }
        let (status, msg) = read_error(resp).await;
        Err(match status {
            401 => ApiError::Unauthorized,
            413 => ApiError::TooLarge,
            400 => ApiError::BadRequest(server_detail(status, &msg)),
            _ => ApiError::Server(server_detail(status, &msg)),
        })
    }
}

impl Api {
    /// A transcript made on this computer (0.6.0+): the text, no audio.
    /// `body` follows the server's DesktopTranscript (title, started_at,
    /// channel_layout, calendar_event_id, language, duration_sec, utterances).
    pub async fn upload_transcript(&self, device_token: &str, body: &serde_json::Value) -> Result<Uploaded, ApiError> {
        let url = format!("{}/api/public/recorder/transcript", self.base);
        let resp = self.http.post(url).bearer_auth(device_token).json(body).send().await.map_err(network)?;
        if resp.status().is_success() {
            return resp.json::<Uploaded>().await.map_err(|e| ApiError::Server(format!("unexpected answer: {e}")));
        }
        let (status, msg) = read_error(resp).await;
        Err(match status {
            401 => ApiError::Unauthorized,
            413 => ApiError::TooLong,
            400 | 403 | 404 => ApiError::BadRequest(server_detail(status, &msg)),
            _ => ApiError::Server(server_detail(status, &msg)),
        })
    }

    /// Whether the text of `meeting_id` can be replaced now, by text made on
    /// this computer ("device") or in the cloud ("cloud"). Asked before any
    /// work, and because a server without this feature would otherwise make a
    /// second meeting.
    pub async fn check_again(&self, device_token: &str, meeting_id: &str, to: &str) -> Result<(), ApiError> {
        let resp = self
            .http
            .post(format!("{}/api/public/recorder/again", self.base))
            .bearer_auth(device_token)
            .json(&serde_json::json!({ "meeting_id": meeting_id, "to": to }))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(network)?;
        let is_json = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|t| t.contains("json"));
        if resp.status().is_success() && is_json {
            return Ok(());
        }
        let status = resp.status().as_u16();
        // A site without the route answers with its own "not found" page.
        if !is_json && (status == 404 || status == 405 || status < 400) {
            return Err(ApiError::Refused("Notizli can't transcribe a meeting again yet. Try later.".into()));
        }
        let (status, msg) = read_error(resp).await;
        Err(match status {
            401 => ApiError::Unauthorized,
            400..=499 if !msg.is_empty() => ApiError::Refused(msg),
            _ => ApiError::Server(server_detail(status, &msg)),
        })
    }

    /// Download `url` to `dest`, continuing a partial file (HTTP Range), and
    /// check its size and sha256. `done` counts the bytes on disk.
    pub async fn download_checked(&self, url: &str, dest: &Path, size: u64, sha256: &str, done: Arc<AtomicU64>) -> Result<(), ApiError> {
        use tokio::io::AsyncWriteExt;
        if let Some(dir) = dest.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(|e| ApiError::Network(format!("can't write {}: {e}", dir.display())))?;
        }
        let part = dest.with_extension("part");
        let mut have = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        if have > size {
            let _ = tokio::fs::remove_file(&part).await;
            have = 0;
        }
        done.fetch_add(have, Ordering::Relaxed);
        if have < size {
            let mut req = self.http.get(url).timeout(Duration::from_secs(3600));
            if have > 0 {
                req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
            }
            let resp = req.send().await.map_err(network)?;
            let status = resp.status().as_u16();
            if status == 200 && have > 0 {
                // The server ignored the range: start over.
                done.fetch_sub(have, Ordering::Relaxed);
                have = 0;
            } else if status != 200 && status != 206 {
                return Err(ApiError::Server(format!("download answered HTTP {status}")));
            }
            let mut f = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(have > 0)
                .truncate(have == 0)
                .open(&part)
                .await
                .map_err(|e| ApiError::Network(format!("can't write {}: {e}", part.display())))?;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(network)?;
                f.write_all(&chunk).await.map_err(|e| ApiError::Network(format!("can't write the download: {e}")))?;
                done.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            f.flush().await.map_err(|e| ApiError::Network(e.to_string()))?;
        }
        let part2 = part.clone();
        let digest = tokio::task::spawn_blocking(move || sha256_file(&part2)).await.map_err(|e| ApiError::Network(e.to_string()))?;
        let digest = digest.map_err(|e| ApiError::Network(format!("can't read the download: {e}")))?;
        if digest != sha256 {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(ApiError::Server(format!("{} arrived damaged; it will be downloaded again", dest.file_name().and_then(|n| n.to_str()).unwrap_or("a file"))));
        }
        tokio::fs::rename(&part, dest).await.map_err(|e| ApiError::Network(format!("can't save {}: {e}", dest.display())))?;
        Ok(())
    }
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_page_is_on_the_same_site() {
        assert_eq!(settings_url(), format!("{}/settings", base_url()));
    }
    use crate::testserver::{Reply, TestServer};

    #[tokio::test]
    async fn preview_and_pair() {
        let srv = TestServer::start(vec![
            Reply::json(200, r#"{"email":"a@example.com","expires_at":"2026-09-26T10:00:00Z"}"#),
            Reply::json(404, r#"{"error":"This pairing link has expired or was already used. Start pairing again."}"#),
            Reply::json(200, r#"{"device_token":"ccp_abc","label":"Desktop (windows)","upload_url":"https://notizli.ch/api/public/recorder/upload"}"#),
            Reply::text(401, "Pairing token already used"),
        ])
        .await;
        let api = Api::new(&srv.url());
        let p = api.pair_preview("ccp_pair_x").await.unwrap();
        assert_eq!(p.email, "a@example.com");
        assert_eq!(api.pair_preview("ccp_pair_x").await, Err(ApiError::PairingExpired));
        let paired = api.pair("ccp_pair_x", "Desktop (windows)").await.unwrap();
        assert_eq!(paired.device_token, "ccp_abc");
        assert_eq!(api.pair("ccp_pair_x", "x").await, Err(ApiError::PairingExpired));
        let reqs = srv.requests();
        assert_eq!(reqs[0].path, "/api/public/recorder/pair-preview");
        assert!(reqs[0].body_text().contains("\"pairing_token\":\"ccp_pair_x\""));
        assert!(reqs[2].body_text().contains("\"device_label\":\"Desktop (windows)\""));
    }

    #[tokio::test]
    async fn upload_streams_the_file_with_fields() {
        let srv = TestServer::start(vec![
            Reply::json(202, r#"{"meeting_id":"m-1"}"#),
            Reply::text(401, "Invalid token"),
            Reply::html(413, "<html><body>413 Request Entity Too Large</body></html>"),
            Reply::html(502, "<html>Bad gateway</html>"),
        ])
        .await;
        let dir = std::env::temp_dir().join(format!("notizli-core-upload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("rec.webm");
        std::fs::write(&file, vec![7u8; 300_000]).unwrap();
        let api = Api::new(&srv.url());
        let meta = UploadMeta { title: "Weekly".into(), started_at: "2026-09-26T08:00:00Z".into(), channel_layout: "mic_remote".into(), calendar_event_id: None, meeting_id: None };
        let sent = Arc::new(AtomicU64::new(0));
        let ok = api.upload(None, "tok", &file, "audio/webm", &meta, sent.clone()).await.unwrap();
        assert_eq!(ok.meeting_id, "m-1");
        assert_eq!(sent.load(Ordering::Relaxed), 300_000);
        assert_eq!(api.upload(None, "tok", &file, "audio/webm", &meta, sent.clone()).await, Err(ApiError::Unauthorized));
        assert_eq!(api.upload(None, "tok", &file, "audio/webm", &meta, sent.clone()).await, Err(ApiError::TooLarge));
        let e = api.upload(None, "tok", &file, "audio/webm", &meta, sent.clone()).await.unwrap_err();
        assert_eq!(e, ApiError::Server("HTTP 502".into()));
        assert!(e.retryable());
        assert!(!e.to_string().contains('<'));

        let r = &srv.requests()[0];
        assert_eq!(r.path, "/api/public/recorder/upload");
        assert_eq!(r.header("authorization").as_deref(), Some("Bearer tok"));
        let body = r.body_text();
        for needle in [
            "name=\"title\"\r\n\r\nWeekly",
            "name=\"started_at\"\r\n\r\n2026-09-26T08:00:00Z",
            "name=\"channel_layout\"\r\n\r\nmic_remote",
            "name=\"audio\"; filename=\"recording.webm\"",
            "Content-Type: audio/webm",
        ] {
            assert!(body.contains(needle), "missing {needle:?}");
        }
        assert!(r.body.len() > 300_000);
        assert!(!body.contains("calendar_event_id"), "no meeting → no field (time match)");
    }

    #[tokio::test]
    async fn network_errors_are_retryable() {
        let api = Api::new("http://127.0.0.1:9");
        let e = api.pair_preview("ccp_pair_x").await.unwrap_err();
        assert!(matches!(e, ApiError::Network(_)));
        assert!(e.retryable());
    }

    #[tokio::test]
    async fn upcoming_meetings_with_the_device_token() {
        let srv = TestServer::start(vec![
            Reply::json(200, r#"{"available":true,"connected":false,"providers":[],"now":null,"meetings":[]}"#),
            Reply::text(404, "Not found"),
        ])
        .await;
        let api = Api::new(&srv.url());
        let u = api.upcoming_meetings("tok").await.unwrap();
        assert!(u.available && !u.connected && u.meetings.is_empty());
        assert!(api.upcoming_meetings("tok").await.is_err());
        let r = &srv.requests()[0];
        assert_eq!(r.path, "/api/public/recorder/upcoming-meetings");
        assert_eq!(r.header("authorization").as_deref(), Some("Bearer tok"));
    }

    #[tokio::test]
    async fn upload_names_the_calendar_meeting_when_known() {
        let srv = TestServer::start(vec![Reply::json(202, r#"{"meeting_id":"m-2"}"#)]).await;
        let dir = std::env::temp_dir().join(format!("notizli-core-upload-cal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("rec.webm");
        std::fs::write(&file, vec![7u8; 1000]).unwrap();
        let api = Api::new(&srv.url());
        let meta = UploadMeta {
            title: "Zoom call — 14 Oct 2026, 15:03".into(),
            started_at: "2026-10-14T13:03:00Z".into(),
            channel_layout: "mic_remote".into(),
            calendar_event_id: Some("m:AAMk1=/+x".into()),
            meeting_id: Some("m-2".into()),
        };
        api.upload(None, "tok", &file, "audio/webm", &meta, Arc::new(AtomicU64::new(0))).await.unwrap();
        let body = srv.requests()[0].body_text();
        assert!(body.contains("name=\"calendar_event_id\"\r\n\r\nm:AAMk1=/+x"), "{body}");
        assert!(body.contains("name=\"meeting_id\"\r\n\r\nm-2"));
        assert!(body.contains("name=\"title\"\r\n\r\nZoom call — 14 Oct 2026, 15:03"));
    }

    #[tokio::test]
    async fn asks_before_transcribing_again() {
        let srv = TestServer::start(vec![
            Reply::json(200, r#"{"ok":true}"#),
            Reply::json(409, r#"{"error":"The minutes are still being written."}"#),
            Reply::html(404, "<html>Not found</html>"),
            Reply::html(200, "<html>the website</html>"),
            Reply::json(401, r#"{"error":"Invalid token"}"#),
        ])
        .await;
        let api = Api::new(&srv.url());
        api.check_again("tok", "m1", "cloud").await.unwrap();
        assert_eq!(api.check_again("tok", "m1", "device").await, Err(ApiError::Refused("The minutes are still being written.".into())));
        for _ in 0..2 {
            let e = api.check_again("tok", "m1", "device").await.unwrap_err();
            assert!(matches!(&e, ApiError::Refused(m) if m.contains("yet")), "{e:?}");
        }
        assert_eq!(api.check_again("tok", "m1", "device").await, Err(ApiError::Unauthorized));
        assert_eq!(srv.requests()[0].path, "/api/public/recorder/again");
        assert!(srv.requests()[0].body_text().contains("cloud"));
    }

    #[tokio::test]
    async fn sends_a_transcript_and_reads_refusals() {
        let srv = TestServer::start(vec![
            Reply::json(202, r#"{"meeting_id":"m1"}"#),
            Reply::text(403, "Transcription on this computer isn't available for this account yet."),
        ])
        .await;
        let api = Api::new(&srv.url());
        let body = serde_json::json!({ "language": "swiss-german", "duration_sec": 3.0, "utterances": [] });
        assert_eq!(api.upload_transcript("ccp_x", &body).await.unwrap().meeting_id, "m1");
        let e = api.upload_transcript("ccp_x", &body).await.unwrap_err();
        assert!(matches!(&e, ApiError::BadRequest(m) if m.contains("isn't available")), "{e:?}");
        let r = &srv.requests()[0];
        assert_eq!(r.header("authorization").as_deref(), Some("Bearer ccp_x"));
        assert!(r.body_text().contains("swiss-german"));
    }

    #[tokio::test]
    async fn download_checks_the_file_and_starts_over_when_the_range_is_ignored() {
        let srv = TestServer::start(vec![Reply::text(200, "hello world"), Reply::text(200, "hello world")]).await;
        let api = Api::new(&srv.url());
        let dir = std::env::temp_dir().join(format!("notizli-dl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dest = dir.join("a/model.onnx");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(dest.with_extension("part"), b"hel").unwrap();
        let done = Arc::new(AtomicU64::new(0));
        let sha = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
        api.download_checked(&format!("{}/m", srv.url()), &dest, 11, sha, done.clone()).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello world");
        assert_eq!(done.load(Ordering::Relaxed), 11);
        assert_eq!(srv.requests()[0].header("range").as_deref(), Some("bytes=3-"));
        // A wrong checksum: refused, nothing kept.
        let other = dir.join("b.onnx");
        let e = api.download_checked(&format!("{}/m", srv.url()), &other, 11, &"0".repeat(64), Arc::new(AtomicU64::new(0))).await.unwrap_err();
        assert!(e.to_string().contains("damaged"), "{e}");
        assert!(!other.exists() && !other.with_extension("part").exists());
    }
}
