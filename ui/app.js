async function loadHealth() {
  const badge = document.getElementById("status-badge");
  try {
    const res = await fetch("/api/health");
    const data = await res.json();
    badge.textContent = data.deepgram_key_ready
      ? `Ready · Deepgram OK`
      : `Ready · Set API Key`;
  } catch (err) {
    badge.textContent = "Offline";
  }
}

async function loadMeetings() {
  const list = document.getElementById("meetings-list");
  try {
    const res = await fetch("/api/meetings");
    const items = await res.json();
    list.innerHTML = items.length
      ? items.map((m) => `<li><strong>${m.title}</strong> · ${m.status}</li>`).join("")
      : `<li class="muted">No meetings recorded yet.</li>`;
  } catch {
    list.innerHTML = `<li class="muted">Unable to load meetings.</li>`;
  }
}

document.getElementById("btn-refresh-models")?.addEventListener("click", async () => {
  const out = document.getElementById("models-output");
  out.textContent = "Refreshing live model catalogs…";
  const res = await fetch("/api/models/refresh", { method: "POST" });
  out.textContent = JSON.stringify(await res.json(), null, 2);
});

document.getElementById("btn-pair-qr")?.addEventListener("click", async () => {
  const box = document.getElementById("qr-container");
  const res = await fetch("/api/pairing/qr", { method: "POST" });
  const data = await res.json();
  box.innerHTML = data.qr_svg || `<pre>${JSON.stringify(data, null, 2)}</pre>`;
});

if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").catch(() => {});
}

loadHealth();
loadMeetings();
