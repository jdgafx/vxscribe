// Same UI runs in the desktop browser and inside the Android APK, whose WebView exposes the
// paired device token via the `VxAndroid` JS bridge. The desktop owner token arrives once in
// the URL fragment (from the tray / `vxscribe open`), is kept in this origin's storage, and is
// stripped from the address bar.
const android = window.VxAndroid;
const OWNER_KEY = "vx-owner-token";
const tokenStore = {
  get: () => { try { return localStorage.getItem(OWNER_KEY); } catch { return null; } },
  set: (v) => { try { localStorage.setItem(OWNER_KEY, v); } catch {} },
};
const hashParams = new URLSearchParams(location.hash.slice(1));
const fromHash = hashParams.get("token");
if (fromHash) {
  tokenStore.set(fromHash);
  hashParams.delete("token");
  const rest = hashParams.toString();
  history.replaceState(null, "", location.pathname + location.search + (rest ? `#${rest}` : ""));
}
const token = android?.token?.() || fromHash || tokenStore.get();
window.vxToken = token; // recorder.js streams live words with it
const $ = (id) => document.getElementById(id);

function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === "class") node.className = v;
    else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else if (v !== undefined && v !== null && v !== false) node.setAttribute(k, v === true ? "" : v);
  }
  node.append(...children.filter((c) => c !== null && c !== undefined));
  return node;
}
const onLoopback = /^(127\.|localhost$|\[::1\]$)/.test(location.hostname);

async function api(path, options = {}) {
  const headers = { ...(options.headers || {}) };
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetch(path, { ...options, headers });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw Object.assign(new Error(data.error || `HTTP ${res.status}`), { status: res.status });
  return data;
}
window.vxApi = api;

// Away from the desktop (a phone, or any browser on another computer): the library and the
// meetings last seen are kept on the device, so they can be read with the desktop unreachable.
const store = window.VxStore;
async function apiCached(path) {
  try {
    const data = await api(path);
    store?.cachePut(path, data).catch(() => {});
    return { data, offline: null };
  } catch (err) {
    const hit = err.status ? null : await store?.cacheGet(path).catch(() => null);
    if (!hit) throw err;
    return { data: hit.value, offline: hit.at };
  }
}
const offlineNote = (at) => `Offline: showing the copy saved on this device at ${new Date(at).toLocaleString([], { dateStyle: "medium", timeStyle: "short" })}.`;

function setRecording(active) {
  $("btn-record").disabled = active;
  $("btn-think").disabled = active;
  $("btn-stop").disabled = !active;
}

async function loadHealth() {
  const badge = $("status-badge");
  try {
    const data = await api("/api/health");
    badge.textContent = (data.stt_key_ready ?? data.deepgram_key_ready) ? "Ready" : "Set up a speech-to-text key";
    setRecording(data.recording_active);
    showDeskLight(data.recording_active ? data.active_session_id : null);
    if (data.caller === "device") {
      deviceMode();
      showDevice(data);
    }
  } catch (err) {
    if (android || !onLoopback) badge.textContent = token
      ? (err.status ? `Desktop refused · ${err.message}` : "Offline · recordings wait on this device")
      : "Not paired · scan the pairing QR from the desktop";
    else if (err.status === 401) badge.textContent = "Locked · open VXScribe from its tray icon or run `vxscribe open`";
    else badge.textContent = `Offline · ${err.message}`;
  }
}

// The recording light on the computer: the same red bar as on the phone and in the extension.
let deskLight = null; // { id, started, think }
async function showDeskLight(id) {
  const bar = $("desk-live");
  if (!id) {
    deskLight = null;
    bar.hidden = true;
    return;
  }
  if (deskLight?.id !== id) {
    deskLight = { id, started: Date.now(), think: false };
    try {
      const m = await api(`/api/meetings/${encodeURIComponent(id)}`);
      deskLight = { id, started: new Date(m.started_at).getTime(), think: (m.source || "").includes("think") };
    } catch {}
  }
  bar.hidden = false;
  bar.textContent = `${deskLight.think ? "Thinking out loud" : "Recording"} · ${clock((Date.now() - deskLight.started) / 1000)}`;
}
setInterval(() => deskLight && showDeskLight(deskLight.id), 1000);

// The phone's own card: what it is paired with, and what the computer has set up (read only).
function showDevice(health) {
  // The Android app keeps its pairing in its own encrypted store; it is unpaired from the computer.
  $("device-panel").hidden = false;
  $("btn-unpair-self").hidden = !!android;
  $("device-paired").textContent = `Paired with VX Scribe on ${location.host} as "${health.device_name || "this phone"}".`;
  const rows = [
    ["Speech to text", (health.stt_key_ready ?? health.deepgram_key_ready) ? `Ready (${health.stt_vendor || "deepgram"})` : "Not set up on the computer yet"],
    ["Google Drive", health.drive_accounts ? `${health.drive_accounts} account${health.drive_accounts === 1 ? "" : "s"} upload meetings` : "No Drive account connected"],
    ["VX Scribe", `Version ${health.version}`],
  ];
  $("device-desktop").replaceChildren(...rows.flatMap(([k, v]) => [el("dt", {}, k), el("dd", {}, v)]));
}

