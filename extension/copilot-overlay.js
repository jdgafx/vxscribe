(() => {
  if (window.__vxCopilotOverlayLoaded) return;
  window.__vxCopilotOverlayLoaded = true;

  const HOST_ID = 'vx-copilot-shadow-host';
  let host = null;
  let shadow = null;
  let port = null;
  let latestState = null;
  let contextOpen = false;
  let transcriptOpen = true;
  let dragging = false;
  let dragOffset = { x: 0, y: 0 };

  const CSS = `
    :host {
      all: initial;
      position: fixed;
      top: 14px;
      right: 14px;
      z-index: 2147483647;
      font-family: Inter, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
      color: #f3f6fc;
    }
    * { box-sizing: border-box; }
    .hud {
      width: 470px;
      max-width: calc(100vw - 24px);
      background: rgba(10, 14, 22, 0.96);
      border: 1px solid #2b364d;
      border-radius: 12px;
      box-shadow: 0 18px 48px rgba(0, 0, 0, 0.65);
      backdrop-filter: blur(10px);
      overflow: hidden;
    }
    .hud.pinned {
      border-color: #f59e0b;
    }
    .hdr {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      padding: 8px 10px;
      background: #121826;
      border-bottom: 1px solid #232c40;
      cursor: move;
      user-select: none;
    }
    .brand {
      display: flex;
      align-items: center;
      gap: 7px;
      font-size: 12.5px;
      font-weight: 700;
      letter-spacing: -0.01em;
    }
    .dot {
      width: 8px;
      height: 8px;
      border-radius: 50%;
      background: #6b7280;
    }
    .dot.live {
      background: #10b981;
      box-shadow: 0 0 8px #10b981;
      animation: vxpulse 1.5s infinite;
    }
    @keyframes vxpulse {
      0%, 100% { opacity: 1; }
      50% { opacity: 0.4; }
    }
    .meters {
      display: flex;
      align-items: center;
      gap: 8px;
      flex: 1;
      max-width: 170px;
    }
    .m-wrap {
      display: flex;
      align-items: center;
      gap: 4px;
      flex: 1;
    }
    .tag {
      font-family: ui-monospace, SFMono-Regular, monospace;
      font-size: 9.5px;
      font-weight: 700;
      padding: 1px 4px;
      border-radius: 3px;
    }
    .tag.them { background: rgba(56,189,248,0.16); color: #38bdf8; }
    .tag.you { background: rgba(52,211,153,0.16); color: #34d399; }
    .track {
      flex: 1;
      height: 6px;
      background: #1e2638;
      border-radius: 99px;
      overflow: hidden;
    }
    .fill {
      height: 100%;
      width: 0%;
      transition: width 60ms linear;
      border-radius: 99px;
    }
    .fill.them { background: #38bdf8; }
    .fill.you { background: #34d399; }
    .hdr-btns {
      display: flex;
      align-items: center;
      gap: 4px;
    }
    button {
      appearance: none;
      border: 1px solid #2b354b;
      background: #1a2233;
      color: #e5e7eb;
      font-family: inherit;
      font-size: 11px;
      font-weight: 600;
      padding: 4px 7px;
      border-radius: 6px;
      cursor: pointer;
    }
    button:hover { background: #242e44; border-color: #3f4e6d; }
    button.primary { background: rgba(56,189,248,0.18); border-color: rgba(56,189,248,0.5); color: #e0f2fe; }
    button.pin-on { background: rgba(245,158,11,0.2); border-color: #f59e0b; color: #fde68a; }
    button.danger { background: rgba(239,68,68,0.18); border-color: rgba(239,68,68,0.45); color: #fecaca; }
    .controls {
      display: flex;
      align-items: center;
      gap: 6px;
      padding: 6px 10px;
      background: #0e131e;
      border-bottom: 1px solid #1e2638;
      flex-wrap: wrap;
    }
    .meta {
      margin-left: auto;
      font-family: ui-monospace, monospace;
      font-size: 10.5px;
      color: #8e9bb3;
    }
    .prompt-box {
      padding: 12px 14px;
      border-left: 4px solid #38bdf8;
      background: linear-gradient(180deg, #131b2b 0%, #0e1420 100%);
    }
    .hud.pinned .prompt-box { border-left-color: #f59e0b; }
    .say-label {
      font-size: 10px;
      font-weight: 700;
      letter-spacing: 0.08em;
      color: #34d399;
      margin-bottom: 4px;
      display: flex;
      justify-content: space-between;
    }
    .lead {
      margin: 0 0 8px 0;
      font-size: 19px;
      line-height: 1.3;
      font-weight: 700;
      color: #ffffff;
    }
    .bullets {
      margin: 0;
      padding: 0 0 0 18px;
      display: flex;
      flex-direction: column;
      gap: 5px;
    }
    .bullets li {
      font-size: 15px;
      line-height: 1.32;
      color: #dbeafe;
      font-weight: 500;
    }
    .empty {
      font-size: 13.5px;
      color: #9ca3af;
      line-height: 1.4;
    }
    .err {
      margin-top: 6px;
      padding: 6px 8px;
      border-radius: 6px;
      background: rgba(239,68,68,0.16);
      color: #fecaca;
      font-size: 12px;
    }
    .pin-notice {
      background: rgba(245,158,11,0.18);
      color: #fde68a;
      font-size: 11px;
      font-weight: 600;
      padding: 4px 10px;
      cursor: pointer;
      border-top: 1px solid rgba(245,158,11,0.35);
    }
    .ctx-box {
      padding: 8px 10px;
      background: #0b0f17;
      border-top: 1px solid #1f2739;
    }
    .ctx-box textarea {
      width: 100%;
      min-height: 68px;
      background: #070a10;
      border: 1px solid #2a3449;
      border-radius: 6px;
      color: #f3f6fc;
      font-family: inherit;
      font-size: 12px;
      padding: 6px 8px;
      resize: vertical;
    }
    .tx-box {
      max-height: 130px;
      overflow-y: auto;
      padding: 8px 10px;
      background: #090c13;
      border-top: 1px solid #1e2638;
      display: flex;
      flex-direction: column;
      gap: 4px;
    }
    .tx-row {
      display: flex;
      gap: 6px;
      align-items: flex-start;
      font-size: 12.5px;
      line-height: 1.35;
      color: #d1d5db;
    }
    .tx-interim {
      font-style: italic;
      color: #9ca3af;
    }
    .mini-pill {
      display: inline-flex;
      align-items: center;
      gap: 8px;
      padding: 7px 12px;
      background: rgba(10, 14, 22, 0.95);
      border: 1px solid #10b981;
      border-radius: 999px;
      box-shadow: 0 10px 28px rgba(0, 0, 0, 0.55);
      cursor: pointer;
      font-size: 12.5px;
      font-weight: 700;
      color: #f3f6fc;
    }
    [hidden] { display: none !important; }
  `;

  function connectPort() {
    if (port) return;
    try {
      port = chrome.runtime.connect({ name: 'vx-copilot' });
    } catch {
      return;
    }
    port.onMessage.addListener((msg) => {
      if (msg.type === 'copilot-state') {
        latestState = msg;
        renderState();
      } else if (msg.type === 'copilot-levels' && latestState) {
        latestState.levels = msg.levels;
        updateMeters();
      } else if (msg.type === 'copilot-interim' && latestState) {
        latestState.interim = latestState.interim || {};
        latestState.interim[msg.speaker] = msg.text;
        renderTranscript();
      } else if (msg.type === 'copilot-utterance' && latestState) {
        latestState.history = msg.history;
        latestState.interim = msg.interim;
        renderTranscript();
      } else if (msg.type === 'copilot-suggestion' && latestState) {
        latestState.currentSuggestion = msg.suggestion;
        renderSuggestion();
      } else if (msg.type === 'copilot-queued' && latestState) {
        latestState.queuedSuggestion = msg.queued;
        const pn = shadow?.getElementById('pin-notice');
        if (pn) pn.hidden = !msg.queued;
      }
    });
    port.onDisconnect.addListener(() => {
      port = null;
      if (latestState?.enabled) {
        setTimeout(connectPort, 600);
      }
    });
  }

  function sendAction(msg) {
    if (!port) connectPort();
    try {
      port?.postMessage(msg);
    } catch {
      chrome.runtime.sendMessage(msg).catch(() => {});
    }
  }

  function ensureHost() {
    if (host && document.documentElement.contains(host)) return;
    host = document.getElementById(HOST_ID) || document.createElement('div');
    host.id = HOST_ID;
    shadow = host.shadowRoot || host.attachShadow({ mode: 'open' });
    shadow.innerHTML = `
      <style>${CSS}</style>
      <div class="mini-pill" id="mini-pill" hidden>
        <span class="dot live"></span>
        <span>Live Co-Pilot</span>
      </div>
      <div class="hud" id="hud">
        <div class="hdr" id="hdr">
          <div class="brand"><span class="dot" id="dot"></span><span>Co-Pilot</span></div>
          <div class="meters">
            <div class="m-wrap"><span class="tag them">THEM</span><div class="track"><div class="fill them" id="m-them"></div></div></div>
            <div class="m-wrap"><span class="tag you">YOU</span><div class="track"><div class="fill you" id="m-you"></div></div></div>
          </div>
          <div class="hdr-btns">
            <button type="button" id="b-min" title="Minimize">_</button>
            <button type="button" class="danger" id="b-off" title="Turn Co-Pilot OFF">Off</button>
          </div>
        </div>
        <div class="controls">
          <button type="button" class="primary" id="b-sug">Suggest [Space]</button>
          <button type="button" id="b-pin">Pin [P]</button>
          <button type="button" id="b-clr">Next [C]</button>
          <button type="button" id="b-ctx">Context [M]</button>
          <button type="button" id="b-tx">Tx</button>
          <span class="meta" id="meta">Ready</span>
        </div>
        <div class="prompt-box">
          <div class="say-label"><span>SAY THIS NOW</span><span id="ttft"></span></div>
          <div id="empty" class="empty">Listening… press <b>Space</b> anytime for instant talking points.</div>
          <div id="sug-body" hidden>
            <p class="lead" id="lead"></p>
            <ul class="bullets" id="bullets"></ul>
          </div>
          <div class="err" id="err" hidden></div>
        </div>
        <div class="pin-notice" id="pin-notice" hidden>Pinned — new suggestion waiting (click to show)</div>
        <div class="ctx-box" id="ctx-box" hidden>
          <textarea id="ctx-input" placeholder="Meeting notes / context..."></textarea>
        </div>
        <div class="tx-box" id="tx-box"></div>
      </div>
    `;
    (document.body || document.documentElement).appendChild(host);

    // Restore saved screen position
    chrome.storage.local.get('copilotOverlayPos').then(({ copilotOverlayPos }) => {
      if (copilotOverlayPos && host) {
        host.style.left = `${copilotOverlayPos.left}px`;
        host.style.top = `${copilotOverlayPos.top}px`;
        host.style.right = 'auto';
      }
    }).catch(() => {});

    const hdr = shadow.getElementById('hdr');
    hdr.addEventListener('mousedown', (e) => {
      if (e.target.tagName === 'BUTTON') return;
      dragging = true;
      const rect = host.getBoundingClientRect();
      dragOffset = { x: e.clientX - rect.left, y: e.clientY - rect.top };
      e.preventDefault();
    });

    window.addEventListener('mousemove', (e) => {
      if (!dragging || !host) return;
      const left = Math.max(8, Math.min(window.innerWidth - 120, e.clientX - dragOffset.x));
      const top = Math.max(8, Math.min(window.innerHeight - 60, e.clientY - dragOffset.y));
      host.style.left = `${left}px`;
      host.style.top = `${top}px`;
      host.style.right = 'auto';
    });

    window.addEventListener('mouseup', () => {
      if (!dragging || !host) return;
      dragging = false;
      const rect = host.getBoundingClientRect();
      chrome.storage.local.set({ copilotOverlayPos: { left: rect.left, top: rect.top } }).catch(() => {});
    });

    shadow.getElementById('b-off').addEventListener('click', () => sendAction({ type: 'copilot-stop' }));
    shadow.getElementById('b-min').addEventListener('click', () => sendAction({ type: 'copilot-minimize', minimized: true }));
    shadow.getElementById('mini-pill').addEventListener('click', () => sendAction({ type: 'copilot-minimize', minimized: false }));
    shadow.getElementById('b-sug').addEventListener('click', () => sendAction({ type: 'copilot-suggest' }));
    shadow.getElementById('b-pin').addEventListener('click', () => sendAction({ type: 'copilot-pin' }));
    shadow.getElementById('pin-notice').addEventListener('click', () => sendAction({ type: 'copilot-pin', pinned: false }));
    shadow.getElementById('b-clr').addEventListener('click', () => sendAction({ type: 'copilot-clear' }));
    shadow.getElementById('b-ctx').addEventListener('click', () => {
      contextOpen = !contextOpen;
      shadow.getElementById('ctx-box').hidden = !contextOpen;
    });
    shadow.getElementById('b-tx').addEventListener('click', () => {
      transcriptOpen = !transcriptOpen;
      shadow.getElementById('tx-box').hidden = !transcriptOpen;
    });

    const ctxInput = shadow.getElementById('ctx-input');
    let ctxTimer = null;
    ctxInput.addEventListener('input', () => {
      clearTimeout(ctxTimer);
      ctxTimer = setTimeout(() => sendAction({ type: 'copilot-set-context', context: ctxInput.value }), 200);
    });
  }

  function removeHost() {
    if (host && host.parentNode) host.parentNode.removeChild(host);
    host = null;
    shadow = null;
  }

  function updateMeters() {
    if (!shadow || !latestState) return;
    const lv = latestState.levels || {};
    shadow.getElementById('m-them').style.width = `${Math.round((lv.them || 0) * 100)}%`;
    shadow.getElementById('m-you').style.width = `${Math.round((lv.you || 0) * 100)}%`;
  }

  function renderSuggestion() {
    if (!shadow || !latestState) return;
    const s = latestState.currentSuggestion;
    const empty = shadow.getElementById('empty');
    const body = shadow.getElementById('sug-body');
    const err = shadow.getElementById('err');
    const ttft = shadow.getElementById('ttft');

    if (!s) {
      empty.hidden = false;
      body.hidden = true;
      err.hidden = true;
      ttft.textContent = '';
      return;
    }
    if (s.status === 'error') {
      err.textContent = s.error || 'Suggestion error';
      err.hidden = false;
      return;
    }
    err.hidden = true;
    empty.hidden = true;
    body.hidden = false;
    shadow.getElementById('lead').textContent = s.lead || 'Thinking…';
    const ul = shadow.getElementById('bullets');
    ul.innerHTML = '';
    for (const b of s.bullets || []) {
      const li = document.createElement('li');
      li.textContent = b;
      ul.appendChild(li);
    }
    ttft.textContent = s.ttft_ms ? `${Math.round(s.ttft_ms)}ms` : '';
  }

  function renderTranscript() {
    if (!shadow || !latestState) return;
    const box = shadow.getElementById('tx-box');
    box.hidden = !transcriptOpen;
    if (!transcriptOpen) return;
    box.innerHTML = '';
    const turns = (latestState.history || []).slice(-6);
    for (const t of turns) {
      const row = document.createElement('div');
      row.className = 'tx-row';
      const tag = document.createElement('span');
      tag.className = `tag ${t.speaker === 'THEM' ? 'them' : 'you'}`;
      tag.textContent = t.speaker;
      const txt = document.createElement('span');
      txt.textContent = t.text;
      row.append(tag, txt);
      box.appendChild(row);
    }
    for (const spk of ['THEM', 'YOU']) {
      const txt = latestState.interim?.[spk];
      if (txt) {
        const row = document.createElement('div');
        row.className = 'tx-row tx-interim';
        const tag = document.createElement('span');
        tag.className = `tag ${spk === 'THEM' ? 'them' : 'you'}`;
        tag.textContent = spk;
        const body = document.createElement('span');
        body.textContent = txt;
        row.append(tag, body);
        box.appendChild(row);
      }
    }
    box.scrollTop = box.scrollHeight;
  }

  function renderState() {
    if (!latestState || !latestState.enabled) {
      removeHost();
      return;
    }
    ensureHost();
    const hud = shadow.getElementById('hud');
    const mini = shadow.getElementById('mini-pill');
    hud.hidden = Boolean(latestState.minimized);
    mini.hidden = !latestState.minimized;
    hud.classList.toggle('pinned', Boolean(latestState.pinned));

    shadow.getElementById('dot').classList.toggle('live', Boolean(latestState.running));
    shadow.getElementById('meta').textContent = latestState.running
      ? 'LIVE'
      : latestState.connected
        ? 'Starting…'
        : 'Connecting…';

    const pinBtn = shadow.getElementById('b-pin');
    pinBtn.classList.toggle('pin-on', Boolean(latestState.pinned));
    pinBtn.textContent = latestState.pinned ? 'Pinned [P]' : 'Pin [P]';

    shadow.getElementById('pin-notice').hidden = !latestState.queuedSuggestion;
    const errEl = shadow.getElementById('err');
    if (latestState.error) {
      errEl.textContent = latestState.error;
      errEl.hidden = false;
    } else if (!latestState.currentSuggestion || latestState.currentSuggestion.status !== 'error') {
      errEl.hidden = true;
    }

    const ctxInput = shadow.getElementById('ctx-input');
    if (shadow.activeElement !== ctxInput && ctxInput.value !== (latestState.context || '')) {
      ctxInput.value = latestState.context || '';
    }

    updateMeters();
    renderSuggestion();
    renderTranscript();
  }

  chrome.runtime.onMessage.addListener((msg) => {
    if (msg?.type === 'copilot-state') {
      latestState = msg;
      renderState();
    }
  });

  document.addEventListener('keydown', (e) => {
    if (!latestState?.enabled || latestState?.minimized) return;
    const activeEl = shadow?.activeElement || document.activeElement;
    const tag = activeEl?.tagName || '';
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || activeEl?.isContentEditable) return;
    if (e.code === 'Space') {
      e.preventDefault();
      sendAction({ type: 'copilot-suggest' });
    } else if (e.key === 'p' || e.key === 'P') {
      e.preventDefault();
      sendAction({ type: 'copilot-pin' });
    } else if (e.key === 'c' || e.key === 'C') {
      e.preventDefault();
      sendAction({ type: 'copilot-clear' });
    } else if (e.key === 'm' || e.key === 'M') {
      e.preventDefault();
      contextOpen = !contextOpen;
      if (shadow) shadow.getElementById('ctx-box').hidden = !contextOpen;
    }
  });

  chrome.storage.local.get('copilotEnabled').then(({ copilotEnabled }) => {
    if (copilotEnabled) {
      connectPort();
    }
  }).catch(() => {});

  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === 'local' && changes.copilotEnabled) {
      if (changes.copilotEnabled.newValue) {
        connectPort();
      } else {
        latestState = { ...(latestState || {}), enabled: false };
        removeHost();
      }
    }
  });
})();
