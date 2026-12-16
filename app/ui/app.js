// Notizli desktop recorder — the window. All work happens in the Rust side;
// this file shows state and forwards button presses. Server-provided text
// (emails, titles, errors) is always set with textContent, never as HTML.
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const screens = ["s-unpaired", "s-idle", "s-settings", "s-starting", "s-recording", "s-uploading", "s-ready", "s-done", "s-error"];

let S = null; // last state from Rust
// What the window is doing beyond the Rust state: null (follow state),
// "starting", "recordUnpaired", "settings", {uploading: id}, {ready: id}, {done: view}, {error: view}.
let mode = null;
let timerBase = { ms: 0, at: 0 };
let micsLoaded = false;
let shownMeetingId = null; // the meeting the tick-box offers
let inPerson = false; // "In person" is selected
let kindPicked = false; // the user chose it; until then the app suggests
let renaming = false; // "Rename": the title field shows under a calendar meeting
let micName = ""; // the microphone in use, for the line under "Start recording"
let draft = { id: null, lines: [] }; // the text while recording, shown until the final one
let finalText = null; // the finished text on the screen: {id, lines}
let infoClosed = null; // the transcript whose info box was closed
let liveVersion = 0; // the transcript text the window has (see live.rs)
let before = null; // the screen "Done" in Settings goes back to
let againFor = null; // the recording the "Transcribe again" choice was made for
// What the engine said about the last recording: {id, ok, text}.
let lastCheck = null;
// Recordings transcribed on this computer (for the wording after they are sent).
const onDevice = new Set();

// ---- helpers -----------------------------------------------------------------

function show(id) {
  for (const s of screens) $(s).hidden = s !== id;
  $("settings-btn").hidden = !S || !(id === "s-idle" || id === "s-done" || id === "s-ready" || id === "s-unpaired");
  $("settings-done-btn").hidden = id !== "s-settings";
  $("account").hidden = id === "s-settings";
}

// "tomorrow, 15:12"
function fmtUntil(unix) {
  const d = new Date(unix * 1000);
  const time = d.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
  const days = Math.round((new Date(d).setHours(0, 0, 0, 0) - new Date().setHours(0, 0, 0, 0)) / 86400000);
  return `${days <= 0 ? "today" : days === 1 ? "tomorrow" : d.toLocaleDateString()}, ${time}`;
}

function fmtMinutes(ms) {
  const m = Math.max(1, Math.ceil(ms / 60000));
  return `${m} ${m === 1 ? "minute" : "minutes"}`;
}

function fmtClock(ms) {
  const s = Math.floor(ms / 1000);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = String(s % 60).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${sec}` : `${String(m).padStart(2, "0")}:${sec}`;
}

function fmtSize(bytes) {
  if (bytes >= 1e6) return `${(bytes / 1e6).toFixed(1)} MB`;
  return `${Math.max(1, Math.round(bytes / 1e3))} KB`;
}

function fmtDate(iso) {
  const d = new Date(iso);
  if (isNaN(d)) return "";
  return d.toLocaleString(undefined, { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" });
}

function errText(e) {
  return typeof e === "string" ? e : (e && e.message) || "Something went wrong.";
}

let toastTimer = null;
function toast(text) {
  const t = $("toast");
  t.textContent = text;
  t.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.hidden = true), 6000);
}

// A confirmation dialog. Cancel has the focus, so Enter never confirms by accident.
function confirmDialog({ title, text, note, ok = "OK", cancel = "Cancel" }) {
  return new Promise((resolve) => {
    $("dialog-title").textContent = title;
    $("dialog-text").textContent = text || "";
    $("dialog-note").textContent = note || "";
    $("dialog-note").hidden = !note;
    $("dialog-ok").textContent = ok;
    $("dialog-cancel").textContent = cancel;
    $("dialog").hidden = false;
    const done = (v) => {
      $("dialog").hidden = true;
      $("dialog-ok").onclick = $("dialog-cancel").onclick = null;
      document.removeEventListener("keydown", onKey);
      resolve(v);
    };
    const onKey = (e) => {
      if (e.key === "Escape") done(false);
    };
    document.addEventListener("keydown", onKey);
    $("dialog-ok").onclick = () => done(true);
    $("dialog-cancel").onclick = () => done(false);
    $("dialog-cancel").focus();
  });
}

// ---- state ---------------------------------------------------------------------

async function refresh() {
  try {
    S = await invoke("get_state");
  } catch (e) {
    console.error(e);
    return;
  }
  render();
}

let refreshQueued = false;
function refreshSoon() {
  if (refreshQueued) return;
  refreshQueued = true;
  setTimeout(() => {
    refreshQueued = false;
    refresh();
  }, 150);
}

function render() {
  if (!S) return;
  $("version").textContent = `Version ${S.version}`;
  $("account").textContent = S.paired ? S.email || S.label || "" : "";
  $("update-banner").hidden = !S.update_ready || !!S.recording;
  $("update-text").textContent = S.update_ready ? `Notizli ${S.update_ready} is ready.` : "";
  renderUnsent();

  if (S.recording) {
    mode = mode === "starting" ? null : mode;
    renderRecording();
    return show("s-recording");
  }
  if (mode === "starting") return show("s-starting");
  if (mode === "settings") {
    renderSettings();
    return show("s-settings");
  }
  if (mode && mode.uploading) return renderUploading();
  if (mode && mode.again) {
    const k = S.kept.find((x) => x.id === mode.again);
    mode = k ? { done: { id: k.id, meeting_id: k.meeting_id, title: k.title, earlier: true } } : null;
  }
  if (mode && mode.ready) {
    if (S.held.some((h) => h.id === mode.ready)) return renderReady(mode.ready);
    mode = null; // sent or deleted meanwhile
  }
  if (mode && mode.done) return renderDone(mode.done);
  if (mode && mode.error) return renderError(mode.error);

  if (!S.paired && mode !== "recordUnpaired") {
    $("token-msg").hidden = true;
    return show("s-unpaired");
  }
  renderIdle();
  show("s-idle");
}

function renderUnsent() {
  // The one on the "sending" screen is shown there.
  const list = (S.unsent || []).filter((r) => !(mode && mode.uploading === r.id));
  for (const box of document.querySelectorAll("[data-unsent]")) {
    box.hidden = list.length === 0;
    box.replaceChildren();
    if (!list.length) continue;
    const head = document.createElement("div");
    head.className = "unsent-head";
    const text = document.createElement("span");
    // Those over a limit aren't tried again; they only stay here.
    const waiting = list.filter((r) => r.status === "ready").length;
    const n = waiting || list.length;
    text.textContent = `${n} ${n === 1 ? "recording" : "recordings"} ${waiting ? (n === 1 ? "is waiting" : "are waiting") : "not sent"}`;
    const actions = document.createElement("span");
    actions.className = "unsent-actions";
    if (S.paired && waiting) actions.append(linkButton("Try now", () => invoke("upload_now", { id: null }).then(() => toast("Trying now…"))));
    actions.append(linkButton("Show files", () => invoke("show_in_folder", { id: null }).catch((e) => toast(errText(e)))));
    head.append(text, actions);
    const ul = document.createElement("ul");
    for (const r of list) {
      const li = document.createElement("li");
      const t = document.createElement("div");
      t.className = "item-title";
      t.textContent = r.title;
      const meta = document.createElement("div");
      meta.className = "item-meta";
      const bits = [fmtDate(r.started_at), fmtClock(r.duration_ms), fmtSize(r.size)];
      if (r.recovered) bits.push("recovered after the app stopped");
      if (S.upload && S.upload.id === r.id && S.upload.total) bits.push(`uploading ${Math.round((100 * S.upload.sent) / S.upload.total)}%`);
      const w = S.local && S.local.working;
      if (w && w[0] === r.id) bits.push(`transcribing on this computer ${Math.round(100 * w[1])}%`);
      else if (r.again) bits.push("to be transcribed again");
      else if (r.on_device) bits.push("transcribed on this computer");
      meta.textContent = bits.filter(Boolean).join(" · ");
      li.append(t, meta);
      if (r.status === "too_large") {
        const e = document.createElement("div");
        e.className = "item-error";
        e.textContent = tooBigText(r);
        li.append(e);
      } else if (r.last_error) {
        const e = document.createElement("div");
        e.className = "item-error";
        e.textContent = r.last_error;
        li.append(e);
      }
      const act = document.createElement("div");
      act.className = "item-actions";
      if (S.paired && r.status === "ready") act.append(linkButton("Try now", () => invoke("upload_now", { id: r.id }).then(() => toast("Trying now…"))));
      if (S.paired && r.can_go_on_device) act.append(linkButton("Transcribe on this computer", () => useThisComputer(r.id)));
      act.append(linkButton("Save a copy…", () => saveCopy(r.id)));
      if (r.again) act.append(linkButton("Keep the old text", () => cancelAgain(r.id)));
      else act.append(
        linkButton("Delete", async () => {
          const ok = await confirmDialog({
            title: "Delete this recording?",
            text: `"${r.title}" will be deleted from this computer. It hasn't been uploaded, so it will be gone for good.`,
            ok: "Delete",
          });
          if (ok) invoke("discard_unsent", { id: r.id }).then(refresh).catch((e) => toast(errText(e)));
        }),
      );
      li.append(act);
      ul.append(li);
    }
    box.append(head, ul);
  }
}

