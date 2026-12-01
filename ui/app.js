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
    badge.textContent = (data.stt_key_ready ?? data.deepgram_key_ready) ? "Ready" : "Needs setup";
    badge.dataset.state = (data.stt_key_ready ?? data.deepgram_key_ready) ? "ok" : "warn";
    setRecording(data.recording_active);
    showDeskLight(data.recording_active ? data.active_session_id : null);
    if (data.caller === "device") {
      deviceMode();
      showDevice(data);
    }
  } catch (err) {
    badge.dataset.state = "warn";
    if (android || !onLoopback) badge.textContent = token
      ? (err.status ? `Can't connect · ${err.message}` : "Offline · recordings are kept on this phone")
      : "Not connected · scan the code shown on your computer";
    else if (err.status === 401) badge.textContent = "Locked · open VX Scribe from its tray icon";
    else badge.textContent = "VX Scribe isn't running";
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
    ["Speech to text", (health.stt_key_ready ?? health.deepgram_key_ready) ? `Ready (${health.stt_vendor || "deepgram"})` : "Not set up on your computer yet"],
    ["Google Drive", health.drive_accounts ? `Notes saved to ${health.drive_accounts} account${health.drive_accounts === 1 ? "" : "s"}` : "Not connected"],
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
    // An upload's "Uploaded …" line stops once its row is listed: the row says how far along it is.
    const imported = $("import-status");
    if (imported.dataset.meeting && items.some((m) => m.id === imported.dataset.meeting)) {
      delete imported.dataset.meeting;
      imported.textContent = "";
    }
    // textContent only: titles come from filenames, calendars and LLMs (untrusted).
    list.replaceChildren(
      ...(items.length
        ? items.map((m) => {
            const li = el("li", { class: "meeting-row" });
            const title = document.createElement("a");
            title.href = `#meeting=${encodeURIComponent(m.id)}`;
            title.className = "meeting-link";
            title.textContent = m.title;
            const when = m.started_at ? new Date(m.started_at).toLocaleString([], { dateStyle: "medium", timeStyle: "short" }) : "";
            li.append(title, el("span", { class: "meeting-meta" }, [when, statusText(m)].filter(Boolean).join(" · ")));
            if (m.drive_folder_url?.startsWith("https://")) {
              li.append(el("a", { href: m.drive_folder_url, rel: "noopener", target: "_blank", class: "drive-link" }, "Open in Drive"));
            }
            return li;
          })
        : [row("No meetings yet. Press Start recording, or upload a recording you already have.", "muted empty")])
    );
  } catch (err) {
    list.replaceChildren(row(`Couldn't load your meetings: ${err.message}`, "muted"));
  }
}

async function recordAction(path, init = {}) {
  const status = $("recorder-status");
  status.textContent = "One moment…";
  $("mic-warning").hidden = true;
  try {
    const data = await api(path, { method: "POST", ...init });
    status.textContent = data.session_id
      ? `${data.kind === "think" ? "Thinking out loud (microphone only)" : "Recording"} · ${data.session_id}`
      : `Saved: ${data.title}. Your transcript and notes are on the way; they appear in the Meeting Library below.`;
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

let autoRecordOn = false;
function renderAutoRecordBar(s) {
  const bar = $("auto-record-bar");
  const btn = $("btn-auto-record");
  const chk = $("chk-free-local");
  const note = $("auto-record-note");
  if (!bar || !btn || !s) return;
  autoRecordOn = Boolean(s.auto_detect_meetings);
  btn.textContent = autoRecordOn ? "Auto-Record Meetings: ON" : "Auto-Record Meetings: OFF";
  btn.className = `btn ${autoRecordOn ? "auto-on" : "auto-off"}`;
  btn.setAttribute("aria-pressed", String(autoRecordOn));
  if (chk && document.activeElement !== chk) {
    chk.checked = s.auto_transcribe_local !== false;
  }
  if (note) {
    note.textContent = autoRecordOn
      ? "Watching for Zoom, Meet, Teams, Webex & NHEP calls"
      : "Press Start recording when you want to capture";
  }
}

async function syncDesktopSettings() {
  if (android || isDevice) return;
  try {
    const s = await api("/api/settings");
    latestSettingsView = s;
    renderAutoRecordBar(s);
  } catch {}
}

$("btn-record").addEventListener("click", () =>
  recordAction("/api/record/start", {
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ free_local: Boolean($("chk-free-local")?.checked) }),
  })
);
// Think out loud on the desktop: the microphone only (no speaker audio), written up when it stops.
$("btn-think").addEventListener("click", () =>
  recordAction("/api/record/start", {
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ kind: "think", free_local: Boolean($("chk-free-local")?.checked) }),
  })
);
$("btn-stop").addEventListener("click", () => recordAction("/api/record/stop"));

