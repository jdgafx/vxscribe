// Same UI runs in the desktop browser (trusted over loopback) and inside the Android APK,
// whose WebView exposes the paired device token via the `VxAndroid` JS bridge.
const android = window.VxAndroid;
const token = android?.token?.() || null;
const $ = (id) => document.getElementById(id);

async function api(path, options = {}) {
  const headers = { ...(options.headers || {}) };
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetch(path, { ...options, headers });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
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
    badge.textContent = data.deepgram_key_ready ? "Ready · Deepgram OK" : "Ready · Set API Key";
    setRecording(data.recording_active);
  } catch (err) {
    badge.textContent = token || location.hostname.match(/^(127\.|localhost$|\[::1\]$)/)
      ? `Offline · ${err.message}`
      : "Not paired · scan the desktop QR in the app";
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

$("btn-refresh-models").addEventListener("click", async () => {
  const out = $("models-output");
  out.textContent = "Refreshing live model catalogs…";
  try {
    out.textContent = JSON.stringify(await api("/api/models/refresh", { method: "POST" }), null, 2);
  } catch (err) {
    out.textContent = err.message;
  }
});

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

for (const id of ["btn-connect-google", "btn-connect-microsoft"]) {
  $(id).addEventListener("click", async (event) => {
    const status = $("accounts-status");
    // Open the tab inside the click so popup blockers allow it; point it at consent below.
    const tab = window.open("about:blank", "_blank");
    status.textContent = "Starting sign-in…";
    try {
      const { auth_url } = await api("/api/accounts/connect", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider: event.currentTarget.dataset.provider }),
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
  });
}

if (android) {
  // A phone cannot mint pairing codes or sign in cloud accounts; it records natively instead.
  $("pairing-panel").hidden = true;
  $("accounts-panel").hidden = true;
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