async function loadMeetings() {
  const list = $("meetings-list");
  try {
    const { data: items, offline } = await apiCached("/api/meetings");
    const status = $("library-status");
    if (offline) status.textContent = offlineNote(offline);
    else if (status.textContent.startsWith("Offline:")) status.textContent = "";
    // textContent only: titles come from filenames, calendars and LLMs (untrusted).
    list.replaceChildren(
      ...(items.length
        ? items.map((m) => {
            const li = row(` · ${statusText(m)}`);
            const title = document.createElement("a");
            title.href = `#meeting=${encodeURIComponent(m.id)}`;
            title.className = "meeting-link";
            title.textContent = m.title;
            li.prepend(title);
            if (m.drive_folder_url?.startsWith("https://")) {
              const link = document.createElement("a");
              link.href = m.drive_folder_url;
              link.textContent = " · Drive";
              link.rel = "noopener";
              link.target = "_blank";
              li.append(link);
            }
            return li;
          })
        : [row("No meetings recorded yet.", "muted")])
    );
  } catch (err) {
    list.replaceChildren(row(`Unable to load meetings: ${err.message}`, "muted"));
  }
}

async function recordAction(path, init = {}) {
  const status = $("recorder-status");
  status.textContent = "…";
  $("mic-warning").hidden = true;
  try {
    const data = await api(path, { method: "POST", ...init });
    status.textContent = data.session_id
      ? `${data.kind === "think" ? "Thinking out loud (microphone only)" : "Recording"} · ${data.session_id}`
      : `Saved: ${data.title}. ${(data.source || "").includes("think") ? "The write-up follows the transcript." : ""}`;
  } catch (err) {
    status.textContent = err.message;
  }
  await loadHealth();
  await loadMeetings();
}

function connectMeters() {
  const proto = location.protocol === "https:" ? "wss" : "ws";
  // The token rides as a subprotocol, never in the URL; the server answers with "vx-levels".
  const protocols = token ? ["vx-levels", `vx-bearer.${token}`] : ["vx-levels"];
  const ws = new WebSocket(`${proto}://${location.host}/ws/levels`, protocols);
  ws.onmessage = (event) => {
    const lv = JSON.parse(event.data);
    $("meter-left").value = lv.left_mic_peak;
    $("meter-right").value = lv.right_monitor_peak;
    $("mic-warning").hidden = !lv.mic_too_quiet;
  };
  ws.onclose = () => setTimeout(connectMeters, 3000);
}

$("btn-record").addEventListener("click", () => recordAction("/api/record/start"));
// Think out loud on the desktop: the microphone only (no speaker audio), written up when it stops.
$("btn-think").addEventListener("click", () =>
  recordAction("/api/record/start", { headers: { "content-type": "application/json" }, body: JSON.stringify({ kind: "think" }) }));
$("btn-stop").addEventListener("click", () => recordAction("/api/record/stop"));

$("btn-pair-qr").addEventListener("click", async () => {
  const box = $("qr-container");
  try {
    const data = await api("/api/pairing/qr", { method: "POST" });
    // qr_svg / app_qr_svg are generated server-side by the qrcode crate from our own pairing URIs.
    box.innerHTML = data.qr_svg;
    $("qr-web").hidden = false;
    $("qr-link").textContent = data.web_url
      ? "Phone web app: scan with the phone camera. It opens VX Scribe in Chrome, paired as this phone, no sign-in. Then Chrome's menu › Install app (or Add to Home screen)."
      : "Android app (APK): install it with Download APK, then scan this code with the phone camera.";
    $("qr-app").hidden = !data.app_qr_svg;
    if (data.app_qr_svg) $("qr-app-container").innerHTML = data.app_qr_svg;
    loadDevices();
  } catch (err) {
    $("qr-web").hidden = false;
    box.textContent = err.message;
  }
});

// Paired phones, each with Unpair (its key stops working at once).
async function loadDevices() {
  const list = $("devices-list");
  let items;
  try {
    items = (await api("/api/devices")).filter((d) => !d.revoked_at);
  } catch (err) {
    return list.replaceChildren(row(err.message, "muted"));
  }
  const sig = JSON.stringify(items.map((d) => [d.id, d.last_seen_at]));
  if (list.dataset.sig === sig) return;
  list.dataset.sig = sig;
  const when = (t) => (t ? new Date(t).toLocaleString([], { dateStyle: "medium", timeStyle: "short" }) : "never");
  list.replaceChildren(...(items.length
    ? items.map((d) => el("li", { class: "device" },
        el("span", { class: "grow" }, el("strong", {}, d.device_name), " ",
          el("span", { class: "muted small" }, `paired ${when(d.created_at)} · last seen ${when(d.last_seen_at)}`)),
        el("button", { type: "button", class: "btn ghost", onclick: async (e) => {
          const btn = e.currentTarget;
          if (!btn.dataset.armed) {
            btn.dataset.armed = "1";
            btn.textContent = "Click again to unpair";
            return;
          }
          try {
            await api(`/api/devices/${encodeURIComponent(d.id)}`, { method: "DELETE" });
            delete list.dataset.sig;
            loadDevices();
          } catch (err) {
            btn.textContent = err.message;
          }
        } }, "Unpair")))
    : [row("No phone paired yet.", "muted")]));
}