// Why a recording stays here and isn't tried again.
function tooBigText(r) {
  if (r.can_go_on_device) return "Too large for the cloud (200 MB at most). It can be transcribed on this computer instead.";
  return "Too long for one meeting (12 hours at most). It stays on this computer until you delete it.";
}

function useThisComputer(id) {
  return invoke("use_this_computer", { id })
    .then(() => {
      if (mode && mode.error) mode = null;
      const more = S.local && !S.local.models_ready ? " The speech models are downloaded first." : "";
      toast(`Transcribing on this computer.${more}`);
      return refresh();
    })
    .catch((e) => toast(errText(e)));
}

function linkButton(label, onClick) {
  const b = document.createElement("button");
  b.className = "link";
  b.textContent = label;
  b.onclick = onClick;
  return b;
}

function renderIdle() {
  $("unpaired-banner").hidden = S.paired;
  $("platform-hint").hidden = S.os !== "macos" || S.paired;
  renderHeldBanner();
  renderTranscription();
  if (!micsLoaded) loadMics();
  $("mic-line").textContent = micName || "default";
  const cal = S.calendar;
  const nowId = cal && cal.now ? cal.now.id : null;
  if (nowId !== shownMeetingId) {
    // A different meeting is on: offer it ticked again.
    shownMeetingId = nowId;
    renaming = false;
    $("meeting-tick").checked = true;
    if (nowId) kindPicked = false;
  }
  renderKind();
  $("meeting-choice").hidden = !nowId;
  $("meeting-line").textContent = nowId ? cal.now.line : "";
  renderTitleField();
  $("next-meeting").hidden = !(cal && cal.next);
  $("next-meeting").textContent = cal && cal.next ? `Next meeting: ${cal.next}` : "";
  $("connect-calendar").hidden = !(cal && cal.connect);
  renderRecent();
}

function renderKind() {
  if (!kindPicked) inPerson = !!S.suggest_in_person;
  for (const b of document.querySelectorAll("[data-kind]")) b.setAttribute("aria-pressed", String((b.dataset.kind === "room") === inPerson));
  $("kind-text").textContent = inPerson
    ? "Microphone only. Put the computer where it hears everyone."
    : "Records your microphone and the sound of the call.";
  $("platform-hint").textContent = inPerson
    ? "The first time you record, macOS asks to allow the Microphone."
    : "The first time you record, macOS asks to allow the Microphone and System Audio Recording. Both are needed to record the two sides.";
}

// With a calendar meeting ticked, its name is used unless "Rename" was pressed.
function renderTitleField() {
  const named = !!shownMeetingId && $("meeting-tick").checked;
  $("title-field").hidden = named && !renaming;
  $("rename-btn").hidden = !named || renaming;
}

