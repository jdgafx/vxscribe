// Network-first: the daemon ships the UI inside its binary, so a fresh copy is always
// preferred; the cache keeps the whole app usable when the desktop is unreachable (recording
// works offline; recordings wait in IndexedDB, see phone-store.js).
importScripts("/phone-store.js");
const CACHE_NAME = "vxscribe-shell-v12";
const SHELL_ASSETS = [
  "/", "/vx-theme.css", "/styles.css", "/app.js", "/settings.js", "/model-options.js", "/phone-store.js", "/recorder.js", "/live.js", "/live-tap.js",
  "/live-worklet.js", "/manifest.webmanifest",
  "/icon.svg", "/icon-192.png", "/icon-512.png", "/icon-maskable-512.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE_NAME).then((cache) => cache.addAll(SHELL_ASSETS)));
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE_NAME).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

// Android share sheet: a voice memo or call recording shared to VX Scribe is kept on the device
// (like a recording made here) and uploads with the rest when the desktop can be reached.
async function receiveShare(request) {
  let added = 0;
  try {
    const form = await request.formData();
    for (const file of form.getAll("audio")) {
      if (file && typeof file === "object" && file.size) {
        await self.VxStore.addSharedFile(file);
        added += 1;
      }
    }
  } catch (err) {
    return Response.redirect(`/?shared=0&share_error=${encodeURIComponent(err.message)}`, 303);
  }
  return Response.redirect(`/?shared=${added}`, 303);
}

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (event.request.method === "POST" && url.pathname === "/share-target") {
    event.respondWith(receiveShare(event.request));
    return;
  }
  if (event.request.method !== "GET" || url.pathname.startsWith("/api/") ||
      url.pathname.startsWith("/ws/") || url.pathname.startsWith("/download/")) {
    return;
  }
  event.respondWith(
    fetch(event.request)
      .then((res) => {
        const copy = res.clone();
        if (res.ok) caches.open(CACHE_NAME).then((cache) => cache.put(event.request, copy));
        return res;
      })
      .catch(() => caches.match(event.request, { ignoreSearch: true }).then((hit) => hit || caches.match("/")))
  );
});