$("btn-auto-record")?.addEventListener("click", async () => {
  const btn = $("btn-auto-record");
  btn.disabled = true;
  try {
    const s = await api("/api/settings", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ auto_detect_meetings: !autoRecordOn }),
    });
    latestSettingsView = s;
    renderAutoRecordBar(s);
    const box = $("auto-detect");
    if (box) box.checked = Boolean(s.auto_detect_meetings);
  } catch (err) {
    $("recorder-status").textContent = err.message;
  } finally {
    btn.disabled = false;
  }
});

$("chk-free-local")?.addEventListener("change", async (e) => {
  const checked = e.currentTarget.checked;
  try {
    const s = await api("/api/settings", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ auto_transcribe_local: checked }),
    });
    latestSettingsView = s;
    renderAutoRecordBar(s);
  } catch (err) {
    e.currentTarget.checked = !checked;
    $("recorder-status").textContent = err.message;
  }
});

$("btn-pair-qr").addEventListener("click", async () => {
  const box = $("qr-container");
  try {
    const data = await api("/api/pairing/qr", { method: "POST" });
    // qr_svg / app_qr_svg are generated server-side by the qrcode crate from our own pairing URIs.
    box.innerHTML = data.qr_svg;
    $("qr-web").hidden = false;
    $("qr-link").textContent = data.web_url
      ? "Scan this with your phone's camera. VX Scribe opens in Chrome, already connected. To keep it on your home screen, use Chrome's menu › Add to Home screen."
      : "Android app: install it first (Get the Android app), then scan this code with your phone's camera.";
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
          el("span", { class: "muted small" }, `added ${when(d.created_at)} · last used ${when(d.last_seen_at)}`)),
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
    : [row("No phones connected yet.", "muted")]));
}

const KIND_TEXT = {
  google_personal: "Google",
  google_workspace: "Google Workspace",
  microsoft365: "Microsoft",
  zoom: "Zoom",
  apple_icloud_caldav: "Apple iCloud",
  generic_ics_feed: "ICS Calendar",
};
let latestSettingsView = null;

function connectorStatusBadge(connected, label) {
  return connected
    ? el("span", { class: "pill ok" }, label || "Connected ✓")
    : el("span", { class: "pill" }, "Not connected");
}

