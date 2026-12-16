# Notizli Desktop 2

The Notizli desktop recorder, rebuilt as a Tauri app with a Rust recording
engine, for Windows 10/11 and macOS 14.4+. It records a meeting on the user's
own computer (never as a bot): the room microphone on channel 0 and the call's
sound on channel 1. It saves the recording to disk as it goes, then uploads it
to https://notizli.ch, which transcribes it into minutes and action items.

It replaces the Electron recorder (`Joel-bre/notizli-desktop-selfhost`), whose
Windows capture recorded digital silence for Teams on laptop speakers. For the
investigation behind the design, see `native/win-audio-helper/FINDINGS.md` in
that repository.

To try it: [TESTING.md](TESTING.md).

## Layout

| Path | What |
|---|---|
| `crates/engine` | Recording engine: capture per platform, mixer, Opus encoder, crash-safe WebM writer, health report. |
| `crates/core` | notizli.ch API (pairing, upload, upcoming meetings), pairing links, device token in the OS credential store, the queue of recordings waiting for upload. |
| `crates/rec-cli` | `notizli-rec`: records to a file and prints a plain result. A hardware check without the app; `record-test.bat` runs it by double-click on Windows. |
| `crates/asr` | Transcription on this computer (0.6.0): the same Parakeet models, pause cutting and speaker separation as notizli.ch's "On this computer" in the browser, run natively with ONNX Runtime. `notizli-asr-bench` measures speed and compares with a browser transcript; `speed-test.bat` runs it by drag-and-drop on Windows. |
| `app/src-tauri` | The app's Rust side: commands for the window, uploader, deep links, keep-awake, quit guard, call detection, the "Record this call?" box, the menu bar icon. |
| `app/ui` | The window: plain HTML/CSS/JS in the Notizli brand (no framework, no build step). |

## How recording works

- **Two sources, two clocks.** The microphone and the call are captured on their
  own threads, each pushing mono audio into a buffer. A mixer driven by the
  wall clock takes 10 ms from each every 10 ms (silence where a source has
  nothing), so a device disappearing never stalls the other channel. Buffers
  keep ~60 ms in reserve, trim 10 ms when a device runs fast, and re-prime when
  it runs dry. The channels never drift apart.
- **Windows.** Microphone: WASAPI shared capture of the chosen device, or of the
  default, reopened when the default changes or the device fails. The call:
  WASAPI *endpoint loopback of the speaker the meeting app is playing on*,
  chosen from the active audio sessions on every output device (call apps such
  as Teams/Zoom/Webex first, then browsers, then anything else, else the default
  speaker). It is re-checked every second and switched once chosen twice in a
  row. During a call (a call app or browser holding a microphone), only that
  app's sound counts: other apps' notification sounds on another speaker never
  move the capture. Per-app capture (process loopback) is not used: on the affected laptop it
  returned only digital silence, for every app.
- **macOS 14.4+.** Microphone: a Core Audio IOProc on the chosen or default
  input. The call: a private Core Audio process tap on everything the Mac plays
  (the "System Audio Recording" permission, not Screen Recording), read through
  an aggregate device that is rebuilt when the output device changes.
- **File.** 48 kHz Opus in WebM, 96 kbps stereo (48 kbps mono). Clusters of 2 s
  are written and synced as they complete, so a crash loses at most ~2 s; the
  app repairs interrupted files at the next start and queues them for upload.
  Everything is also kept in memory, so a failing disk doesn't lose the meeting.
