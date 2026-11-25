// Same UI runs in the desktop browser and inside the Android APK, whose WebView exposes the
// paired device token via the `VxAndroid` JS bridge. The desktop owner token arrives once in
// the URL fragment (from the tray / `vxscribe open`), is kept in this origin's storage, and is
// stripped from the address bar.
const android = window.VxAndroid;
const OWNER_KEY = "vx-owner-token";
const store = {
  get: () => { try { return localStorage.getItem(OWNER_KEY); } catch { return null; } },
  set: (v) => { try { localStorage.setItem(OWNER_KEY, v); } catch {} },
};
const hashParams = new URLSearchParams(location.hash.slice(1));
const fromHash = hashParams.get("token");
if (fromHash) {
  store.set(fromHash);
  hashParams.delete("token");
  const rest = hashParams.toString();
  history.replaceState(null, "", location.pathname + location.search + (rest ? `#${rest}` : ""));
}
const token = android?.token?.() || fromHash || store.get();
const $ = (id) => document.getElementById(id);
const onLoopback = /^(127\.|localhost$|\[::1\]$)/.test(location.hostname);

async function api(path, options = {}) {
  const headers = { ...(options.headers || {}) };
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetch(path, { ...options, headers });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw Object.assign(new Error(data.error || `HTTP ${res.status}`), { status: res.status });
  return data;
}

function setRecording(active) {
  $("btn-record").disabled = active;
  $("btn-stop").disabled = !active;
}

async function loadHealth() {
  const badge = $("status-badge");
  try {
    const data = await api("/api/health");
    badge.textContent = (data.stt_key_ready ?? data.deepgram_key_ready) ? "Ready" : "Set up a speech-to-text key";
    setRecording(data.recording_active);
  } catch (err) {
    if (android || !onLoopback) badge.textContent = token ? `Offline · ${err.message}` : "Not paired · scan the desktop QR in the app";
    else if (err.status === 401) badge.textContent = "Locked · open VXScribe from its tray icon or run `vxscribe open`";
    else badge.textContent = `Offline · ${err.message}`;
  }
}

async function loadMeetings() {
  const list = $("meetings-list");
  const row = (text, cls) => {
    const li = document.createElement("li");
    if (cls) li.className = cls;
    li.textContent = text;
    return li;
  };
  try {
    const items = await api("/api/meetings");
    // textContent only: titles come from filenames, calendars and LLMs (untrusted).
    list.replaceChildren(
      ...(items.length
        ? items.map((m) => {
            const li = row(` · ${m.status}`);
            const title = document.createElement("strong");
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

async function recordAction(path) {
  const status = $("recorder-status");
  status.textContent = "…";
  try {
    const data = await api(path, { method: "POST" });
    status.textContent = data.session_id ? `Recording ${data.session_id}` : `Saved: ${data.title}`;
  } catch (err) {
    status.textContent = err.message;
  }
  await loadHealth();
  await loadMeetings();
}

function connectMeters() {
  const proto = location.protocol === "https:" ? "wss" : "ws";
  const query = token ? `?token=${encodeURIComponent(token)}` : "";
  const ws = new WebSocket(`${proto}://${location.host}/ws/levels${query}`);
  ws.onmessage = (event) => {
    const lv = JSON.parse(event.data);
    $("meter-left").value = lv.left_mic_peak;
    $("meter-right").value = lv.right_monitor_peak;
  };
  ws.onclose = () => setTimeout(connectMeters, 3000);
}

$("btn-record").addEventListener("click", () => recordAction("/api/record/start"));
$("btn-stop").addEventListener("click", () => recordAction("/api/record/stop"));

$("btn-pair-qr").addEventListener("click", async () => {
  const box = $("qr-container");
  try {
    const data = await api("/api/pairing/qr", { method: "POST" });
    // qr_svg is generated server-side by the qrcode crate from our own pairing URI.
    box.innerHTML = data.qr_svg;
  } catch (err) {
    box.textContent = err.message;
  }
});

async function loadAccounts() {
  const list = $("accounts-list");
  try {
    const items = await api("/api/accounts");
    list.replaceChildren(
      ...items.map((a) => {
        const li = document.createElement("li");
        li.textContent = `${a.email} · ${a.kind} · ${a.profile}`;
        return li;
      })
    );
  } catch (err) {
    list.replaceChildren();
  }
}

// Consent pages we are willing to open; anything else from the API is shown, not followed.
const CONSENT_HOSTS = ["accounts.google.com", "login.microsoftonline.com"];

// Shared with the setup wizard (settings.js).
async function connectAccount(provider, status) {
  // Open the tab inside the click so popup blockers allow it; point it at consent below.
  const tab = window.open("about:blank", "_blank");
  status.textContent = "Starting sign-in…";
  try {
    const { auth_url } = await api("/api/accounts/connect", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ provider }),
    });
    if (!CONSENT_HOSTS.includes(new URL(auth_url).hostname)) throw new Error("unexpected sign-in URL");
    if (tab) {
      tab.opener = null;
      tab.location.href = auth_url;
      status.textContent = "Finish signing in in the new tab, then come back here.";
    } else {
      status.replaceChildren("Popup blocked: ");
      const link = document.createElement("a");
      link.href = auth_url;
      link.target = "_blank";
      link.rel = "noopener";
      link.textContent = "open the sign-in page";
      status.append(link);
    }
  } catch (err) {
    tab?.close();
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
  $("btn-phone-stop").addEventListener("click", () => android.stopRecording());
}

if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").catch(() => {});
}

loadHealth();
loadMeetings();
if (!android) {
  loadAccounts();
  setInterval(loadAccounts, 5000);
}
connectMeters();