const KIND_TEXT = { google_personal: "Google", google_workspace: "Google Workspace", microsoft365: "Microsoft" };

// One row per connected account: read its calendar, upload meetings to its Drive (Google
// only), Work or Personal, Remove. Shared with the setup wizard (settings.js). `note` shows
// what Remove did (it forgets the account on this computer only).
async function renderAccounts(list, note) {
  let items;
  try {
    items = await api("/api/accounts");
  } catch (err) {
    list.replaceChildren(el("li", { class: "muted" }, err.message));
    return;
  }
  // Polled every few seconds: redraw only when something changed, so a half-done Remove or an
  // open menu is not reset.
  const sig = JSON.stringify(items);
  if (list.dataset.sig === sig) return;
  list.dataset.sig = sig;
  if (!items.length) {
    list.replaceChildren(el("li", { class: "muted" }, "No accounts connected yet."));
    return;
  }
  list.replaceChildren(...items.map((a) => {
    const status = el("span", { class: "muted", role: "status" });
    const change = async (body) => {
      try {
        await api(`/api/accounts/${a.id}`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        });
        status.textContent = "Saved.";
      } catch (err) {
        status.textContent = err.message;
        delete list.dataset.sig;
        renderAccounts(list, note);
      }
    };
    const toggle = (field, text) => el("label", { class: "check" },
      el("input", { type: "checkbox", checked: a[field], onchange: (e) => change({ [field]: e.target.checked }) }),
      text);
    const google = a.kind !== "microsoft365"; // the API (serde) spelling, not the DB one
    const profile = el("select", { class: "input", "aria-label": `Meetings from ${a.email} are`,
      onchange: (e) => change({ profile: e.target.value }) },
      ...[["work", "Work meetings"], ["personal", "Personal meetings"]]
        .map(([v, t]) => el("option", { value: v, selected: a.profile === v }, t)));
    const remove = el("button", { type: "button", class: "btn ghost", onclick: async (e) => {
      const btn = e.currentTarget;
      if (!btn.dataset.armed) {
        btn.dataset.armed = "1";
        btn.textContent = "Click again to remove from VXScribe";
        return;
      }
      try {
        const res = await api(`/api/accounts/${a.id}`, { method: "DELETE" });
        if (note && res.note) note.textContent = res.note;
        renderAccounts(list, note);
      } catch (err) {
        status.textContent = err.message;
      }
    } }, "Remove");
    // Signed in before VXScribe asked only for its own Drive files (`drive.file`).
    const older = a.full_drive_access ? el("p", { class: "muted" },
      "Signed in with an older VXScribe that could see all of your Drive. It keeps working. Reconnect to limit VXScribe to the files and folders it created.") : null;
    return el("li", { class: "account" },
      el("div", { class: "account-head" }, el("strong", {}, a.email), " ",
        el("span", { class: "muted" }, KIND_TEXT[a.kind] || a.kind)), older,
      el("div", { class: "account-controls" },
        toggle("calendar_enabled", "Read calendar"),
        google ? toggle("drive_enabled", "Upload meetings to Drive") : el("span", { class: "muted" }, "No Drive uploads"),
        profile, remove, status));
  }));
}

// Plain text plus the admin's approval link (built by the server for Microsoft's own host).
function showAdminLink(status, text, link) {
  status.replaceChildren(text, " ");
  if (link?.startsWith("https://login.microsoftonline.com/")) {
    status.append(el("a", { href: link, target: "_blank", rel: "noopener" }, "Admin approval link"));
  }
}

// A sign-in that ended without connecting says why here (Microsoft: with the admin's link);
// one that ended otherwise (connected, cancelled, replaced) clears the waiting text.
async function loadSignIn(status) {
  try {
    const { pending, problem } = await api("/api/accounts/connect");
    if (problem) {
      delete status.dataset.waiting;
      if (status.dataset.problem !== problem.message) {
        status.dataset.problem = problem.message;
        showAdminLink(status, problem.message, problem.admin_link);
      }
    } else if (!pending && status.dataset.waiting) {
      delete status.dataset.waiting;
      status.textContent = "";
    }
  } catch {}
}

const loadAccounts = () => {
  renderAccounts($("accounts-list"), $("accounts-status"));
  loadSignIn($("accounts-status"));
};