- **Echo cancellation.** On laptop speakers the microphone hears the call (or a
  video) about as loud as the call channel. The call channel is exactly what
  the computer played, so it is the reference: every 10 ms the mixer runs
  WebRTC's AEC3 (crate `aec3`, pure Rust, `crates/engine/src/echo.rs`) and the
  cleaned microphone replaces the raw one. Echo removal only (plus AEC3's
  high-pass filter below ~80 Hz), no noise suppression or gain control, with a gentler suppressor than WebRTC's default
  (the default chopped the user's voice when both sides talked at once). On a
  laptop-speaker test it removed 27-44 dB of echo and kept the voice alone
  within ~1 dB; when both talk at once the voice can still sound a little
  choppy. The first seconds, and a moment after a speaker change, let some echo
  through while it adapts. If it fails or crashes, the recording carries on
  with the raw microphone and the health report says so. Switch: "Remove the call's sound from my
  microphone" (on by default); `notizli-rec --no-echo-cancel`.
- **Health report.** Every recording gets `<id>.health.json`: levels of both
  sides every 10 s, what was being recorded, device switches, gaps, and a plain
  verdict. It contains no audio and no words.

## Online call or in person

The window asks which one it is. "In person" records the microphone only (one
channel, never the computer's own sound); the speakers are told apart by voice,
like the other side of a call. It is selected by itself when the calendar
meeting on now has no video link and no call app or browser is using a
microphone; Record in the box for such a meeting does the same. During an
in-person recording "The call ended" never appears, and if a call app or
browser holds the microphone for 10 s the window warns that the other side
isn't recorded.

## Call detection

Notizli starts at login and lives in the menu bar / notification area
(closing the window hides it). Once a second it asks the system which apps
are using a microphone: Core Audio's process list on macOS, the active audio
sessions on every microphone on Windows. No permission is needed, and it never
looks at window titles, websites or sound.

- A call app (Teams, Zoom, Webex, Slack, WhatsApp, Discord, Skype, FaceTime)
  or a browser holding the microphone for 10 s while not recording: a small
  box at the top right asks "You're in a call (Zoom). Record it?" (Record /
  Not now, gone after 60 s, asked once per call).
- While recording, when every call app and browser has let go for 5 s: "The
  call ended. Finishing in 60 seconds" (Finish now / Keep recording); with no
  answer it finishes and uploads.
- Any recording, with or without a call, after 4 hours: "Still recording?"
  (Finish now / Keep recording); with no answer it finishes after 10 minutes,
  while a call still fits the cloud's 200 MB. "Keep recording" asks again 4
  hours later. Always on, also unpaired (`LongWatcher`).
- It never records without a click (Swiss law requires consent).
- Switches in the window: "Ask me to record when a call or meeting starts", "Open
  Notizli when I log in" (both on by default). Only while paired.
- `notizli-rec calls` prints what detection sees, for checking a computer.
- Debug builds: `NOTIZLI_FAKE_HOURS=<h>` pretends a recording started that
  much earlier, to try "Still recording?".
- Debug builds: `NOTIZLI_FAKE_CALL=<seconds>` pretends Zoom holds the
  microphone for that long, to try the box without a call.

Design: `docs/superpowers/specs/2026-10-08-call-detection-design.md`.


## Calendar

When the paired account has a calendar connected on notizli.ch, the recorder
asks notizli.ch for the meetings of the next 3 hours (titles and times only,
never who is invited; kept in memory only):

- The "Record it?" box names the meeting on now ("Weekly sync · 14:00 · Teams").
- While recording, the window shows "For: <meeting> — Not this meeting".
- The upload tells notizli.ch that meeting (`calendar_event_id`), or `none`
  after "Not this meeting". Without either, notizli.ch matches by start time.
- The window shows the meeting on now as a ticked "This recording is for: …"
  (untick → not linked), or the next meeting within 3 hours; the menu bar's
  first line says "Now: …" or "Next: …". The list is fetched every 5 minutes
  while paired, and when the window gets focus.
- A meeting with no video link (in person or by phone) gets the box at its
  start: "Starting now. Record it?" (once, within 2 minutes of the start,
  gone after 60 s). Same switch as the call box, now "Ask me to record when a
  call or meeting starts".
- When the calendar is offered but not connected, the window suggests
  connecting it (opens notizli.ch/settings).

Recording always starts first; a slow or missing answer changes nothing.
Debug builds: `NOTIZLI_FAKE_UPCOMING=<file.json>` reads that file instead of
asking notizli.ch. Design: `docs/superpowers/specs/2026-10-14-calendar-design.md`.

## Automatic updates

Installed copies check the newest **published** release
(`releases/latest/download/latest.json`) at start and every 6 hours, download
it in the background, and show "Notizli X is ready → Restart to update" in
the window and the menu bar / notification area menu (never while
recording). Started at login, Notizli installs a waiting update right away.
Drafts never reach anyone. Development builds don't update.

Every update file is signed with the **update key**; the app only installs
files signed with it (public half in `tauri.conf.json`, `plugins.updater`).
The private half and its password are the secrets `TAURI_SIGNING_PRIVATE_KEY`
and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`, backed up in Joel's password
manager. **If the key is lost, installed copies can never update again**
(everyone would have to reinstall by hand). Each release needs a higher
`version` in `Cargo.toml`.

Design: `docs/superpowers/specs/2026-10-12-auto-update-design.md`.

## Transcription on this computer (0.6.0)

Settings: **Transcription** "On this computer" or "Notizli cloud (EU)", and
**Language** "Any language" or "Swiss German" (Swiss German is on this
computer only). The choice is fixed per recording when it starts.

- The speech models (about 700 MB per language) download once from
  `notizli.ch/asr-assets/m/…` into `<app data>/models`, resuming after a break
  and checked against sizes and SHA-256 in `crates/asr/src/models.rs`.
- After Stop, the uploader transcribes the saved WebM here (processor only),
  keeps the text as `unsent/<id>.transcript.json`, and sends it to
  `POST /api/public/recorder/transcript` (JSON, device token). The text
  shows in the window while the meeting runs (memory only).
- The finished text stays on the screen until the user closes it (memory only);
  the file is deleted once it is sent. With "Ask me first" (Settings, "When a
  transcript is ready") it isn't sent: the recording gets status `held` and
  waits in Settings, "Saved transcripts", until the user sends or deletes it.
  Its sound goes after the same 24 hours. A recording without any speech is
  kept there too, as there is nothing to send.
- After the 202 the sound stays in `unsent/` for 24 hours (status `sent`; a
  setting deletes it right away), for cloud recordings too. "Transcribe again"
  sends new text, or the sound for the cloud, with the `meeting_id` it
  replaces; `POST /api/public/recorder/again` is asked first, so a server
  without the feature never makes a second meeting.
- Limits: the cloud takes 200 MB of sound (not uploaded when over it; the
  window offers "Transcribe on this computer"), and notizli.ch keeps texts of
  up to 12 hours or 1 million characters. Over those, the recording stays in
  `unsent/` (status `too_large`) until the user deletes it; no retries.
- A recording that starts while a transcription runs stops it; it starts again
  after the recording.
- Measured on an M-series Mac: 26–46x real time (an hour of meeting in about
  1.3–2.3 minutes), 1.2–2.9 GB memory at the peak; text within 3–6 % of the
  browser's words on the same files (rounding differences, same timings).
- Processor only on purpose: ONNX Runtime's automatic device choice handed the
  encoder to Core ML, which compiled a copy per input length and reached 15 GB.

Credits: NVIDIA Parakeet TDT 0.6B v3 (CC BY 4.0); Swiss German fine-tune by
Flurin17 (CC BY-NC 4.0, used with the author's agreement); Silero VAD (MIT);
pyannote segmentation 3.0 (MIT); WeSpeaker ResNet34 (CC BY 4.0); ONNX Runtime
(MIT).

## Server contract (unchanged)

`POST /api/public/recorder/pair-preview`, `/pair` and `/upload` exactly as the
Electron recorder used them: `audio` (WebM), `title`, `started_at`,
`channel_layout` (`mic_remote` or `mono`), bearer device token. The base URL
can be changed at build time with `NOTIZLI_BASE_URL`.

## Security

- The device token lives in the Windows Credential Manager / macOS Keychain and
  is only used by the Rust side; the window never sees it.
- Pairing links are accepted only as `notizli-sh://pair?token=ccp_pair_…`, are
  previewed first ("Pair this recorder with …?", Cancel focused, names the
  current account when switching), and are refused during a recording.
- Strict CSP, no remote content, server text is always shown as text.

## Build

```
cargo test                      # engine + core + test tool (any OS)
cargo build -p notizli-rec      # the test tool
cd app && npm ci && npx tauri build   # the app (Windows or macOS)
```

On Linux the app crate needs the WebKitGTK development packages (see CI).
Recording itself only works on Windows and macOS.

CI (`.github/workflows/ci.yml`) runs the tests on all three systems and uploads
the Windows installer, the macOS app and the Windows test tool as artifacts on
every push. It never publishes a release.

## Releasing

Bump `version` in `Cargo.toml`, push, then run **Actions → Release (draft)**.
It builds the Windows installer and the macOS .dmg and attaches them to a
*draft* release; publish it by hand on GitHub when ready.

The Mac app is signed with Joel's Developer ID and notarized by Apple (app
and .dmg), so it opens without warnings and keeps its permissions across
updates. That needs these repository secrets (Settings → Secrets and
variables → Actions); the release fails clearly if one is missing:

| Secret | What |
|---|---|
| `APPLE_CERTIFICATE` | The "Developer ID Application" certificate with its private key, exported as .p12, base64 |
| `APPLE_CERTIFICATE_PASSWORD` | The .p12's password |
| `APPLE_SIGNING_IDENTITY` | `Developer ID Application: Joel Breguet (TEAMID)` |
| `APPLE_ID` | The Apple account (joel.devapps@gmail.com) |
| `APPLE_PASSWORD` | An app-specific password of that account, for notarization |
| `APPLE_TEAM_ID` | The 10-character Team ID |

The certificate in use expires on **1 Feb 2027**. Apps signed before then keep
working; for releases after that, create a new "Developer ID Application"
certificate (developer.apple.com → Certificates) and replace
`APPLE_CERTIFICATE` and `APPLE_CERTIFICATE_PASSWORD`. Same Team ID, so users'
permissions are kept.

CI test builds stay ad-hoc signed (fast, no Apple round trip) and contain no
update files. The release also needs the two update-key secrets (see
Automatic updates) and attaches `Notizli.app.tar.gz` and `latest.json`, which
installed copies use to update.

The files always have the same names, so these links always download the
newest published release (use them on notizli.ch):

- Windows: https://github.com/Joel-bre/Notizli_Desktop_2/releases/latest/download/Notizli-Setup.exe
- Mac (Apple Silicon): https://github.com/Joel-bre/Notizli_Desktop_2/releases/latest/download/Notizli.dmg

They work once a first release has been published (drafts don't count), and
only while this repository is public.

## Not done yet

- **Windows signing.** Windows builds are unsigned (SmartScreen warns). Needs
  a code-signing certificate as a secret. (macOS releases are signed and
  notarized; CI test builds are ad-hoc.)
- **macOS universal build** (Intel Macs): currently Apple Silicon only.
- **Noise suppression** (echo cancellation is done; see "How recording works").
- **Separate-track transcription on the server** (room vs. online speakers).
- **Graphics chip / Neural Engine** for on-device transcription (processor
  only in 0.6.0).
