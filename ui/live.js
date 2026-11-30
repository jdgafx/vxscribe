// Live transcript of every recording running now, on the desktop dashboard and the phone app.
// The daemon's /ws/live/watch sends a snapshot (each running session with its finals so far, the
// current interim words and `final_seq`), then every session's events tagged with session_id:
//   - interim words (`final: false`) replace that channel's previous interim words, shown greyed;
//   - final words (`final: true`, numbered `seq`) are kept, and the channel's interim cleared;
//   - a final numbered at or below what the view already has is dropped, so after a reconnect
//     (which starts with a fresh snapshot that replaces the view) no line is shown twice.
// Labels come from the daemon: Settings › Your name for the microphone, "Remote n" for the
// meeting tab's voices, "Speaker n" for a one-channel recording.
(function (root) {
  const MERGE_GAP_SEC = 2.0;
  const KEEP_ENDED_MS = 10 * 60 * 1000;

  function stamp(sec) {
    const t = Math.max(0, Math.floor(sec || 0));
    const h = Math.floor(t / 3600), m = Math.floor(t / 60) % 60, s = t % 60;
    const two = (n) => String(n).padStart(2, "0");
    return h > 0 ? `${two(h)}:${two(m)}:${two(s)}` : `${two(m)}:${two(s)}`;
  }

  /** One session's words: finals plus the latest interim per channel. */
  class LiveTranscript {
    constructor(snap) {
      this.finals = [];
      this.interim = new Map();
      this.finalSeq = 0;
      if (snap) this.reset(snap);
    }

    reset(snap) {
      this.finals = (snap.finals || []).filter((p) => p.text && p.text.trim());
      this.interim = new Map(Object.entries(snap.interim || {}).map(([ch, pieces]) => [Number(ch), pieces]));
      this.finalSeq = snap.final_seq || 0;
    }

    /** Returns true when the view changed. */
    apply(msg) {
      if (msg.type !== "transcript") return false;
      const pieces = (msg.pieces || []).filter((p) => p.text && p.text.trim());
      if (msg.final) {
        if (typeof msg.seq === "number") {
          if (msg.seq <= this.finalSeq) return false; // already in the snapshot
          this.finalSeq = msg.seq;
        }
        this.finals.push(...pieces);
        this.interim.delete(msg.channel);
      } else {
        if (typeof msg.seq === "number" && msg.seq < this.finalSeq) return false; // older than what is shown
        this.interim.set(msg.channel, pieces);
      }
      return true;
    }

    /** [{ label, start, end, text, interim }] in time order; one speaker's words less than 2 s apart read as one paragraph. */
    paragraphs() {
      const all = [
        ...this.finals.map((p) => ({ ...p, interim: false })),
        ...[...this.interim.values()].flat().map((p) => ({ ...p, interim: true })),
      ].sort((a, b) => a.start - b.start);
      const out = [];
      for (const p of all) {
        const last = out[out.length - 1];
        if (last && last.label === p.label && p.start - last.end <= MERGE_GAP_SEC && last.interim === p.interim) {
          last.end = Math.max(last.end, p.end);
          last.text += ` ${p.text.trim()}`;
        } else {
          out.push({ label: p.label, start: p.start, end: p.end, text: p.text.trim(), interim: p.interim });
        }
      }
      return out;
    }
  }

  const sessions = new Map(); // id -> { info, words, ended, endedAt, problem }
  let ws = null;
  let retry = 0;
  let connected = false;
  let token = null;
  const listeners = new Set();

  const panel = () => document.getElementById("live-panel");

  function upsert(info) {
    const s = sessions.get(info.session_id);
    if (s) {
      s.info = { ...s.info, ...info };
      // A session event can be overtaken by a final sent while it was built; never go back.
      if ((info.final_seq || 0) >= s.words.finalSeq) s.words.reset(info);
      s.ended = info.status === "finalized";
    } else {
      sessions.set(info.session_id, { info, words: new LiveTranscript(info), ended: info.status === "finalized" });
    }
  }

  function onMessage(msg) {
    if (msg.type === "snapshot") {
      const live = new Set((msg.sessions || []).map((s) => s.session_id));
      // A session shown as running that is not in the snapshot ended while this view was away.
      for (const [id, s] of sessions) if (!live.has(id) && !s.ended) Object.assign(s, { ended: true, endedAt: Date.now() });
      for (const info of msg.sessions || []) upsert(info);
      return render();
    }
    const id = msg.session_id;
    if (!id) return;
    if (msg.type === "session") {
      upsert(msg);
      return render();
    }
    let s = sessions.get(id);
    if (!s) {
      // Words of a session this view has not been introduced to yet (the session event follows).
      s = { info: { session_id: id, title: "Recording", started_at: new Date().toISOString() }, words: new LiveTranscript(), ended: false };
      sessions.set(id, s);
    }
    if (msg.type === "transcript") {
      if (s.words.apply(msg)) render(id);
    } else if (msg.type === "finalized") {
      Object.assign(s, { ended: true, endedAt: Date.now() });
      s.words.interim.clear();
      s.info.meeting_id = msg.meeting_id || s.info.meeting_id;
      s.info.status = "finalized";
      render();
    } else if (msg.type === "status") {
      s.problem = msg.deepgram === "error" ? msg.message : msg.deepgram === "reconnecting" ? "Reconnecting to the transcription service…" : null;
      render(id);
    }
  }

  const el = (tag, cls, text) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined) n.textContent = text;
    return n;
  };

  function sessionCard(id, s) {
    const card = el("article", "live-session");
    card.dataset.session = id;
    card.dataset.state = s.ended ? "ended" : "live";
    const head = el("div", "live-head");
    const title = el("strong", "live-title", s.info.title || "Recording");
    const where = [s.info.client, s.ended ? "Ended" : "Live"].filter(Boolean).join(" · ");
    head.append(title, el("span", s.ended ? "pill" : "pill live-pill", where));
    if (s.ended && s.info.meeting_id) {
      const a = el("a", "meeting-link", "Open the meeting");
      a.href = `#meeting=${encodeURIComponent(s.info.meeting_id)}`;
      head.append(a);
    }
    card.append(head);
    if (s.problem && !s.ended) card.append(el("p", "pill warn", s.problem));
    const box = el("div", "live-words");
    box.setAttribute("aria-live", "polite");
    const paras = s.words.paragraphs();
    if (!paras.length) box.append(el("p", "muted", s.ended ? "Nothing was heard." : "Listening… words appear here as they are spoken."));
    for (const p of paras) {
      const line = el("p", p.interim ? "live-line interim" : "live-line");
      line.dataset.interim = p.interim ? "1" : "0";
      line.append(el("span", "ts", stamp(p.start)), el("strong", "who", `${p.label}: `), document.createTextNode(p.text));
      box.append(line);
    }
    card.append(box);
    if (s.ended) {
      card.append(el("p", "muted small", s.info.mirror
        ? "Recording stopped. The saved recording is transcribed again in full and appears in the Meeting Library."
        : "Recording stopped and saved. The full transcript and notes follow in the Meeting Library."));
    }
    return card;
  }

  function render(onlyId) {
    const box = panel();
    if (!box) return;
    const now = Date.now();
    for (const [id, s] of sessions) if (s.ended && s.endedAt && now - s.endedAt > KEEP_ENDED_MS) sessions.delete(id);
    box.hidden = sessions.size === 0;
    const list = document.getElementById("live-sessions");
    const status = document.getElementById("live-status");
    if (status) status.textContent = connected ? "" : "Reconnecting to your computer…";
    const ordered = [...sessions].sort((a, b) => (a[1].ended - b[1].ended) || String(b[1].info.started_at).localeCompare(String(a[1].info.started_at)));
    const update = (id, s) => {
      const old = list.querySelector(`[data-session="${CSS.escape(id)}"]`);
      const words = old?.querySelector(".live-words");
      const stick = !words || words.scrollHeight - words.scrollTop - words.clientHeight < 40;
      const card = sessionCard(id, s);
      if (old) old.replaceWith(card); else list.append(card);
      const box2 = card.querySelector(".live-words");
      if (stick) box2.scrollTop = box2.scrollHeight;
      else if (words) box2.scrollTop = words.scrollTop;
    };
    if (onlyId && sessions.has(onlyId) && list.querySelector(`[data-session="${CSS.escape(onlyId)}"]`)) {
      update(onlyId, sessions.get(onlyId));
    } else {
      for (const card of [...list.children]) if (!sessions.has(card.dataset.session)) card.remove();
      for (const [id, s] of ordered) update(id, s);
      for (const [id] of ordered) list.append(list.querySelector(`[data-session="${CSS.escape(id)}"]`));
    }
    listeners.forEach((fn) => { try { fn(); } catch {} });
  }

  function connect() {
    const proto = location.protocol === "https:" ? "wss" : "ws";
    const protocols = token ? ["vx-live-watch", `vx-bearer.${token}`] : ["vx-live-watch"];
    try {
      ws = new WebSocket(`${proto}://${location.host}/ws/live/watch`, protocols);
    } catch {
      return schedule();
    }
    ws.onopen = () => { retry = 0; connected = true; render(); };
    ws.onmessage = (event) => {
      let msg;
      try { msg = JSON.parse(event.data); } catch { return; }
      onMessage(msg);
    };
    ws.onclose = () => {
      const was = connected;
      connected = false;
      ws = null;
      if (was) render();
      schedule();
    };
  }

  function schedule() {
    const wait = Math.min(5000, 500 * 2 ** Math.min(retry++, 4)) * (0.5 + Math.random() * 0.5);
    setTimeout(connect, wait);
  }

  root.VxLive = {
    start(authToken) {
      token = authToken;
      if (!ws) connect();
      setInterval(() => render(), 60000); // drops ended sessions after a while
    },
    /** Close the socket (tests: a dropped connection); it reconnects by itself. */
    drop() { try { ws?.close(); } catch {} },
    sessions: () => [...sessions.values()].map((s) => ({ ...s.info, ended: s.ended, paragraphs: s.words.paragraphs() })),
    onChange: (fn) => listeners.add(fn),
    LiveTranscript,
  };
})(self);