// Sent recordings whose sound is still here.
function renderRecent() {
  const list = S.kept || [];
  $("recent").hidden = list.length === 0;
  $("recent-list").replaceChildren(
    ...list.slice(0, 5).map((r) => {
      const li = document.createElement("li");
      const text = document.createElement("span");
      const t = document.createElement("strong");
      t.textContent = r.title;
      const sub = document.createElement("small");
      sub.textContent = r.last_error
        ? `Transcribing again didn't work: ${r.last_error}`
        : `${fmtDate(r.started_at)}. Sound kept until ${fmtUntil(r.kept_until)}`;
      text.append(t, sub);
      li.append(
        text,
        linkButton("Transcribe again", () => {
          mode = { done: { id: r.id, meeting_id: r.meeting_id, title: r.title, earlier: true } };
          render();
        }),
      );
      return li;
    }),
  );
}

function modelsText(L) {
  if (L.downloading) return `Downloading the speech models: ${fmtSize(L.dl_done)} of ${fmtSize(L.dl_total)}. You can already record.`;
  if (L.dl_error) return L.dl_error;
  if (!L.models_ready) return `The speech models (${fmtSize(L.models_missing)}) download once. Then everything runs on this computer.`;
  return "";
}

function renderTranscription() {
  const swiss = S.language === "swiss-german";
  const device = S.transcribe_on === "device";
  for (const b of document.querySelectorAll("[data-lang]")) b.setAttribute("aria-pressed", String((b.dataset.lang === "swiss-german") === swiss));
  for (const b of document.querySelectorAll("[data-place]")) {
    const cloud = b.dataset.place === "cloud";
    b.setAttribute("aria-pressed", String(cloud !== device));
    b.disabled = cloud && swiss;
  }
  $("place-tip").hidden = !swiss;
  $("device-text").textContent = S.ask_before_sending ? "The sound stays here. Nothing is sent until you say so." : "The sound stays here. Only the text is sent.";
  $("cloud-price").textContent = swiss ? "" : "Uses your hours";
  $("cloud-text").textContent = swiss ? "Swiss German is transcribed on this computer only." : "The sound is uploaded, and deleted there within 24 hours.";
  const L = S.local || {};
  const text = device ? modelsText(L) : "";
  $("models-line").hidden = !text;
  $("models-text").textContent = text;
  $("models-btn").hidden = L.downloading || L.models_ready;
  $("models-btn").textContent = L.dl_error ? "Try again" : "Download now";
  $("models-track").hidden = !L.downloading;
  $("models-fill").style.width = L.dl_total ? `${Math.min(100, (100 * L.dl_done) / L.dl_total)}%` : "0%";
}

function setTranscription(on, language) {
  invoke("set_transcription", { on, language })
    .then(refresh)
    .catch((e) => toast(errText(e)));
}

function renderSettings() {
  $("ask-on-calls").checked = S.ask_on_calls;
  $("echo-cancellation").checked = S.echo_cancellation;
  $("open-at-login").checked = S.open_at_login;
  $("keep-sound").value = String(S.keep_sound_hours);
  $("when-ready").value = S.ask_before_sending ? "ask" : "send";
  renderSaved();
  $("set-models").textContent = modelsText(S.local || {}) || `Ready for ${S.language === "swiss-german" ? "Swiss German" : "any language"}`;
  $("set-account").hidden = !S.paired;
  $("set-email").textContent = S.email || S.label || "Paired";
  if (!micsLoaded) loadMics();
}

async function loadMics() {
  micsLoaded = true;
  const sel = $("device");
  try {
    const mics = await invoke("list_mics");
    const current = S && S.mic_device ? S.mic_device : "";
    sel.replaceChildren();
    const def = document.createElement("option");
    def.value = "";
    const defMic = mics.find((m) => m.is_default);
    def.textContent = defMic ? `Default microphone (${defMic.name})` : "Default microphone";
    sel.append(def);
    for (const m of mics) {
      const o = document.createElement("option");
      o.value = m.id;
      o.textContent = m.name;
      sel.append(o);
    }
    sel.value = mics.some((m) => m.id === current) ? current : "";
    const used = mics.find((m) => m.id === sel.value) || defMic;
    micName = used ? used.name : "";
    $("mic-line").textContent = micName || "default";
  } catch (e) {
    console.warn("microphones", e);
  }
}

function renderRecording() {
  const r = S.recording;
  // A new one, also when started from the box or the menu bar.
  if (draft.id !== r.id) {
    resetLiveText();
    draft.id = r.id;
  }
  timerBase = { ms: r.elapsed_ms, at: performance.now() };
  const both = r.layout === "mic_remote";
  $("rec-title").textContent = r.title;
  $("rec-label").textContent = both ? "Recording both sides" : r.in_person ? "Recording in person" : "Recording, microphone only";
  $("meters").classList.toggle("room", r.in_person);
  $("other-meter").hidden = r.in_person;
  $("mic-label").textContent = r.in_person ? "Room" : "You";
  $("mic-name").textContent = r.labels.microphone || "";
  $("other-name").textContent = both ? r.labels.hearing || "" : "Not recorded";
  $("silent-warning").hidden = !r.labels.warning;
  $("call-warning").hidden = !r.labels.call_app;
  $("call-warning").textContent = `${r.labels.call_app} is using the microphone. If you're in a call, the other side isn't recorded. Finish, then start again with "Online call".`;
  $("rec-meeting").hidden = !r.meeting && !r.not_linked;
  $("rec-meeting-text").textContent = r.meeting ? `For: ${r.meeting}.` : "Not linked to a calendar meeting.";
  $("not-meeting-btn").hidden = !r.meeting;
  // "On this computer": transcribed during the meeting.
  const L = S.local || {};
  const live = L.live && L.live.id === r.id ? L.live : null;
  $("rec-live").hidden = !live;
  $("rec-later").hidden = !!live;
  if (!live) {
    $("rec-later").textContent =
      S.transcribe_on === "device"
        ? "The text is made on this computer after you finish."
        : "The text is made in the cloud after you finish.";
    return;
  }
  const behind = Math.round(live.behind_s / 60);
  $("rec-live-note").textContent =
    behind >= 2 ? `Draft, ${behind} minutes behind. Improved when finished` : "Draft, improved when finished";
  fetchLiveText();
}