// While a sign-in waits for its tab: what to do, and a way to stop it.
function showWaiting(status, text, adminLink) {
  if (adminLink) showAdminLink(status, text, adminLink);
  else status.replaceChildren(text);
  status.dataset.waiting = "1";
  status.append(" ", el("button", { type: "button", class: "btn ghost", onclick: async () => {
    try {
      await api("/api/accounts/connect", { method: "DELETE" });
      delete status.dataset.waiting;
      status.textContent = "Sign-in cancelled. Nothing was connected.";
    } catch (err) {
      status.textContent = err.message;
    }
  } }, "Cancel sign-in"));
}

// Consent pages we are willing to open; anything else from the API is shown, not followed.
const CONSENT_HOSTS = ["accounts.google.com", "login.microsoftonline.com"];

// Shared with the setup wizard (settings.js). The tab opens only once the server has a sign-in
// page for it; if sign-in cannot start, the reason shows here and no tab opens.
async function connectAccount(provider, status) {
  status.textContent = "Starting sign-in…";
  try {
    delete status.dataset.problem;
    const { auth_url, admin_link } = await api("/api/accounts/connect", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ provider }),
    });
    if (!CONSENT_HOSTS.includes(new URL(auth_url).hostname)) throw new Error("unexpected sign-in URL");
    const tab = window.open(auth_url, "_blank");
    if (tab) {
      tab.opener = null;
      showWaiting(status, admin_link
        ? "Finish signing in in the new tab, then come back here. If Microsoft says an admin of your organisation must approve VXScribe, nothing is connected: send an admin this link."
        : "Finish signing in in the new tab, then come back here.", admin_link);
    } else {
      showWaiting(status, "Popup blocked:");
      status.firstChild.after(" ", el("a", { href: auth_url, target: "_blank", rel: "noopener" }, "open the sign-in page"));
    }
  } catch (err) {
    status.textContent = err.message;
  }
}

for (const id of ["btn-connect-google", "btn-connect-microsoft"]) {
  $(id).addEventListener("click", (event) =>
    connectAccount(event.currentTarget.dataset.provider, $("accounts-status"))
  );
}

if (android) {
  // A phone cannot mint pairing codes or sign in cloud accounts; it records natively instead.
  $("pairing-panel").hidden = true;
  $("accounts-panel").hidden = true;
  $("providers-panel").hidden = true;
  $("owner-nav").hidden = true;
  $("phone-panel").hidden = false;
  $("btn-phone-record").addEventListener("click", () => android.startRecording());
  // Older APKs have no Think out loud on the native recorder.
  $("btn-phone-think").hidden = typeof android.startThink !== "function";
  $("btn-phone-think").addEventListener("click", () => android.startThink());
  $("btn-phone-stop").addEventListener("click", () => android.stopRecording());
  const started = { kind: "", at: 0 };
  const phoneLight = () => {
    const kind = typeof android.recordingKind === "function" ? android.recordingKind() : "";
    if (kind !== started.kind) Object.assign(started, { kind, at: Date.now() });
    const bar = $("phone-live");
    bar.hidden = !kind;
    if (kind) bar.textContent = `${kind === "think" ? "Thinking out loud" : "Recording"} · ${clock((Date.now() - started.at) / 1000)} · screen-off OK`;
  };
  phoneLight();
  setInterval(phoneLight, 1000);
}

// ---------- Record here (phone web app / any browser away from the desktop) ----------

const recorder = window.VxRecorder;
let isDevice = false;
// A paired phone (or another computer) gets the same library, meeting pages and exports, and
// records with its own microphone. Settings, sign-ins and pairing stay on the desktop, where
// the keys and Google tokens live.
function deviceMode() {
  if (isDevice || android) return;
  isDevice = true;
  try { localStorage.setItem("vx-device-mode", "1"); } catch {}
  for (const id of ["pairing-panel", "accounts-panel", "providers-panel", "recorder-panel", "readiness-panel"]) $(id).hidden = true;
  $("owner-nav").hidden = true;
  $("here-panel").hidden = false;
  renderHere();
}

$("btn-unpair-self").addEventListener("click", async (event) => {
  const btn = event.currentTarget;
  if (!btn.dataset.armed) {
    btn.dataset.armed = "1";
    btn.textContent = "Tap again to unpair: recordings still waiting here stay on the phone";
    return;
  }
  try {
    await api("/api/devices/self", { method: "DELETE" });
    tokenStore.set("");
    try { localStorage.removeItem(OWNER_KEY); } catch {}
    $("device-status").textContent = "Unpaired. Scan a new pairing QR from your computer to pair again.";
    btn.hidden = true;
  } catch (err) {
    $("device-status").textContent = err.message;
  }
});

