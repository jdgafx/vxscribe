// Record in this browser (the phone web app, or any browser not on the desktop itself), keep
// every second on the device (phone-store.js), and upload to the desktop when it can be reached.
//   - Record: the microphone; Think out loud: the microphone, written up as ideas, decisions,
//     to-dos and coding tasks. Both run as long as needed; the screen is kept on meanwhile.
//   - Offline or desktop unreachable: recordings wait on the phone and upload when it is back
//     (on reconnect, on app start, and every 30 s), with the same idempotency key every time, so
//     a retry after a lost answer never makes a second meeting.
//   - App closed, crashed or restarted mid-recording: what was recorded is kept and uploaded.
//   - Live words: while the desktop can be reached, the microphone is also streamed to it in real
//     time (live-tap.js), so this phone and the dashboard show the words as they are spoken. That
//     stream never replaces or delays the recording kept here.
(function (root) {
  const S = root.VxStore;
  const PREFERRED = ["audio/webm;codecs=opus", "audio/ogg;codecs=opus", "audio/mp4", "audio/webm"];
  let live = null; // { rec, recorder, stream, seq, wakeLock, started }
  let syncing = null;
  const listeners = new Set();
  const emit = () => listeners.forEach((fn) => { try { fn(); } catch {} });

  function pickMime() {
    if (!root.MediaRecorder) return null;
    return PREFERRED.find((m) => MediaRecorder.isTypeSupported(m)) || "";
  }

  async function keepAwake() {
    try {
      if (live && navigator.wakeLock && document.visibilityState === "visible") live.wakeLock = await navigator.wakeLock.request("screen");
    } catch {}
  }
  // The browser drops the wake lock when the app is hidden; take it again when it is back.
  document.addEventListener("visibilitychange", () => { if (live) keepAwake(); });

  async function start(kind) {
    if (live) throw new Error("Already recording. Stop it first.");
    if (!navigator.mediaDevices?.getUserMedia) {
      throw new Error(root.isSecureContext ? "This browser cannot record audio." : "To record, open VX Scribe from the link on your computer's pairing code (browsers only allow the microphone on secure addresses).");
    }
    const mime = pickMime();
    if (mime === null) throw new Error("This browser cannot record audio (no MediaRecorder).");
    const stream = await navigator.mediaDevices.getUserMedia({ audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true } });
    let recorder;
    try {
      recorder = new MediaRecorder(stream, mime ? { mimeType: mime, audioBitsPerSecond: 48000 } : {});
    } catch (err) {
      stream.getTracks().forEach((t) => t.stop());
      throw err;
    }
    const now = new Date();
    const type = recorder.mimeType || mime || "audio/webm";
    const label = kind === "think" ? "Think out loud" : "Phone recording";
    const rec = await S.putRec({
      id: crypto.randomUUID(),
      kind,
      title: `${label} ${now.toLocaleString([], { dateStyle: "medium", timeStyle: "short" })}`,
      startedAt: now.toISOString(),
      endedAt: null,
      mime: type,
      ext: S.extFor(type),
      state: "recording",
      bytes: 0,
      chunks: 0,
    });
    live = { rec, recorder, stream, seq: 0, started: Date.now(), writes: Promise.resolve(), tap: null, liveWords: null };
    recorder.ondataavailable = (e) => {
      if (!e.data || !e.data.size || !live) return;
      const seq = live.seq++;
      // Writes are chained so chunks land in order even when one write is slow.
      live.writes = live.writes.then(() => S.addChunk(rec.id, seq, e.data)).catch((err) => console.error("chunk not saved", err));
      emit();
    };
    recorder.onerror = (e) => console.error("recorder error", e.error);
    // A track that ends by itself (mic taken by a call, permission revoked): save what we have.
    stream.getAudioTracks().forEach((t) => (t.onended = () => live && stop()));
    recorder.start(1000);
    live.meter = levelMeter(stream);
    await keepAwake();
    const mine = live;
    root.VxLiveTap?.start({
      stream, kind, title: rec.title, startedAt: rec.startedAt, token: root.vxToken,
      onState: ({ live: on, note }) => {
        if (live !== mine) return;
        mine.liveWords = on ? "Live words on" : note;
        emit();
      },
    }).then((tap) => {
      if (live === mine) mine.tap = tap;
      else tap?.stop();
    });
    emit();
    return rec;
  }

  // The microphone level for the meter (0..1), from the same stream; closed with the recording.
  function levelMeter(stream) {
    try {
      const ctx = new AudioContext();
      const analyser = ctx.createAnalyser();
      analyser.fftSize = 1024;
      ctx.createMediaStreamSource(stream).connect(analyser);
      const buf = new Float32Array(analyser.fftSize);
      return {
        level() {
          analyser.getFloatTimeDomainData(buf);
          let sum = 0;
          for (const v of buf) sum += v * v;
          return Math.min(1, Math.sqrt(Math.sqrt(sum / buf.length)) * 1.6);
        },
        close: () => ctx.close().catch(() => {}),
      };
    } catch {
      return null;
    }
  }

  async function stop() {
    if (!live) return null;
    live.meter?.close();
    const { rec, recorder, stream, tap } = live;
    // Live words first (they need the microphone a moment longer for the last 100 ms), never waiting long.
    if (tap) await Promise.race([tap.stop().catch(() => {}), new Promise((r) => setTimeout(r, 800))]);
    const stopped = new Promise((r) => { recorder.onstop = r; });
    try { if (recorder.state !== "inactive") recorder.stop(); } catch {}
    await Promise.race([stopped, new Promise((r) => setTimeout(r, 3000))]);
    stream.getTracks().forEach((t) => t.stop());
    await live.writes;
    try { await live.wakeLock?.release(); } catch {}
    live = null;
    const done = await S.updateRec(rec.id, { state: "queued", endedAt: new Date().toISOString() });
    emit();
    sync();
    return done;
  }

  /** At app start: a recording left "recording" by a closed or crashed app is kept and queued. */
  async function recover() {
    for (const rec of await S.listRecs()) {
      if (rec.state === "recording" && rec.id !== live?.rec.id) {
        await S.updateRec(rec.id, {
          state: rec.chunks ? "queued" : "failed",
          endedAt: rec.lastChunkAt || rec.startedAt,
          note: "The app closed while recording; everything up to then was kept.",
          error: rec.chunks ? null : "Nothing was recorded before the app closed.",
        });
      }
    }
    emit();
  }

  async function uploadOne(rec, api) {
    const blob = await S.audioOf(rec.id);
    if (!blob.size) {
      await S.updateRec(rec.id, { state: "failed", error: "No audio was saved for this recording." });
      return;
    }
    const body = new FormData();
    const safe = rec.title.replace(/[\\/:*?"<>|]+/g, "-").slice(0, 100);
    body.append("file", blob, `${safe}.${rec.ext}`);
    const headers = { "Idempotency-Key": `pwa:${rec.id}` };
    if (rec.kind === "think") headers["X-VX-Kind"] = "think";
    const start = Date.parse(rec.startedAt), end = Date.parse(rec.endedAt || rec.startedAt);
    if (start && end) Object.assign(headers, { "X-Recording-Start": String(start), "X-Recording-End": String(end) });
    try {
      const meeting = await api("/api/upload", { method: "POST", body, headers });
      await S.updateRec(rec.id, { state: "done", meetingId: meeting.id, error: null, uploadedAt: new Date().toISOString() });
      await S.dropAudio(rec.id);
    } catch (err) {
      // No answer (offline, desktop asleep): try again later. 409: the same upload is still
      // being received. Any other refusal is final and shown; the audio stays on the phone.
      if (!err.status || err.status === 409 || err.status >= 500) {
        await S.updateRec(rec.id, { error: `Waiting to upload: ${err.status ? err.message : "can't reach your computer"}` });
      } else {
        await S.updateRec(rec.id, { state: "failed", error: err.message });
      }
    }
  }

  /** Upload every queued recording, oldest first. */
  function sync(api = root.vxApi) {
    if (syncing) return syncing;
    syncing = (async () => {
      try {
        const queued = (await S.listRecs()).filter((r) => r.state === "queued").reverse();
        for (const rec of queued) {
          await uploadOne(rec, api);
          emit();
        }
      } finally {
        syncing = null;
        emit();
      }
    })();
    return syncing;
  }

  async function retry(id) {
    await S.updateRec(id, { state: "queued", error: null });
    return sync();
  }

  /** Save one recording's audio from the phone as a file (e.g. before deleting it). */
  async function download(id) {
    const rec = await S.getRec(id);
    const blob = await S.audioOf(id);
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = `${rec.title}.${rec.ext}`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 10000);
  }

  root.addEventListener("online", () => sync());
  setInterval(() => sync(), 30000);

  root.VxRecorder = {
    start,
    stop,
    recover,
    sync,
    retry,
    download,
    list: () => S.listRecs(),
    remove: (id) => S.removeRec(id),
    active: () => live && { ...live.rec, seconds: (Date.now() - live.started) / 1000, chunks: live.seq, liveWords: live.liveWords },
    level: () => (live?.meter ? live.meter.level() : 0),
    supported: () => Boolean(root.isSecureContext && navigator.mediaDevices?.getUserMedia && root.MediaRecorder),
    onChange: (fn) => listeners.add(fn),
  };
})(self);