// The transcript so far. Stays at the end unless the user scrolled up.
async function fetchLiveText() {
  let t;
  try {
    t = await invoke("live_text", { version: liveVersion });
  } catch {
    return;
  }
  if (t) {
    liveVersion = t.version;
    draft.lines = t.lines;
    if (S.recording) renderLiveText(t.lines);
    else if (mode && mode.uploading) renderDraft(mode.uploading);
  }
}

const SIDES = { you: "You", call: "Other side" };

function renderLiveText(lines) {
  const text =
    S && S.language === "swiss-german"
      ? "The text appears here about a minute after it is said."
      : "The text appears here a few seconds after it is said.";
  fillText($("rec-live-text"), lines.map((l) => ({ ...l, who: SIDES[l.side] || "" })), text);
}

// Lines {who, start, text} as paragraphs.
function paragraphs(lines) {
  const paras = [];
  for (const l of lines) {
    const last = paras[paras.length - 1];
    if (last && last.who === l.who && l.start - last.start < 60) last.text += ` ${l.text}`;
    else paras.push({ ...l });
  }
  return paras;
}

function fillText(box, lines, emptyText) {
  const atEnd = box.scrollHeight - box.scrollTop - box.clientHeight < 40;
  // Sentences of the same side in a row make one paragraph, up to a minute.
  const paras = paragraphs(lines);
  if (!paras.length) {
    const p = document.createElement("p");
    p.className = "muted";
    p.textContent = emptyText;
    box.replaceChildren(p);
    return;
  }
  box.replaceChildren(
    ...paras.map((p) => {
      const div = document.createElement("div");
      div.className = "line";
      const who = document.createElement("p");
      who.className = "who";
      if (p.who) {
        const b = document.createElement("b");
        b.className = p.who === SIDES.you ? "you" : "";
        b.textContent = p.who;
        who.append(b);
      }
      who.append(fmtClock(p.start * 1000));
      const text = document.createElement("p");
      text.textContent = p.text;
      div.append(who, text);
      return div;
    }),
  );
  if (atEnd) box.scrollTop = box.scrollHeight;
}

// The draft stays on the screen while the final text is made.
function renderDraft(id) {
  const on = draft.id === id && draft.lines.length > 0;
  $("upload-live").hidden = !on;
  if (on) fillText($("upload-live").querySelector(".transcript-text"), draft.lines.map((l) => ({ ...l, who: SIDES[l.side] || "" })), "");
}

// The finished text in `card`; then(lines) once it is known (null: no text here).
async function showFinal(card, id, then) {
  if (!finalText || finalText.id !== id) {
    let lines = null;
    try {
      lines = await invoke("transcript_text", { id });
    } catch (e) {
      console.warn("transcript", e);
    }
    const now = mode && (mode.ready || (mode.done && mode.done.id));
    if (now !== id) return; // another screen meanwhile
    finalText = { id, lines: lines && lines.length ? lines : null };
    card.dataset.shown = "";
    for (const b of document.querySelectorAll("[data-copy]")) copyLabel(b, false);
  }
  card.hidden = !finalText.lines;
  // Filled once: a refresh must not move the text or drop what is selected.
  if (finalText.lines && card.dataset.shown !== id) {
    card.dataset.shown = id;
    const box = card.querySelector(".transcript-text");
    fillText(box, finalText.lines, "");
    box.scrollTop = 0;
  }
  then(finalText.lines);
}

function closeFinal() {
  finalText = null;
  for (const c of [$("ready-card"), $("done-card")]) {
    c.hidden = true;
    c.dataset.shown = "";
    c.querySelector(".transcript-text").replaceChildren();
  }
  invoke("close_text").catch(() => {});
}

function copyLabel(b, copied) {
  b.textContent = copied ? "✓ Copied" : "Copy text";
  b.classList.toggle("copied", copied);
}

async function copyFinal(button) {
  if (!finalText || !finalText.lines) return;
  const text = paragraphs(finalText.lines)
    .map((p) => `${p.who ? `${p.who} ` : ""}${fmtClock(p.start * 1000)}\n${p.text}`)
    .join("\n\n");
  try {
    await invoke("copy_transcript", { id: finalText.id, text });
    copyLabel(button, true);
  } catch (e) {
    toast(errText(e));
  }
}

// "Ask me first": the text waits for a click.
function renderReady(id) {
  const h = S.held.find((x) => x.id === id);
  $("ready-title").textContent = h.silent ? "No speech was recognised" : "Your transcript is ready";
  $("ready-text").textContent = `${h.title}. ${fmtMinutes(h.duration_ms)}. ${h.silent ? "There is nothing to send." : "Only on this computer."}`;
  showCheck($("ready-check"), id);
  if (!h.silent && lastCheck && lastCheck.ok) $("ready-check").hidden = true;
  $("ready-actions").hidden = $("ready-tick").hidden = h.silent;
  $("send-info").hidden = h.silent || infoClosed === id || localStorage.getItem("hide-send-info") === "1";
  $("ready-note").textContent = h.silent
    ? "The recording is in Settings, Saved transcripts"
    : h.copied
      ? "When you close this, it stays in Settings, Saved transcripts"
      : "Not sent? It stays in Settings, Saved transcripts";
  if (h.silent) $("ready-card").hidden = true;
  else showFinal($("ready-card"), id, () => {});
  show("s-ready");
}

async function sendHeld(id) {
  try {
    await invoke("send_transcript", { id });
  } catch (e) {
    return toast(errText(e));
  }
  onDevice.add(id);
  if (mode && mode.ready === id) mode = { uploading: id };
  else toast("Sending the text…");
  await refresh();
  settleUpload();
}

// On the start screen: texts nobody sent or copied yet.
function renderHeldBanner() {
  const list = S.held.filter((h) => !h.copied && !h.silent);
  $("held-banner").hidden = !list.length;
  if (!list.length) return;
  $("held-text").textContent = list.length === 1 ? `1 transcript not sent: ${list[0].title}` : `${list.length} transcripts not sent`;
  $("held-btn").onclick = () => {
    if (list.length === 1) mode = { ready: list[0].id };
    else {
      before = null;
      mode = "settings";
    }
    render();
  };
}

