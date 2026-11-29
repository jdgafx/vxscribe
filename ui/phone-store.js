// Recordings made in this browser (the phone web app), kept in IndexedDB until the desktop has
// them: every second of audio is a chunk written as it is recorded, so closing the app, a crash
// or a dead battery loses at most the last second. Shared by the page (recorder.js) and the
// service worker (files shared from other apps), so it is a classic script on `self`.
//
//   recs    { id, kind: "record" | "think", title, startedAt, endedAt, mime, ext, state, bytes,
//             chunks, error, meetingId, note }
//           state: "recording" -> "queued" -> "done" (uploaded; audio deleted), or "failed"
//   chunks  { rec, seq, blob }   key [rec, seq]
//   cache   { key, value, at }   the last library and meetings seen, for reading offline
(function (root) {
  const DB_NAME = "vxscribe-phone";
  let opening = null;

  function open() {
    if (opening) return opening;
    opening = new Promise((resolve, reject) => {
      const req = indexedDB.open(DB_NAME, 1);
      req.onupgradeneeded = () => {
        const db = req.result;
        if (!db.objectStoreNames.contains("recs")) db.createObjectStore("recs", { keyPath: "id" });
        if (!db.objectStoreNames.contains("chunks")) db.createObjectStore("chunks", { keyPath: ["rec", "seq"] });
        if (!db.objectStoreNames.contains("cache")) db.createObjectStore("cache", { keyPath: "key" });
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => {
        opening = null;
        reject(req.error);
      };
    });
    return opening;
  }

  function done(tx) {
    return new Promise((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onerror = () => reject(tx.error);
      tx.onabort = () => reject(tx.error || new Error("storage transaction aborted"));
    });
  }

  function request(req) {
    return new Promise((resolve, reject) => {
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error);
    });
  }

  async function putRec(rec) {
    const db = await open();
    const tx = db.transaction("recs", "readwrite");
    tx.objectStore("recs").put(rec);
    await done(tx);
    return rec;
  }

  async function getRec(id) {
    const db = await open();
    return request(db.transaction("recs").objectStore("recs").get(id));
  }

  async function listRecs() {
    const db = await open();
    const all = await request(db.transaction("recs").objectStore("recs").getAll());
    return all.sort((a, b) => (b.startedAt || "").localeCompare(a.startedAt || ""));
  }

  async function updateRec(id, patch) {
    const db = await open();
    const tx = db.transaction("recs", "readwrite");
    const store = tx.objectStore("recs");
    const rec = await request(store.get(id));
    if (!rec) throw new Error(`no recording ${id}`);
    Object.assign(rec, patch);
    store.put(rec);
    await done(tx);
    return rec;
  }

  /** One chunk of audio, and the recording's size and chunk count, in one transaction. */
  async function addChunk(id, seq, blob) {
    const db = await open();
    const tx = db.transaction(["recs", "chunks"], "readwrite");
    tx.objectStore("chunks").put({ rec: id, seq, blob });
    const recs = tx.objectStore("recs");
    const rec = await request(recs.get(id));
    if (rec) {
      rec.bytes = (rec.bytes || 0) + blob.size;
      rec.chunks = Math.max(rec.chunks || 0, seq + 1);
      rec.lastChunkAt = new Date().toISOString();
      recs.put(rec);
    }
    await done(tx);
  }

  async function audioOf(id) {
    const db = await open();
    const rec = await getRec(id);
    const range = IDBKeyRange.bound([id, 0], [id, Number.MAX_SAFE_INTEGER]);
    const chunks = await request(db.transaction("chunks").objectStore("chunks").getAll(range));
    chunks.sort((a, b) => a.seq - b.seq);
    return new Blob(chunks.map((c) => c.blob), { type: rec?.mime || "application/octet-stream" });
  }

  async function dropAudio(id) {
    const db = await open();
    const tx = db.transaction("chunks", "readwrite");
    tx.objectStore("chunks").delete(IDBKeyRange.bound([id, 0], [id, Number.MAX_SAFE_INTEGER]));
    await done(tx);
  }

  async function removeRec(id) {
    await dropAudio(id);
    const db = await open();
    const tx = db.transaction("recs", "readwrite");
    tx.objectStore("recs").delete(id);
    await done(tx);
  }

  async function cachePut(key, value) {
    const db = await open();
    const tx = db.transaction("cache", "readwrite");
    tx.objectStore("cache").put({ key, value, at: new Date().toISOString() });
    await done(tx);
  }

  async function cacheGet(key) {
    const db = await open();
    return request(db.transaction("cache").objectStore("cache").get(key));
  }

  const EXT_OF = { webm: "webm", ogg: "ogg", mp4: "m4a", mpeg: "mp3", "x-m4a": "m4a", wav: "wav", "x-wav": "wav", flac: "flac", opus: "opus" };
  function extFor(mime, name) {
    const fromName = /\.([a-z0-9]{2,5})$/i.exec(name || "")?.[1]?.toLowerCase();
    if (fromName) return fromName;
    const sub = /^[a-z]+\/([a-z0-9.+-]+)/i.exec(mime || "")?.[1]?.toLowerCase();
    return EXT_OF[sub] || "webm";
  }

  /** A file shared from another app (voice memo, call recording): queued like a recording. */
  async function addSharedFile(file, kind) {
    const id = crypto.randomUUID();
    const now = new Date().toISOString();
    const title = (file.name || "Shared recording").replace(/\.[a-z0-9]{2,5}$/i, "") || "Shared recording";
    await putRec({
      id,
      kind: kind || "record",
      title,
      startedAt: file.lastModified ? new Date(file.lastModified).toISOString() : now,
      endedAt: file.lastModified ? new Date(file.lastModified).toISOString() : now,
      mime: file.type || "application/octet-stream",
      ext: extFor(file.type, file.name),
      state: "queued",
      shared: true,
      bytes: 0,
      chunks: 0,
    });
    await addChunk(id, 0, file);
    return id;
  }

  root.VxStore = { open, putRec, getRec, listRecs, updateRec, addChunk, audioOf, dropAudio, removeRec, cachePut, cacheGet, extFor, addSharedFile };
})(self);