const STATE_TEXT = { recording: "Recording", queued: "Waiting to upload", done: "Uploaded", failed: "Not uploaded" };
const sizeText = (b) => (b > 1e6 ? `${(b / 1e6).toFixed(1)} MB` : `${Math.round((b || 0) / 1e3)} kB`);

async function renderHere() {
  if (!recorder || $("here-panel").hidden) return;
  const active = recorder.active();
  $("btn-here-record").hidden = !!active;
  $("btn-here-think").hidden = !!active;
  $("btn-here-stop").hidden = !active;
  const live = $("here-live");
  live.hidden = !active;
  $("here-level").hidden = !active;
  if (active) live.textContent = `${active.kind === "think" ? "Thinking out loud" : "Recording"} · ${clock(active.seconds)} · saved on this device as it goes${active.liveWords ? ` · ${active.liveWords}` : ""}`;
  if (!recorder.supported()) {
    $("here-status").textContent = window.isSecureContext
      ? "This browser cannot record audio."
      : "Recording needs this app's https:// address (browsers allow the microphone only there).";
  }
  const recs = await recorder.list().catch(() => []);
  $("here-list").replaceChildren(...(recs.length
    ? recs.slice(0, 30).map((r) => {
        const li = document.createElement("li");
        li.dataset.state = r.state;
        li.dataset.id = r.id;
        const text = el("span", { class: "grow" });
        const name = r.state === "done" && r.meetingId ? el("a", { href: `#meeting=${encodeURIComponent(r.meetingId)}`, class: "meeting-link" }, r.title) : el("strong", {}, r.title);
        text.append(name, ` · ${r.kind === "think" ? "Think out loud · " : r.shared ? "Shared · " : ""}${STATE_TEXT[r.state] || r.state}${r.state !== "done" ? ` · ${sizeText(r.bytes)}` : ""}`);
        if (r.note) text.append(el("br"), el("span", { class: "muted small" }, r.note));
        if (r.error && r.state !== "done") text.append(el("br"), el("span", { class: "muted small" }, r.error));
        li.append(text);
        if (r.state === "queued" || r.state === "failed") {
          li.append(el("button", { class: "btn", type: "button", onclick: () => recorder.retry(r.id).then(renderHere) }, "Upload now"));
          li.append(el("button", { class: "btn", type: "button", onclick: () => recorder.download(r.id) }, "Save file"));
        }
        if (r.state === "done" || r.state === "failed") {
          li.append(el("button", { class: "btn ghost", type: "button", onclick: () => recorder.remove(r.id).then(renderHere) }, "Remove"));
        }
        return li;
      })
    : [row("Nothing recorded on this device yet.", "muted")]));
}

async function startHere(kind) {
  $("here-status").textContent = "";
  try {
    await recorder.start(kind);
  } catch (err) {
    $("here-status").textContent = err.name === "NotAllowedError"
      ? "The microphone is blocked for this app. Allow it in the browser's site settings (the lock icon), then try again."
      : err.message;
  }
  renderHere();
}

if (recorder) {
  $("btn-here-record").addEventListener("click", () => startHere("record"));
  $("btn-here-think").addEventListener("click", () => startHere("think"));
  $("btn-here-stop").addEventListener("click", async () => {
    $("here-status").textContent = "Saving…";
    const rec = await recorder.stop().catch((err) => ($("here-status").textContent = err.message, null));
    if (rec) $("here-status").textContent = `Saved on this device: ${rec.title}. It uploads to the desktop when it can be reached.`;
    renderHere();
  });
  recorder.onChange(() => { renderHere(); loadMeetings(); });
  setInterval(() => recorder.active() && renderHere(), 1000);
  setInterval(() => {
    if (recorder.active()) $("here-level-bar").style.width = `${Math.round(recorder.level() * 100)}%`;
  }, 100);
  const shared = new URLSearchParams(location.search).get("shared");
  if (shared) {
    $("here-status").textContent = `${shared} shared file${shared === "1" ? "" : "s"} added; uploading when the desktop can be reached.`;
    history.replaceState(null, "", location.pathname + location.hash);
  }
}
// Away from the desktop (or remembered from last time, for opening offline): device mode now.
if (!android && (!onLoopback || (() => { try { return localStorage.getItem("vx-device-mode") === "1"; } catch { return false; } })())) {
  deviceMode();
}
if (recorder && !android) recorder.recover().then(() => recorder.sync());

// ---------- Meeting page (#meeting=<id>) ----------

const STATUS_TEXT = {
  recording: "Recording", captured: "Queued for transcription", transcribing: "Transcribing",
  summarizing: "Writing notes", publishing: "Uploading to Drive", completed: "Done", failed: "Failed",
  no_speech: "No speech heard",
};
// "Done" only once it is in Drive; a meeting kept on this computer says so (the reason is in error_message).
// shortcut: keyed on the text meetings.rs writes when a delete stops part way; add a `deleting`
// field to MeetingRecord if that text ever changes.
const halfDeleted = (m) => !!m.error_message?.startsWith("Delete did not finish");
const localOnly = (m) => m.status === "completed" && !m.drive_folder_url && !halfDeleted(m);
// A job parked until a key is saved (pipeline.rs: "Waiting for the <Provider> API key ...";
// notes written before 2026-11-29 say "Waiting for a <provider> key ...").
const waitingForKey = (m) => m.status !== "completed" && m.status !== "failed"
  && /^Waiting for (?:the|a) (.+?) (?:API )?key/.exec(m.error_message || "")?.[1];