function renderSaved() {
  $("saved").hidden = !S.held.length;
  $("saved-list").replaceChildren(
    ...S.held.map((h) => {
      const li = document.createElement("li");
      const text = document.createElement("span");
      const t = document.createElement("strong");
      t.textContent = h.title;
      const sub = document.createElement("small");
      sub.textContent = `${fmtDate(h.started_at)}. ${fmtMinutes(h.duration_ms)}. ${h.silent ? "No speech" : h.copied ? "Copied" : "Not sent"}`;
      text.append(t, sub);
      const links = document.createElement("span");
      links.className = "links";
      if (!h.silent) {
        links.append(
          linkButton("Open", () => {
            mode = { ready: h.id };
            render();
          }),
          linkButton("Send", () => sendHeld(h.id)),
        );
      }
      links.append(linkButton("Delete", () => deleteHeld(h)));
      li.append(text, links);
      return li;
    }),
  );
}

async function deleteHeld(h) {
  const ok = await confirmDialog({
    title: h.silent ? "Delete this recording?" : "Delete this transcript?",
    text: `"${h.title}" will be deleted from this computer. It isn't on Notizli, so it will be gone for good.`,
    ok: "Delete",
  });
  if (ok) invoke("discard_unsent", { id: h.id }).then(refresh).catch((e) => toast(errText(e)));
}

function showCheck(el, id) {
  const c = lastCheck && lastCheck.id === id ? lastCheck : null;
  el.hidden = !c;
  if (!c) return;
  el.textContent = c.ok ? `Check: ${c.text}` : c.text;
  el.className = c.ok ? "check" : "check bad";
}

function renderUploading() {
  const id = mode.uploading;
  showCheck($("upload-check"), id);
  const u = S.upload && S.upload.id === id ? S.upload : null;
  const entry = S.unsent.find((x) => x.id === id) || {};
  const title = entry.title || "";
  $("upload-title").textContent = title;
  const L = S.local || {};
  if (entry.on_device) onDevice.add(id);
  else if (entry.id) onDevice.delete(id);
  $("upload-again").hidden = !entry.again || !!u;
  $("again-cancel-btn").onclick = () => cancelAgain(id);
  renderDraft(id);
  const stays = S.ask_before_sending && !entry.again;
  if (entry.on_device && !u) {
    if (L.working && L.working[0] === id) {
      const pct = Math.min(100, Math.round(100 * L.working[1]));
      $("upload-label").textContent = L.working_live ? `Finishing the transcript ${pct}%` : `Transcribing on this computer ${pct}%`;
      $("upload-fill").style.width = `${pct}%`;
      $("upload-detail").textContent = stays ? "The sound and the text stay on this computer." : "The sound stays on this computer. Only the text is sent to Notizli.";
    } else if (L.downloading) {
      const pct = L.dl_total ? Math.min(100, Math.round((100 * L.dl_done) / L.dl_total)) : 0;
      $("upload-label").textContent = `Downloading the speech models ${pct}%`;
      $("upload-fill").style.width = `${pct}%`;
      $("upload-detail").textContent = `${fmtSize(L.dl_done)} of ${fmtSize(L.dl_total)}, once. The recording is safe on this computer.`;
    } else {
      $("upload-label").textContent = "Getting ready to transcribe…";
      $("upload-fill").style.width = "0%";
      $("upload-detail").textContent = "The recording is safe on this computer.";
    }
    return show("s-uploading");
  }
  if (entry.on_device) {
    $("upload-label").textContent = "Sending the text…";
    $("upload-fill").style.width = "100%";
    $("upload-detail").textContent = "The sound stays on this computer.";
  } else if (u && u.total) {
    const pct = Math.min(100, Math.round((100 * u.sent) / u.total));
    $("upload-label").textContent = `Uploading ${pct}%`;
    $("upload-fill").style.width = `${pct}%`;
    $("upload-detail").textContent = `${fmtSize(u.sent)} of ${fmtSize(u.total)}. The recording is safe on this computer.`;
  } else {
    $("upload-label").textContent = "Uploading…";
    $("upload-fill").style.width = "0%";
  }
  show("s-uploading");
}

function renderDone(v) {
  showCheck($("done-check"), v.id);
  const kept = (S.kept || []).find((k) => k.id === v.id);
  const local = kept ? kept.method !== "cloud" : onDevice.has(v.id);
  $("done-title").textContent = v.meeting_id ? `${v.title || "Your meeting"} is in Notizli` : "Saved on this computer";
  $("done-text").textContent = v.meeting_id
    ? `${kept ? `${fmtMinutes(kept.duration_ms)}. ` : ""}${local ? "The minutes and tasks follow in a minute or two." : "The text, minutes and tasks follow in a few minutes."}`
    : "Pair this computer with your Notizli account and it is sent right away.";
  // Opened from "Recent recordings": its minutes are long done.
  if (v.earlier && kept) $("done-text").textContent = `${fmtMinutes(kept.duration_ms)}, ${fmtDate(kept.started_at)}`;
  $("open-meeting-btn").hidden = !v.meeting_id;
  $("done-pair-btn").hidden = !!v.meeting_id || S.paired;
  $("open-meeting-btn").onclick = () => invoke("open_meeting", { meetingId: v.meeting_id }).catch((e) => toast(errText(e)));
  $("done-copy-btn").hidden = $("done-close-btn").hidden = true;
  $("record-another-btn").hidden = false;
  if (v.earlier || !v.meeting_id) $("done-card").hidden = true;
  else {
    // The finished text, until this screen is closed.
    const buttons = (lines) => {
      $("done-copy-btn").hidden = $("done-close-btn").hidden = !lines;
      $("record-another-btn").hidden = !!lines;
    };
    if (finalText && finalText.id === v.id) buttons(finalText.lines);
    showFinal($("done-card"), v.id, buttons);
  }
  // The other ways to transcribe it open on a click; at once from "Recent recordings".
  const open = v.earlier || v.again || !!(kept && kept.last_error);
  $("again-open-btn").hidden = open;
  $("again-choice").hidden = !open;
  $("again-open-btn").onclick = () => {
    v.again = true;
    renderDone(v);
    $("again").scrollIntoView({ block: "nearest" });
  };
  renderAgain(kept);
  show("s-done");
}