function renderConnectorsGrid(items) {
  const grid = $("connectors-grid");
  if (!grid) return;
  const status = $("accounts-status");
  const oauthMap = new Map((latestSettingsView?.oauth_clients || []).map((c) => [c.provider, c]));
  const byKinds = (kinds) => items.filter((a) => kinds.includes(a.kind));
  const disconnectOne = async (acct) => {
    try {
      const res = await api(`/api/accounts/${acct.id}`, { method: "DELETE" });
      if (status && res.note) status.textContent = res.note;
      loadAccounts();
    } catch (err) {
      if (status) status.textContent = err.message;
    }
  };

  const oauthRow = (provider, title, subtitle, kinds, btnId, btnText) => {
    const matches = byKinds(kinds);
    const client = oauthMap.get(provider);
    const configured = !client || client.client_id?.configured;
    const connected = matches.length > 0;
    const badgeText = connected ? `Connected ✓ (${matches.map((m) => m.email).join(", ")})` : "Not connected";
    const info = el(
      "div",
      { class: "connector-info" },
      el("div", { class: "connector-head" }, el("strong", {}, title), connectorStatusBadge(connected, badgeText)),
      el(
        "span",
        { class: "muted small" },
        !configured
          ? `${subtitle} · Add ${title} OAuth Client ID in Settings › Advanced › Sign-in apps.`
          : subtitle,
      ),
    );
    const actions = el("div", { class: "connector-actions" });
    actions.append(
      el(
        "button",
        {
          type: "button",
          id: btnId,
          class: connected ? "btn small-btn" : "btn primary small-btn",
          "data-provider": provider,
          onclick: () => connectAccount(provider, status),
        },
        connected ? "Add / Reconnect" : btnText,
      ),
    );
    if (connected) {
      actions.append(
        el(
          "button",
          {
            type: "button",
            class: "btn ghost small-btn",
            onclick: () => disconnectOne(matches[0]),
          },
          "Disconnect",
        ),
      );
    }
    return el("div", { class: "connector-row" }, info, actions);
  };

  const caldavMatches = byKinds(["apple_icloud_caldav"]);
  const caldavConnected = caldavMatches.length > 0;
  const caldavForm = el("div", { class: "connector-inline", hidden: true });
  const caldavEmail = el("input", { type: "text", class: "input", placeholder: "Apple ID email", autocomplete: "off" });
  const caldavPass = el("input", { type: "password", class: "input", placeholder: "App-specific password", autocomplete: "off" });
  const caldavBtn = el("button", { type: "button", class: "btn primary small-btn" }, "Verify & Connect");
  caldavBtn.addEventListener("click", async () => {
    caldavBtn.disabled = true;
    status.textContent = "Verifying Apple iCloud CalDAV…";
    try {
      await api("/api/accounts/connect/caldav", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ email: caldavEmail.value, password: caldavPass.value }),
      });
      caldavEmail.value = "";
      caldavPass.value = "";
      caldavForm.hidden = true;
      status.textContent = "Apple iCloud Calendar connected.";
      loadAccounts();
    } catch (err) {
      status.textContent = err.message;
    } finally {
      caldavBtn.disabled = false;
    }
  });
  caldavForm.append(
    el("div", { class: "connector-inline-fields" }, caldavEmail, caldavPass, caldavBtn),
  );
  const caldavRow = el(
    "div",
    { class: "connector-row" },
    el(
      "div",
      { class: "connector-info" },
      el(
        "div",
        { class: "connector-head" },
        el("strong", {}, "Apple iCloud Calendar"),
        connectorStatusBadge(
          caldavConnected,
          caldavConnected ? `Connected ✓ (${caldavMatches.map((m) => m.email).join(", ")})` : "Not connected",
        ),
      ),
      el("span", { class: "muted small" }, "CalDAV calendar sync using an Apple app-specific password"),
    ),
    el(
      "div",
      { class: "connector-actions" },
      el(
        "button",
        {
          type: "button",
          id: "btn-connect-caldav",
          class: caldavConnected ? "btn small-btn" : "btn primary small-btn",
          onclick: () => {
            caldavForm.hidden = !caldavForm.hidden;
            if (!caldavForm.hidden) caldavEmail.focus();
          },
        },
        caldavConnected ? "Add Apple ID" : "Connect iCloud",
      ),
      caldavConnected
        ? el("button", { type: "button", class: "btn ghost small-btn", onclick: () => disconnectOne(caldavMatches[0]) }, "Disconnect")
        : null,
    ),
    caldavForm,
  );

  const icsMatches = byKinds(["generic_ics_feed"]);
  const icsConnected = icsMatches.length > 0;
  const icsForm = el("div", { class: "connector-inline", hidden: true });
  const icsLabel = el("input", { type: "text", class: "input", placeholder: "Calendar name (optional)", autocomplete: "off" });
  const icsUrl = el("input", { type: "url", class: "input", placeholder: "https://... or webcal://... .ics URL", autocomplete: "off" });
  const icsBtn = el("button", { type: "button", class: "btn primary small-btn" }, "Verify & Connect");
  icsBtn.addEventListener("click", async () => {
    icsBtn.disabled = true;
    status.textContent = "Verifying ICS calendar feed…";
    try {
      await api("/api/accounts/connect/ics", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ label: icsLabel.value, url: icsUrl.value }),
      });
      icsLabel.value = "";
      icsUrl.value = "";
      icsForm.hidden = true;
      status.textContent = "ICS calendar feed connected.";
      loadAccounts();
    } catch (err) {
      status.textContent = err.message;
    } finally {
      icsBtn.disabled = false;
    }
  });
  icsForm.append(el("div", { class: "connector-inline-fields" }, icsLabel, icsUrl, icsBtn));
  const icsRow = el(
    "div",
    { class: "connector-row" },
    el(
      "div",
      { class: "connector-info" },
      el(
        "div",
        { class: "connector-head" },
        el("strong", {}, "ICS Calendar Feed"),
        connectorStatusBadge(
          icsConnected,
          icsConnected ? `Connected ✓ (${icsMatches.map((m) => m.label).join(", ")})` : "Not connected",
        ),
      ),
      el("span", { class: "muted small" }, "Read-only .ics / webcal feed for meeting titles"),
    ),
    el(
      "div",
      { class: "connector-actions" },
      el(
        "button",
        {
          type: "button",
          id: "btn-connect-ics",
          class: icsConnected ? "btn small-btn" : "btn primary small-btn",
          onclick: () => {
            icsForm.hidden = !icsForm.hidden;
            if (!icsForm.hidden) icsUrl.focus();
          },
        },
        icsConnected ? "Add Feed" : "Connect ICS",
      ),
      icsConnected
        ? el("button", { type: "button", class: "btn ghost small-btn", onclick: () => disconnectOne(icsMatches[0]) }, "Disconnect")
        : null,
    ),
    icsForm,
  );

  grid.replaceChildren(
    oauthRow("google", "Google", "Google Calendar + Google Drive notes upload", ["google_personal", "google_workspace"], "btn-connect-google", "Connect Google"),
    oauthRow("microsoft", "Microsoft 365", "Outlook Calendar meeting matching", ["microsoft365"], "btn-connect-microsoft", "Connect Microsoft"),
    oauthRow("zoom", "Zoom", "Zoom scheduled meetings & identity", ["zoom"], "btn-connect-zoom", "Connect Zoom"),
    caldavRow,
    icsRow,
  );
}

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
  const gridSig = JSON.stringify([items, latestSettingsView?.oauth_clients || null]);
  const grid = $("connectors-grid");
  if (grid && list.id === "accounts-list" && grid.dataset.sig !== gridSig) {
    grid.dataset.sig = gridSig;
    renderConnectorsGrid(items);
  }
  // Polled every few seconds: redraw only when something changed, so a half-done Remove or an
  // open menu is not reset.
  const sig = JSON.stringify(items);
  if (list.dataset.sig === sig) return;
  list.dataset.sig = sig;
  if (!items.length) {
    list.replaceChildren(el("li", { class: "muted" }, "No accounts connected yet. You can record without one; your notes then stay on this computer."));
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
    const google = a.kind === "google_personal" || a.kind === "google_workspace";
    const profile = el("select", { class: "input", "aria-label": `Meetings from ${a.email} are`,
      onchange: (e) => change({ profile: e.target.value }) },
      ...[["work", "Work account"], ["personal", "Personal account"]]
        .map(([v, t]) => el("option", { value: v, selected: a.profile === v }, t)));
    const remove = el("button", { type: "button", class: "btn ghost", onclick: async (e) => {
      const btn = e.currentTarget;
      if (!btn.dataset.armed) {
        btn.dataset.armed = "1";
        btn.textContent = "Click again to remove";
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
    // Signed in before VXScribe asked only for its own Drive files (`drive.file`): it works as it
    // is; reconnecting narrows access. Said as an optional tip, not a warning.
    const older = a.full_drive_access ? el("p", { class: "help tip" },
      "Optional: reconnect so VX Scribe can only see the files it creates. ",
      el("button", { type: "button", class: "btn ghost small-btn", onclick: () => connectAccount("google", note || status) }, "Reconnect")) : null;
    return el("li", { class: "account" },
      el("div", { class: "account-head" }, el("strong", {}, a.email), " ",
        el("span", { class: "muted small" }, KIND_TEXT[a.kind] || a.kind)), older,
      el("div", { class: "account-controls" },
        toggle("calendar_enabled", "Use my calendar"),
        google ? toggle("drive_enabled", "Save notes to Drive") : null,
        profile, remove, status));
  }));
}

// Plain text plus the admin's approval link (built by the server for Microsoft's own host).
function showAdminLink(status, text, link) {
  status.replaceChildren(text, " ");
  if (link?.startsWith("https://login.microsoftonline.com/")) {
    status.append(el("a", { href: link, target: "_blank", rel: "noopener" }, "Link for your admin"));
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
const CONSENT_HOSTS = ["accounts.google.com", "login.microsoftonline.com", "zoom.us"];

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
        ? "Finish signing in in the new tab, then come back here. If Microsoft says your organisation's admin must approve VX Scribe, send them this link."
        : "Finish signing in in the new tab, then come back here.", admin_link);
    } else {
      showWaiting(status, "Your browser blocked the sign-in window:");
      status.firstChild.after(" ", el("a", { href: auth_url, target: "_blank", rel: "noopener" }, "open the sign-in page"));
    }
  } catch (err) {
    status.textContent = err.message;
  }
}