const statusText = (m) => (halfDeleted(m) ? "Delete did not finish"
  : waitingForKey(m) ? (m.status === "summarizing"
    ? `Transcript ready · notes wait for the ${waitingForKey(m)} API key (Settings › Providers)`
    : `Waiting for the ${waitingForKey(m)} API key (Settings › Providers)`)
  : localOnly(m) ? "Saved on this computer only, not uploaded" : STATUS_TEXT[m.status] || m.status);
const clock = (sec) => {
  const s = Math.max(0, Math.round(sec || 0));
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = String(s % 60).padStart(2, "0");
  return h ? `${h}:${String(m).padStart(2, "0")}:${r}` : `${m}:${r}`;
};
// The daemon names each raw speaker id the way the transcript export does (speaker_labels).
let speakerLabels = {};
const speakerOf = (seg) => speakerLabels[seg.speaker_id] || seg.speaker_name || seg.speaker_id || "Unknown";

// Markdown from the notes step, shown as headings, bullets and paragraphs via textContent only.
function renderNotes(md) {
  const box = $("meeting-summary");
  if (!md) return box.replaceChildren(Object.assign(document.createElement("p"), { className: "muted", textContent: "No notes yet." }));
  const out = [];
  let list = null;
  for (const raw of md.split("\n")) {
    const line = raw.trim();
    const heading = line.match(/^(#{1,6})\s+(.*)$/);
    const bullet = line.match(/^(?:[-*]|\d+\.)\s+(.*)$/);
    if (bullet) {
      if (!list) out.push((list = document.createElement("ul")));
      const li = document.createElement("li");
      // "- [ ] task" (to-dos, coding tasks) reads as a checkbox.
      li.textContent = bullet[1].replace(/^\[ \]\s*/, "☐ ").replace(/^\[x\]\s*/i, "☑ ").replace(/\*\*/g, "");
      list.append(li);
      continue;
    }
    list = null;
    if (!line) continue;
    const node = document.createElement(heading ? (heading[1].length <= 2 ? "h3" : "h4") : "p");
    if (line === "---") continue;
    node.textContent = (heading ? heading[2] : line.replace(/^>\s*/, "")).replace(/\*\*/g, "").replace(/^_(.*)_$/, "$1");
    out.push(node);
  }
  box.replaceChildren(...out);
}

function row(text, cls) {
  const li = document.createElement("li");
  if (cls) li.className = cls;
  li.textContent = text;
  return li;
}

let meetingTimer = null;
async function showMeeting(id) {
  clearTimeout(meetingTimer);
  $("library-status").textContent = "";
  for (const v of ["view-home", "view-settings"]) $(v).hidden = true;
  $("view-meeting").hidden = false;
  let m;
  let offline = null;
  try {
    ({ data: m, offline } = await apiCached(`/api/meetings/${encodeURIComponent(id)}`));
  } catch (err) {
    $("meeting-title").textContent = `Unable to load this meeting: ${err.message}`;
    return;
  }
  if (location.hash !== `#meeting=${encodeURIComponent(id)}`) return; // navigated away meanwhile
  $("meeting-title").textContent = m.title;
  document.title = `${m.title} · VXScribe`;
  let transcript = null;
  try { transcript = m.transcript_json ? JSON.parse(m.transcript_json) : null; } catch {}
  speakerLabels = m.speaker_labels || {};
  const segments = transcript?.segments || [];
  const started = new Date(m.started_at);
  const duration = m.duration_ms ? m.duration_ms / 1000 : transcript?.duration_sec;
  const facts = [
    ["Date", started.toLocaleString([], { dateStyle: "medium", timeStyle: "short" })],
    ["Length", duration ? clock(duration) : "—"],
    ["Status", statusText(m)],
    ["Calendar", m.calendar_event_id ? "Matched a calendar event" : "No calendar match"],
    ["Drive", m.drive_folder_url ? "Published" : m.target_account_id ? "Not uploaded yet" : "Local only"],
    ["Source", m.source],
  ];
  $("meeting-facts").replaceChildren(...facts.flatMap(([k, v]) => {
    const dt = document.createElement("dt"), dd = document.createElement("dd");
    dt.textContent = k;
    dd.textContent = v;
    return [dt, dd];
  }));
  const problem = offline ? offlineNote(offline) : m.error_message;
  $("meeting-error").hidden = !problem;
  $("meeting-error").textContent = problem || "";
  for (const f of ["md", "txt", "copy"]) {
    const id = f === "copy" ? "meeting-copy" : `meeting-export-${f}`;
    $(id).dataset.id = m.id;
    $(id).hidden = !m.transcript_json;
  }
  $("meeting-export-summary").hidden = !m.summary_md;
  $("meeting-export-summary").dataset.id = m.id;
  const drive = $("meeting-drive");
  drive.hidden = !m.drive_folder_url?.startsWith("https://");
  if (!drive.hidden) drive.href = m.drive_folder_url;
  const noWriteUp = m.status === "completed" && (m.summary_md || "").includes("## No write-up");
  $("meeting-retry").hidden = halfDeleted(m) || !(m.status === "failed" || localOnly(m) || noWriteUp);
  $("meeting-retry").textContent = noWriteUp ? "Write it up now" : localOnly(m) ? "Upload to Drive" : "Retry";
  $("meeting-retry").dataset.id = m.id;
  // The 5 s refresh re-renders this page; an open confirmation for the same meeting stays open.
  const del = $("meeting-delete");
  if (del.dataset.id !== m.id) closeDeleteConfirm();
  del.dataset.id = m.id;
  del.dataset.title = m.title;
  del.hidden = m.status === "recording";

  const counts = new Map();
  for (const seg of segments) {
    const name = speakerOf(seg);
    const c = counts.get(name) || { lines: 0, sec: 0 };
    c.lines += 1;
    c.sec += Math.max(0, (seg.end_sec || 0) - (seg.start_sec || 0));
    counts.set(name, c);
  }
  $("meeting-speakers").replaceChildren(...(counts.size
    ? [...counts].sort((a, b) => b[1].sec - a[1].sec)
        .map(([name, c]) => row(`${name} · ${c.lines} lines · ${clock(c.sec)} talking`))
    : [row("No transcript yet.", "muted")]));
  renderNotes(m.summary_md);
  $("meeting-transcript").replaceChildren(...(segments.length
    ? segments.map((seg) => {
        const li = document.createElement("li");
        const time = document.createElement("span");
        time.className = "ts";
        time.textContent = clock(seg.start_sec);
        const who = document.createElement("strong");
        who.textContent = `${speakerOf(seg)}: `;
        li.append(time, who, seg.text);
        return li;
      })
    : [row("No transcript yet.", "muted")]));
  if (offline || !["completed", "failed", "no_speech"].includes(m.status)) meetingTimer = setTimeout(() => route(), offline ? 15000 : 5000);
}

$("meeting-retry").addEventListener("click", async (event) => {
  const btn = event.currentTarget;
  btn.disabled = true;
  $("meeting-retry-status").textContent = "Queuing…";
  try {
    await api(`/api/meetings/${encodeURIComponent(btn.dataset.id)}/retry`, { method: "POST" });
    $("meeting-retry-status").textContent = "Queued. This page updates as it runs.";
    await route();
  } catch (err) {
    $("meeting-retry-status").textContent = err.message;
  } finally {
    btn.disabled = false;
  }
});

// Export: the daemon's own formatted transcript (the same bytes as 02_Transcript.md), saved as a
// file. Kept on the device once fetched, so it can be saved again offline.
function saveFile(name, text, type) {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([text], { type }));
  a.download = name;
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(a.href), 10000);
}
const fileStem = (m) => `${(m.title || "Recording").replace(/[\\/:*?"<>|]+/g, "-").slice(0, 80)} ${new Date(m.started_at).toISOString().slice(0, 10)}`;