// "Text not good enough?": while the sound is still on this computer.
function renderAgain(kept) {
  $("again").hidden = $("kept-foot").hidden = !kept;
  if (!kept) return;
  const min = Math.max(1, Math.ceil(kept.duration_ms / 60000));
  const about = {
    any: "Free. For meetings that switch languages.",
    "swiss-german": "Free. Best for meetings mostly in Swiss German.",
    cloud: kept.cloud
      ? `Uploads the sound and uses ${min} min of your hours.`
      : kept.too_large
        ? "Not possible: the recording is over 200 MB."
        : "No longer possible: the sound is deleted soon.",
  };
  // The choice stays while the screen refreshes; a new recording (or a new
  // way it was transcribed) starts with another way than the one used.
  const key = `${kept.id} ${kept.method}`;
  for (const o of document.querySelectorAll("[data-method]")) {
    const m = o.dataset.method;
    const input = o.querySelector("input");
    const used = m === kept.method;
    input.disabled = used || (m === "cloud" && !kept.cloud);
    o.classList.toggle("off", input.disabled);
    o.querySelector("small").textContent = used ? "Used this time" : about[m];
    if (againFor !== key) input.checked = m === (kept.method === "any" ? "swiss-german" : "any");
  }
  againFor = key;
  $("again-error").hidden = !kept.last_error;
  $("again-error").textContent = kept.last_error ? `That didn't work: ${kept.last_error} The text on Notizli is unchanged.` : "";
  $("kept-text").textContent = `The sound stays on this computer until ${fmtUntil(kept.kept_until)}`;
  $("again-btn").onclick = () => startAgain(kept);
  $("delete-sound-btn").onclick = async () => {
    const ok = await confirmDialog({
      title: "Delete the sound now?",
      text: "The meeting stays on Notizli. You can't transcribe it again after this.",
      ok: "Delete",
    });
    if (ok) invoke("delete_sound", { id: kept.id }).then(refresh).catch((e) => toast(errText(e)));
  };
}

async function startAgain(kept) {
  const pick = document.querySelector('input[name="again"]:checked');
  if (!pick || pick.disabled) return toast("Choose another way first.");
  const btn = $("again-btn");
  btn.disabled = true;
  btn.textContent = "Checking…";
  try {
    await invoke("transcribe_again", { id: kept.id, method: pick.value });
    closeFinal();
    mode = { uploading: kept.id };
    await refresh();
    settleUpload();
  } catch (e) {
    $("again-error").textContent = errText(e);
    $("again-error").hidden = false;
  } finally {
    btn.disabled = false;
    btn.textContent = "Transcribe again";
  }
}

// Stop transcribing again: the meeting keeps the text it has.
async function cancelAgain(id) {
  try {
    await invoke("discard_unsent", { id });
  } catch (e) {
    return toast(errText(e));
  }
  if (mode && mode.uploading === id) mode = null;
  refresh();
}

function renderError(v) {
  $("error-title").textContent = v.title || "That didn't work";
  $("error-msg").textContent = v.message || "";
  $("error-note").textContent = v.note || "";
  $("error-note").hidden = !v.note;
  $("error-retry-btn").hidden = !v.retryId;
  $("error-here-btn").hidden = !v.hereId;
  $("error-here-btn").onclick = () => useThisComputer(v.hereId);
  $("error-pair-btn").hidden = !v.pair;
  $("error-save-btn").hidden = !v.saveId;
  $("error-retry-btn").onclick = () => {
    mode = { uploading: v.retryId };
    invoke("upload_now", { id: v.retryId });
    render();
  };
  $("error-save-btn").onclick = () => saveCopy(v.saveId);
  show("s-error");
}

async function saveCopy(id) {
  try {
    const path = await invoke("save_copy", { id });
    if (path) toast(`Saved a copy: ${path}`);
  } catch (e) {
    toast(errText(e));
  }
}

// ---- meters and timer ------------------------------------------------------------

function level(peak) {
  if (!peak || peak <= 0) return 0;
  const db = 20 * Math.log10(peak);
  return Math.max(0, Math.min(100, ((db + 60) / 60) * 100));
}

setInterval(() => {
  if (S && S.recording) $("timer").textContent = fmtClock(timerBase.ms + (performance.now() - timerBase.at));
}, 250);

// How far the transcription during the meeting is.
setInterval(() => {
  if (S && S.recording && S.local && S.local.live) refresh();
}, 15000);
setInterval(() => {
  if (!S || document.hidden) return;
  const finishing = mode && mode.uploading && mode.uploading === draft.id && S.local && S.local.working_live;
  if (finishing || (S.recording && S.local && S.local.live)) fetchLiveText();
}, 1500);

// ---- pairing -------------------------------------------------------------------

async function askPair(req) {
  if (!req) return;
  const switching = req.current_email && req.current_email !== req.email;
  const ok = await confirmDialog({
    title: switching ? "Switch account?" : "Pair this recorder?",
    text: switching
      ? `This recorder is currently paired with ${req.current_email}. Switch to ${req.email}?`
      : `Pair this recorder with ${req.email}?`,
    note: "Only continue if this is your Notizli account: its recordings will go there.",
    ok: switching ? "Switch" : "Pair",
  });
  if (!ok) {
    await invoke("cancel_pair");
    return refresh();
  }
  try {
    const email = await invoke("confirm_pair");
    toast(`Paired with ${email}.`);
    mode = null;
  } catch (e) {
    toast(errText(e));
  }
  refresh();
}

async function submitToken() {
  const text = $("token-input").value;
  const msg = $("token-msg");
  msg.hidden = true;
  if (!text.trim()) return;
  $("submit-token-btn").disabled = true;
  try {
    const req = await invoke("submit_pair_text", { text });
    $("token-input").value = "";
    await askPair(req);
  } catch (e) {
    msg.textContent = errText(e);
    msg.hidden = false;
  } finally {
    $("submit-token-btn").disabled = false;
  }
}

// ---- recording -----------------------------------------------------------------