// Static connector buttons are rendered dynamically in #connectors-grid.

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
    btn.textContent = "Tap again to unpair (recordings not sent yet stay on this phone)";
    return;
  }
  try {
    await api("/api/devices/self", { method: "DELETE" });
    tokenStore.set("");
    try { localStorage.removeItem(OWNER_KEY); } catch {}
    $("device-status").textContent = "Unpaired. To connect again, scan the code shown on your computer.";
    btn.hidden = true;
  } catch (err) {
    $("device-status").textContent = err.message;
  }
});

const STATE_TEXT = { recording: "Recording", queued: "Waiting to upload", done: "Sent to your computer", failed: "Not sent" };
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
  if (active) live.textContent = `${active.kind === "think" ? "Thinking out loud" : "Recording"} · ${clock(active.seconds)} · kept on this phone as it goes${active.liveWords ? ` · ${active.liveWords}` : ""}`;
  if (!recorder.supported()) {
    $("here-status").textContent = window.isSecureContext
      ? "This browser cannot record audio."
      : "To record, open VX Scribe from the link on your computer's pairing code (browsers only allow the microphone on secure addresses).";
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
          li.append(el("button", { class: "btn", type: "button", onclick: () => recorder.retry(r.id).then(renderHere) }, "Send now"));
          li.append(el("button", { class: "btn", type: "button", onclick: () => recorder.download(r.id) }, "Save file"));
        }
        if (r.state === "done" || r.state === "failed") {
          li.append(el("button", { class: "btn ghost", type: "button", onclick: () => recorder.remove(r.id).then(renderHere) }, "Remove"));
        }
        return li;
      })
    : [row("Nothing recorded on this phone yet.", "muted")]));
}