async function exportTranscript(id, format, { copy = false } = {}) {
  const status = $("meeting-retry-status");
  const key = `/api/meetings/${encodeURIComponent(id)}/transcript?format=${format}`;
  const { data: m } = await apiCached(`/api/meetings/${encodeURIComponent(id)}`);
  let text;
  try {
    const res = await fetch(key, { headers: token ? { Authorization: `Bearer ${token}` } : {} });
    if (!res.ok) throw Object.assign(new Error((await res.json().catch(() => ({}))).error || `HTTP ${res.status}`), { status: res.status });
    text = await res.text();
    store?.cachePut(key, text).catch(() => {});
  } catch (err) {
    const hit = err.status ? null : await store?.cacheGet(key).catch(() => null);
    if (!hit) return (status.textContent = `Export failed: ${err.message}`);
    text = hit.value;
  }
  if (copy) {
    try {
      await navigator.clipboard.writeText(text);
      status.textContent = "Transcript copied to the clipboard.";
    } catch (err) {
      status.textContent = `Copy failed (${err.message}); use Transcript .md instead.`;
    }
    return;
  }
  saveFile(`${fileStem(m)}.${format}`, text, format === "md" ? "text/markdown" : "text/plain");
  status.textContent = `Saved ${fileStem(m)}.${format}`;
}
$("meeting-export-md").addEventListener("click", (e) => exportTranscript(e.currentTarget.dataset.id, "md"));
$("meeting-copy").addEventListener("click", (e) => exportTranscript(e.currentTarget.dataset.id, "md", { copy: true }));
$("meeting-export-txt").addEventListener("click", (e) => exportTranscript(e.currentTarget.dataset.id, "txt"));
$("meeting-export-summary").addEventListener("click", async (e) => {
  const { data: m } = await apiCached(`/api/meetings/${encodeURIComponent(e.currentTarget.dataset.id)}`);
  saveFile(`${fileStem(m)} summary.md`, m.summary_md || "", "text/markdown");
  $("meeting-retry-status").textContent = `Saved ${fileStem(m)} summary.md`;
});