async function startRecording() {
  mode = "starting";
  resetLiveText();
  $("starting-text").textContent =
    S.os === "macos"
      ? inPerson
        ? "Opening the microphone. If macOS asks, click Allow."
        : "Opening the microphone and the Mac's sound. If macOS asks, click Allow for the Microphone and System Audio Recording."
      : inPerson
        ? "Opening the microphone…"
        : "Opening the microphone and the speaker your call plays on…";
  render();
  try {
    // The meeting the tick-box offered: ticked → that one, unticked → none;
    // no offer → the app asks notizli.ch once the recording runs.
    const calendar = shownMeetingId ? ($("meeting-tick").checked ? shownMeetingId : "none") : null;
    await invoke("start_recording", {
      title: ($("title-field").hidden ? "" : $("meeting-name").value) || null,
      calendar,
      // A suggestion is checked again by the app: a call may have started since.
      inPerson: inPerson && !kindPicked ? null : inPerson,
    });
    mode = null;
    kindPicked = false;
    $("rec-status").textContent = "Saved on this computer as you go";
  } catch (e) {
    mode = {
      error: {
        title: "Recording didn't start",
        message: errText(e),
        note:
          S.os === "macos"
            ? "Check System Settings → Privacy & Security → Microphone (and System Audio Recording) for Notizli."
            : "Check Windows Settings → Privacy & security → Microphone, including \"Let desktop apps access your microphone\".",
      },
    };
  }
  refresh();
}

function resetLiveText() {
  draft = { id: null, lines: [] };
  liveVersion = 0;
  renderLiveText([]);
}

async function finishRecording() {
  $("stop-btn").disabled = true;
  mode = { uploading: S.recording.id };
  $("upload-label").textContent = "Saving…";
  $("upload-title").textContent = S.recording.title;
  $("upload-fill").style.width = "0%";
  show("s-uploading");
  try {
    applyFinish(await invoke("finish_recording"));
  } catch (e) {
    // Finished at the same moment from the countdown or the menu: the "finished" event shows it.
    if (errText(e) === "Not recording.") return;
    mode = { error: { title: "The recording could not be finished", message: errText(e) } };
  } finally {
    $("stop-btn").disabled = false;
  }
  await refresh();
  settleUpload();
}

// The recording was finished (here, by the countdown or from the menu).
function applyFinish(r) {
  $("meeting-name").value = "";
  renaming = false;
  finalText = null;
  lastCheck = { id: r.id, ok: r.heard_ok, text: r.verdict };
  if (r.saved_elsewhere) {
    mode = {
      error: {
        title: "Saved outside Notizli's folder",
        message: `The disk failed during the recording, so it was saved here instead: ${r.saved_elsewhere}`,
        note: "Upload it on notizli.ch, or keep the file.",
      },
    };
  } else if (!r.paired) {
    mode = { done: { id: r.id, meeting_id: null } };
  } else {
    mode = { uploading: r.id };
  }
}

// The upload may already have finished while the window was busy.
function settleUpload() {
  if (!mode || !mode.uploading || !S) return;
  const id = mode.uploading;
  if (S.last_done && S.last_done.id === id) {
    mode = { done: S.last_done };
    return render();
  }
  if (S.held.some((h) => h.id === id)) {
    mode = { ready: id };
    return render();
  }
  const entry = S.unsent.find((x) => x.id === id);
  const busy = S.upload && S.upload.id === id;
  if (entry && !busy && entry.last_error) {
    mode = { error: uploadErrorView(id, entry.status === "too_large" ? (entry.on_device ? "too_long" : "too_large") : "retry", entry.last_error) };
    render();
  }
}

function uploadErrorView(id, kind, message) {
  if (kind === "unauthorized") {
    return { title: "This recorder is no longer paired", message, note: "The recording is kept and uploads after you pair again.", pair: true, saveId: id };
  }
  if (kind === "too_large") {
    const entry = (S.unsent || []).find((r) => r.id === id);
    return { title: "The recording is too large for the cloud", message: entry ? tooBigText(entry) : message, hereId: entry && entry.can_go_on_device ? id : null, saveId: id };
  }
  if (kind === "too_long") {
    return { title: "The recording is too long", message, note: "It stays on this computer until you delete it.", saveId: id };
  }
  if (onDevice.has(id)) {
    return { title: "Not sent yet", message, note: "The recording is kept on this computer and is tried again automatically.", retryId: id, saveId: id };
  }
  return { title: "Not sent yet", message, note: "The recording is kept and will be sent again automatically.", retryId: id, saveId: id };
}

async function discardRecording() {
  const ok = await confirmDialog({
    title: "Discard this recording?",
    text: "It will be deleted and not uploaded.",
    ok: "Discard",
    cancel: "Keep recording",
  });
  if (!ok) return;
  try {
    await invoke("discard_recording");
  } catch (e) {
    toast(errText(e));
  }
  mode = null;
  refresh();
}

// ---- events from Rust -------------------------------------------------------------

listen("rec", ({ payload: e }) => {
  switch (e.type) {
    case "levels": {
      const m = level(e.mic_peak);
      $("mic-fill").style.width = `${m}%`;
      const o = e.other_peak == null ? 0 : level(e.other_peak);
      $("other-fill").style.width = `${o}%`;
      break;
    }
    case "hearing":
      $("other-name").textContent = e.label;
      break;
    case "microphone":
      $("mic-name").textContent = e.label;
      break;
    case "other_side_silent":
      $("silent-warning").hidden = !e.silent;
      break;
    case "notice":
      $("rec-status").textContent = e.text;
      toast(e.text);
      break;
    case "disk_error":
      $("rec-status").textContent = "Can't write to the disk: the recording continues in memory. Don't quit until it is saved.";
      $("rec-status").className = "warn-text";
      break;
  }
});

listen("upload", ({ payload: u }) => {
  if (S && (u.phase === "progress" || u.phase === "start")) {
    S.upload = { id: u.id, sent: u.sent || 0, total: u.total || 0 };
    if (mode && mode.uploading === u.id) renderUploading();
    return;
  }
  if (u.phase === "held") {
    if (mode && mode.uploading === u.id) return refresh().then(settleUpload);
    toast(`Transcript ready: ${u.title}`);
  } else if (u.phase === "done") {
    if (mode && mode.uploading === u.id) mode = { done: u };
    else toast(`In Notizli: ${u.title}`);
  } else if (u.phase === "failed") {
    const refused = u.again && u.kind !== "retry" && u.kind !== "unauthorized";
    // Transcribing again was refused: back to the meeting, with the reason.
    if (refused && mode && mode.uploading === u.id) mode = { again: u.id };
    // Whether it can be transcribed here instead is in the new state.
    else if (mode && mode.uploading === u.id && u.kind === "too_large") return refresh().then(settleUpload);
    else if (mode && mode.uploading === u.id) mode = { error: uploadErrorView(u.id, u.kind, u.error) };
    else if (u.kind === "unauthorized") toast("This recorder is no longer paired. Recordings are kept until you pair again.");
  }
  refreshSoon();
});