async function startHere(kind) {
  $("here-status").textContent = "";
  try {
    await recorder.start(kind);
  } catch (err) {
    $("here-status").textContent = err.name === "NotAllowedError"
      ? "VX Scribe isn't allowed to use the microphone. Tap the lock icon next to the address, allow the microphone, then try again."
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
    if (rec) $("here-status").textContent = `Saved on this device: ${rec.title}. It goes to your computer as soon as it can reach it.`;
    renderHere();
  });
  recorder.onChange(() => { renderHere(); loadMeetings(); });
  setInterval(() => recorder.active() && renderHere(), 1000);
  setInterval(() => {
    if (recorder.active()) $("here-level-bar").style.width = `${Math.round(recorder.level() * 100)}%`;
  }, 100);
  const shared = new URLSearchParams(location.search).get("shared");
  if (shared) {
    $("here-status").textContent = `${shared} shared file${shared === "1" ? "" : "s"} added. ${shared === "1" ? "It goes" : "They go"} to your computer as soon as it can reach it.`;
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
  recording: "Recording", captured: "Waiting to transcribe", transcribing: "Transcribing",
  summarizing: "Writing notes", publishing: "Saving to Drive", completed: "Done", failed: "Didn't finish",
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
    ? `Transcript ready · notes need a ${waitingForKey(m)} key (add it in Settings)`
    : `Needs a ${waitingForKey(m)} key (add it in Settings)`)
  : localOnly(m) ? "Done · on this computer only" : STATUS_TEXT[m.status] || m.status);