function closeDeleteConfirm() {
  $("meeting-delete-confirm").hidden = true;
  $("meeting-delete").setAttribute("aria-expanded", "false");
  $("meeting-delete-status").textContent = "";
  $("meeting-delete-yes").disabled = false;
}

// Delete: an in-page confirmation (no browser dialog) that first asks the desktop about Drive.
$("meeting-delete").addEventListener("click", async (event) => {
  const id = event.currentTarget.dataset.id;
  const panel = $("meeting-delete-confirm");
  if (!panel.hidden) return closeDeleteConfirm();
  panel.hidden = false;
  event.currentTarget.setAttribute("aria-expanded", "true");
  const note = $("meeting-delete-drive"), choice = $("meeting-delete-drive-choice");
  choice.hidden = true;
  $("meeting-delete-drive-trash").checked = false;
  note.textContent = "Checking Google Drive…";
  $("meeting-delete-yes").focus();
  try {
    const copy = await api(`/api/meetings/${encodeURIComponent(id)}/drive-copy`);
    if (copy.exists && copy.can_trash) {
      note.textContent = "A copy of this meeting is in Google Drive. It stays there unless you tick the box.";
      choice.hidden = false;
    } else if (copy.exists) {
      note.textContent = `A copy of this meeting is in Google Drive and stays there. ${copy.why || ""}`;
    } else {
      note.textContent = copy.why || "There is no copy of this meeting in Google Drive.";
    }
  } catch (err) {
    note.textContent = `Could not check Google Drive (${err.message}). Any Drive copy stays there.`;
  }
});

$("meeting-delete-no").addEventListener("click", () => {
  closeDeleteConfirm();
  $("meeting-delete").focus();
});

$("meeting-delete-yes").addEventListener("click", async (event) => {
  const btn = event.currentTarget;
  const { id, title } = $("meeting-delete").dataset;
  const trashDrive = !$("meeting-delete-drive-choice").hidden && $("meeting-delete-drive-trash").checked;
  btn.disabled = true;
  $("meeting-delete-status").textContent = "Moving to the trash…";
  try {
    const done = await api(`/api/meetings/${encodeURIComponent(id)}${trashDrive ? "?drive=trash" : ""}`, { method: "DELETE" });
    const drive = { trashed: " Its Drive copy is in Drive's trash.", kept: " Its Drive copy was kept." }[done.drive] || "";
    closeDeleteConfirm();
    $("library-status").textContent = `Moved "${title}" to this computer's trash.${drive}`;
    location.hash = "";
  } catch (err) {
    $("meeting-delete-status").textContent = err.message;
    btn.disabled = false;
  }
});

function route() {
  const id = new URLSearchParams(location.hash.slice(1)).get("meeting");
  if (id) return showMeeting(id);
  clearTimeout(meetingTimer);
  document.title = "VXScribe";
  if (!$("view-meeting").hidden) {
    closeDeleteConfirm();
    $("view-meeting").hidden = true;
    $("view-home").hidden = false;
    loadMeetings();
  }
}
window.addEventListener("hashchange", route);

if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").catch(() => {});
}

loadHealth();
// Recordings also start and stop from the tray, the extension and auto-detection.
setInterval(loadHealth, 3000);
loadMeetings();
route();
// Live transcript of every recording running now (this computer, the extension, a phone).
window.VxLive?.start(token);
if (!android && !isDevice) {
  loadAccounts();
  setInterval(loadAccounts, 5000);
  loadDevices();
  setInterval(loadDevices, 15000);
}
// Import a file: the same upload (and pipeline) the phone uses. FormData sets its own
// multipart Content-Type, so none is set here.
$("btn-import").addEventListener("click", () => $("import-file").click());
$("import-file").addEventListener("change", async (event) => {
  const input = event.currentTarget;
  const file = input.files[0];
  const status = $("import-status");
  if (!file) return;
  const body = new FormData();
  body.append("file", file, file.name);
  status.textContent = `Importing ${file.name}…`;
  try {
    const meeting = await api("/api/upload", { method: "POST", body });
    status.textContent = `Imported: ${meeting.title}. It is being transcribed.`;
    loadMeetings();
  } catch (err) {
    status.textContent = err.message;
  }
  input.value = "";
});

connectMeters();