listen("finished", async ({ payload }) => {
  applyFinish(payload);
  await refresh();
  settleUpload();
});
listen("pair-request", ({ payload }) => askPair(payload));
listen("notice", ({ payload }) => toast(payload.text));
listen("state", () => refreshSoon());
listen("confirm-quit", async () => {
  const ok = await confirmDialog({
    title: "A recording is running",
    text: "Stop it, save it and quit? It uploads the next time Notizli starts.",
    ok: "Save and quit",
    cancel: "Keep recording",
  });
  if (ok) invoke("quit_app").catch((e) => toast(errText(e)));
});

// ---- buttons ---------------------------------------------------------------------

$("pair-btn").onclick = () => invoke("open_pair_page").catch((e) => toast(errText(e)));
$("banner-pair-btn").onclick = () => {
  mode = null;
  if (S) S.paired = false;
  show("s-unpaired");
};
$("done-pair-btn").onclick = $("error-pair-btn").onclick = () => {
  mode = null;
  show("s-unpaired");
};
$("submit-token-btn").onclick = submitToken;
$("token-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") submitToken();
});
$("record-unpaired-btn").onclick = () => {
  mode = "recordUnpaired";
  render();
};
$("record-btn").onclick = startRecording;
$("stop-btn").onclick = finishRecording;
$("discard-btn").onclick = discardRecording;
$("not-meeting-btn").onclick = () => invoke("not_this_meeting").catch((e) => toast(errText(e)));
$("record-another-btn").onclick = $("done-close-btn").onclick = $("ready-close-btn").onclick = () => {
  closeFinal();
  mode = null;
  refresh();
};
$("error-back-btn").onclick = () => {
  mode = null;
  refresh();
};
$("update-btn").onclick = () => invoke("install_update").catch((e) => toast(errText(e)));
$("diagnostics-btn").onclick = () => invoke("open_diagnostics").catch((e) => toast(errText(e)));
$("ask-on-calls").onchange = () => invoke("set_ask_on_calls", { on: $("ask-on-calls").checked }).catch((e) => toast(errText(e)));
for (const b of document.querySelectorAll("[data-lang]"))
  b.onclick = () => setTranscription(S.transcribe_on, b.dataset.lang);
for (const b of document.querySelectorAll("[data-kind]"))
  b.onclick = () => {
    inPerson = b.dataset.kind === "room";
    kindPicked = true;
    renderKind();
  };
for (const b of document.querySelectorAll("[data-place]"))
  b.onclick = () => setTranscription(b.dataset.place, S.language);
for (const b of document.querySelectorAll("[data-copy]")) b.onclick = () => copyFinal(b);
$("ready-send-btn").onclick = () => mode && mode.ready && sendHeld(mode.ready);
$("send-info-close").onclick = () => {
  infoClosed = mode && mode.ready;
  $("send-info").hidden = true;
};
$("send-info-never").onclick = () => {
  localStorage.setItem("hide-send-info", "1");
  $("send-info").hidden = true;
};
$("when-ready").onchange = () =>
  invoke("set_ask_before_sending", { on: $("when-ready").value === "ask" }).then(refresh).catch((e) => toast(errText(e)));
$("keep-sound").onchange = async () => {
  const hours = Number($("keep-sound").value);
  if (hours === 0 && (S.kept || []).length) {
    const ok = await confirmDialog({
      title: "Delete the sound right away?",
      text: "This also deletes the sound of your recent recordings from this computer. The meetings stay on Notizli.",
      ok: "Delete",
    });
    if (!ok) return renderSettings();
  }
  invoke("set_keep_sound", { hours }).then(refresh).catch((e) => toast(errText(e)));
};
$("settings-btn").onclick = $("mic-change-btn").onclick = () => {
  before = mode;
  mode = "settings";
  micsLoaded = false;
  render();
};
$("settings-done-btn").onclick = () => {
  mode = before;
  before = null;
  render();
};
$("switch-btn").onclick = () => invoke("open_pair_page").catch((e) => toast(errText(e)));
$("meeting-tick").onchange = renderTitleField;
$("rename-btn").onclick = () => {
  renaming = true;
  renderTitleField();
  $("meeting-name").focus();
};
$("upload-back-btn").onclick = () => {
  mode = null;
  refresh();
};
$("models-btn").onclick = () => invoke("download_models").then(refresh).catch((e) => toast(errText(e)));
$("echo-cancellation").onchange = () => invoke("set_echo_cancellation", { on: $("echo-cancellation").checked }).catch((e) => toast(errText(e)));
$("open-at-login").onchange = () =>
  invoke("set_open_at_login", { on: $("open-at-login").checked }).catch((e) => {
    toast(errText(e));
    refresh();
  });
$("device").onchange = () => invoke("set_mic", { device: $("device").value || null }).then(() => ((micsLoaded = false), refresh()));
$("unpair-btn").onclick = async () => {
  const ok = await confirmDialog({
    title: "Unpair this recorder?",
    text: `It will stop uploading to ${S.email || "your account"}. Recordings not yet uploaded stay on this computer.`,
    ok: "Unpair",
  });
  if (ok) invoke("unpair").then(() => ((mode = null), refresh())).catch((e) => toast(errText(e)));
};
$("connect-calendar-btn").onclick = () => invoke("open_calendar_settings").catch((e) => toast(errText(e)));
window.addEventListener("focus", () => {
  micsLoaded = false;
  refreshSoon();
  invoke("calendar_refresh").catch(() => {});
});

// Start: show state, and a pairing request that arrived before the window loaded.
refresh().then(() => {
  if (S && S.pair_request) askPair(S.pair_request);
  if (S && S.token_error) toast(`Couldn't read the saved pairing: ${S.token_error}`);
});