// The same words the transcript header uses (vx-providers transcript_doc.rs source_label).
const sourceText = (s = "") => s === "chrome-extension:think" ? "Think out loud in Chrome"
  : s === "desktop:think" ? "Think out loud on this computer" : s === "think:upload" ? "Uploaded Think out loud recording"
  : s.startsWith("think:") ? "Think out loud on your phone" : s === "chrome-extension:meeting" ? "Recorded in Chrome (a tab and your microphone)"
  : s === "chrome-extension:dictation" ? "Dictation in Chrome" : s === "desktop" ? "Recorded on this computer"
  : s === "upload" ? "Uploaded recording" : s.startsWith("android") || s.startsWith("phone:") ? "Recorded on your phone" : s;
const clock = (sec) => {
  const s = Math.max(0, Math.round(sec || 0));
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = String(s % 60).padStart(2, "0");
  return h ? `${h}:${String(m).padStart(2, "0")}:${r}` : `${m}:${r}`;
};
// The daemon names each raw speaker id the way the transcript export does (speaker_labels).
let speakerLabels = {};
const speakerOf = (seg) => speakerLabels[seg.speaker_id] || seg.speaker_name || seg.speaker_id || "Unknown";

// Markdown from the notes step, shown as headings, bullets and paragraphs via textContent only.
// Notes written before the notes step was cleaned up: "TL;DR" reads "Summary", the machine
// "Meeting Metadata" section is dropped, and raw speaker ids read as the transcript shows them.
function cleanNotes(md) {
  if (!md) return md;
  let out = md.replace(/^##[ \t]*TL;DR[ \t]*$/m, "## Summary").replace(/\n## Meeting Metadata\n[\s\S]*?(?=\n## |$)/, "\n");
  for (const [raw, shown] of Object.entries(speakerLabels)) {
    // Only machine-looking ids ("speaker_1", "Channel 1 Speaker 0"); "Speaker 2" may already be a label.
    if (!/^(?:speaker|spk)[_-]|^channel\s/i.test(raw)) continue;
    out = out.replace(new RegExp(raw.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "g"), shown);
  }
  return out.trimEnd() + "\n";
}

function renderNotes(md) {
  md = cleanNotes(md);
  const box = $("meeting-summary");
  if (!md) return box.replaceChildren(Object.assign(document.createElement("p"), { className: "muted", textContent: "No notes yet. They appear here once the transcript is done." }));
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
      li.textContent = bullet[1].replace(/^\[ \]\s*/, "☐ ").replace(/^\[x\]\s*/i, "☑ ").replace(/\*\*/g, "").replace(/(^|\s)_([^_]+)_(?=\s|$)/g, "$1$2");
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
    $("meeting-title").textContent = `Couldn't open this meeting: ${err.message}`;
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
    ["Calendar", m.calendar_event_id ? "Linked to a calendar event" : "Not on your calendar"],
    ["Drive", m.drive_folder_url ? "Saved to Drive" : m.target_account_id ? "Not saved to Drive yet" : "Not connected"],
    ["Source", sourceText(m.source)],
  ];
  $("meeting-facts").replaceChildren(...facts.flatMap(([k, v]) => {
    const dt = document.createElement("dt"), dd = document.createElement("dd");
    dt.textContent = k;
    dd.textContent = v;
    return [dt, dd];
  }));
  const noGoogle = !offline && localOnly(m) && /no Google account is connected/.test(m.error_message || "");
  const problem = offline ? offlineNote(offline)
    : noGoogle ? "Saved on this computer. Connect Google to also save it to Drive." : m.error_message;
  $("meeting-error").hidden = !problem;
  // A real failure reads as one; "kept on this computer" or "waiting for a key" is just information.
  $("meeting-error").className = `note ${m.status === "failed" || halfDeleted(m) ? "bad" : offline ? "" : "warn"}`;
  $("meeting-error").textContent = problem || "";
  if (noGoogle && !isDevice && !android) {
    $("meeting-error").append(" ", el("button", { type: "button", class: "btn small-btn",
      onclick: () => connectAccount("google", $("meeting-retry-status")) }, "Connect Google"));
  }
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
  $("meeting-retry").textContent = noWriteUp ? "Write the notes now" : localOnly(m) ? "Upload to Drive" : "Try again";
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
        .map(([name, c]) => row(`${name} · talked for ${clock(c.sec)} (${c.lines} line${c.lines === 1 ? "" : "s"})`))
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
  $("meeting-retry-status").textContent = "Starting…";
  try {
    await api(`/api/meetings/${encodeURIComponent(btn.dataset.id)}/retry`, { method: "POST" });
    $("meeting-retry-status").textContent = "Started. This page updates as it goes.";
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
    if (!hit) return (status.textContent = `Couldn't download the transcript: ${err.message}`);
    text = hit.value;
  }
  if (copy) {
    try {
      await navigator.clipboard.writeText(text);
      status.textContent = "Transcript copied to the clipboard.";
    } catch (err) {
      status.textContent = `Couldn't copy (${err.message}). Use Download transcript instead.`;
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
  speakerLabels = m.speaker_labels || speakerLabels;
  saveFile(`${fileStem(m)} notes.md`, cleanNotes(m.summary_md || ""), "text/markdown");
  $("meeting-retry-status").textContent = `Saved ${fileStem(m)} notes.md`;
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
      note.textContent = "There's also a copy in Google Drive. It stays there unless you tick the box.";
      choice.hidden = false;
    } else if (copy.exists) {
      note.textContent = `There's also a copy in Google Drive, and it stays there. ${copy.why || ""}`;
    } else {
      note.textContent = copy.why || "There is no copy of this meeting in Google Drive.";
    }
  } catch (err) {
    note.textContent = `Couldn't check Google Drive (${err.message}). Any copy there stays.`;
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
    $("library-status").textContent = `Moved “${title}” to this computer's trash.${drive}`;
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
syncDesktopSettings();
// Recordings also start and stop from the tray, the extension and auto-detection.
setInterval(() => {
  loadHealth();
  syncDesktopSettings();
}, 3000);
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
  status.textContent = `Uploading ${file.name}…`;
  try {
    const meeting = await api("/api/upload", { method: "POST", body });
    status.textContent = `Uploaded “${meeting.title}”.`;
    status.dataset.meeting = meeting.id;
    loadMeetings();
  } catch (err) {
    status.textContent = err.message;
  }
  input.value = "";
});

connectMeters();
