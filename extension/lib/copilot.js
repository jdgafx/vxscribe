// Live Co-Pilot service-worker bridge: connects silently to the local helper daemon
// behind the scenes (zero ports or URLs exposed to the user) and broadcasts live
// transcripts, VU levels, and teleprompter cards to the active Chrome tab overlay.

const COPILOT_WS_URL = 'ws://127.0.0.1:47830/ws';

export const DEFAULT_CODEFORCE_CONTEXT = '';

const ports = new Set();
let ws = null;
let reconnectTimer = null;
let state = {
  enabled: false,
  connected: false,
  running: false,
  pinned: false,
  minimized: false,
  context: DEFAULT_CODEFORCE_CONTEXT,
  model: 'gemini-3.5-flash-lite',
  levels: { them: 0, you: 0, them_db: -90, you_db: -90 },
  history: [],
  interim: { THEM: '', YOU: '' },
  currentSuggestion: null,
  queuedSuggestion: null,
  error: null,
};

async function loadSavedPrefs() {
  const stored = await chrome.storage.local.get([
    'copilotEnabled',
    'copilotContext',
    'copilotPinned',
    'copilotModel',
    'copilotMinimized',
  ]);
  state.enabled = Boolean(stored.copilotEnabled);
  state.context = stored.copilotContext ?? DEFAULT_CODEFORCE_CONTEXT;
  state.pinned = Boolean(stored.copilotPinned);
  state.minimized = Boolean(stored.copilotMinimized);
  if (stored.copilotModel) state.model = stored.copilotModel;
}

function snapshot() {
  return {
    type: 'copilot-state',
    enabled: state.enabled,
    connected: state.connected,
    running: state.running,
    pinned: state.pinned,
    minimized: state.minimized,
    context: state.context,
    model: state.model,
    levels: state.levels,
    history: state.history.slice(-30),
    interim: state.interim,
    currentSuggestion: state.currentSuggestion,
    queuedSuggestion: Boolean(state.queuedSuggestion),
    error: state.error,
  };
}

function broadcast(msg) {
  for (const port of ports) {
    try {
      port.postMessage(msg);
    } catch {
      ports.delete(port);
    }
  }
}

function sendWs(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(obj));
    return true;
  }
  return false;
}

function handleDaemonMessage(msg) {
  switch (msg.type) {
    case 'state':
      state.running = Boolean(msg.running);
      if (Array.isArray(msg.history)) {
        state.history = msg.history;
      }
      if (msg.current_suggestion && !state.pinned) {
        state.currentSuggestion = msg.current_suggestion;
      }
      broadcast(snapshot());
      break;
    case 'levels':
      state.levels = {
        them: msg.them || 0,
        you: msg.you || 0,
        them_db: msg.them_db ?? -90,
        you_db: msg.you_db ?? -90,
      };
      broadcast({ type: 'copilot-levels', levels: state.levels });
      break;
    case 'transcript':
      if (!msg.is_final) {
        state.interim[msg.speaker] = msg.text || '';
      } else {
        state.interim[msg.speaker] = '';
      }
      broadcast({
        type: 'copilot-interim',
        speaker: msg.speaker,
        text: state.interim[msg.speaker],
      });
      break;
    case 'utterance_committed':
      state.interim[msg.speaker] = '';
      {
        const last = state.history[state.history.length - 1];
        if (last && last.speaker === msg.speaker && msg.ts - last.ts < 3.0) {
          last.text = msg.text;
          last.ts = msg.ts;
        } else {
          state.history.push({ speaker: msg.speaker, text: msg.text, ts: msg.ts });
          if (state.history.length > 40) state.history = state.history.slice(-40);
        }
      }
      broadcast({ type: 'copilot-utterance', history: state.history.slice(-30), interim: state.interim });
      break;
    case 'suggestion':
      if (state.pinned && state.currentSuggestion && state.currentSuggestion.id !== msg.id) {
        state.queuedSuggestion = msg;
        broadcast({ type: 'copilot-queued', queued: true });
      } else {
        state.currentSuggestion = msg;
        broadcast({ type: 'copilot-suggestion', suggestion: msg });
      }
      break;
    case 'error':
    case 'status_notice':
      if (msg.level === 'error' || msg.type === 'error') {
        state.error = msg.message || 'Co-Pilot connection error';
        broadcast(snapshot());
      }
      break;
  }
}

function connectWs({ startOnOpen = false } = {}) {
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
    if (startOnOpen && ws.readyState === WebSocket.OPEN && !state.running) {
      sendWs({ type: 'start', context: state.context, model: state.model });
    }
    return Promise.resolve(true);
  }
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }

  return new Promise((resolve) => {
    let settled = false;
    const finish = (ok) => {
      if (!settled) {
        settled = true;
        resolve(ok);
      }
    };

    try {
      ws = new WebSocket(COPILOT_WS_URL);
    } catch (err) {
      state.connected = false;
      state.error = 'Live Co-Pilot service is unavailable. Make sure vxscribe-copilot is running.';
      broadcast(snapshot());
      finish(false);
      return;
    }

    const timeout = setTimeout(() => {
      if (!settled) {
        state.error = 'Live Co-Pilot helper did not respond in time.';
        broadcast(snapshot());
        finish(false);
      }
    }, 3500);

    ws.onopen = () => {
      clearTimeout(timeout);
      state.connected = true;
      state.error = null;
      sendWs({ type: 'set_context', context: state.context });
      sendWs({ type: 'set_model', model: state.model });
      if (startOnOpen || state.enabled) {
        sendWs({ type: 'start', context: state.context, model: state.model });
      }
      broadcast(snapshot());
      finish(true);
    };

    ws.onmessage = (ev) => {
      try {
        handleDaemonMessage(JSON.parse(ev.data));
      } catch {
        // Ignore malformed frames
      }
    };

    ws.onerror = () => {
      state.connected = false;
      if (!settled) {
        state.error = 'Could not reach the local Live Co-Pilot service.';
      }
      broadcast(snapshot());
    };

    ws.onclose = () => {
      clearTimeout(timeout);
      state.connected = false;
      state.running = false;
      ws = null;
      broadcast(snapshot());
      finish(false);
      if (state.enabled) {
        reconnectTimer = setTimeout(() => connectWs({ startOnOpen: true }), 1200);
      }
    };
  });
}

function disconnectWs() {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (ws) {
    if (ws.readyState === WebSocket.OPEN) {
      sendWs({ type: 'stop' });
    }
    try {
      ws.close();
    } catch {
      // Ignore
    }
    ws = null;
  }
  state.connected = false;
  state.running = false;
  state.levels = { them: 0, you: 0, them_db: -90, you_db: -90 };
}

async function ensureOverlayOnTab(tab) {
  if (!tab || !tab.id || !/^https?:\/\//i.test(tab.url || '')) {
    return false;
  }
  try {
    await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      files: ['copilot-overlay.js'],
    });
    await chrome.tabs.sendMessage(tab.id, snapshot()).catch(() => {});
    return true;
  } catch {
    return false;
  }
}

async function openFallbackHud(windowId) {
  try {
    if (chrome.sidePanel && windowId != null) {
      await chrome.sidePanel.setOptions({ path: 'copilot-hud.html', enabled: true });
      await chrome.sidePanel.open({ windowId });
      return 'sidepanel';
    }
  } catch {
    // Fall through to compact tab
  }
  await chrome.tabs.create({ url: chrome.runtime.getURL('copilot-hud.html') });
  return 'tab';
}

export async function startCopilot({ tab, windowId } = {}) {
  await loadSavedPrefs();
  state.enabled = true;
  state.error = null;
  await chrome.storage.local.set({ copilotEnabled: true });

  const ok = await connectWs({ startOnOpen: true });
  let surface = 'none';
  if (tab && (await ensureOverlayOnTab(tab))) {
    surface = 'overlay';
  } else {
    surface = await openFallbackHud(windowId ?? tab?.windowId);
  }

  // Also push to any other open HTTP/HTTPS tabs that already have the content script
  const allTabs = await chrome.tabs.query({}).catch(() => []);
  for (const t of allTabs) {
    if (t.id && t.id !== tab?.id && /^https?:\/\//i.test(t.url || '')) {
      chrome.tabs.sendMessage(t.id, snapshot()).catch(() => {});
    }
  }
  broadcast(snapshot());
  return { ...snapshot(), ok, surface };
}

export async function stopCopilot() {
  state.enabled = false;
  state.pinned = false;
  state.queuedSuggestion = null;
  await chrome.storage.local.set({ copilotEnabled: false, copilotPinned: false });
  disconnectWs();
  broadcast(snapshot());
  const allTabs = await chrome.tabs.query({}).catch(() => []);
  for (const t of allTabs) {
    if (t.id && /^https?:\/\//i.test(t.url || '')) {
      chrome.tabs.sendMessage(t.id, snapshot()).catch(() => {});
    }
  }
  return snapshot();
}

export async function handleCopilotAction(msg, sender) {
  if (!state.context) await loadSavedPrefs();
  switch (msg.type) {
    case 'copilot-status':
      await loadSavedPrefs();
      return snapshot();
    case 'copilot-start':
      return startCopilot({ tab: msg.tab || sender?.tab, windowId: msg.windowId });
    case 'copilot-stop':
      return stopCopilot();
    case 'copilot-toggle':
      await loadSavedPrefs();
      return state.enabled
        ? stopCopilot()
        : startCopilot({ tab: msg.tab || sender?.tab, windowId: msg.windowId });
    case 'copilot-suggest':
      if (!state.connected) await connectWs({ startOnOpen: state.enabled });
      sendWs({ type: 'suggest', context: state.context, model: state.model });
      return snapshot();
    case 'copilot-pin':
      state.pinned = typeof msg.pinned === 'boolean' ? msg.pinned : !state.pinned;
      await chrome.storage.local.set({ copilotPinned: state.pinned });
      if (!state.pinned && state.queuedSuggestion) {
        state.currentSuggestion = state.queuedSuggestion;
        state.queuedSuggestion = null;
      }
      broadcast(snapshot());
      return snapshot();
    case 'copilot-minimize':
      state.minimized = typeof msg.minimized === 'boolean' ? msg.minimized : !state.minimized;
      await chrome.storage.local.set({ copilotMinimized: state.minimized });
      broadcast(snapshot());
      return snapshot();
    case 'copilot-clear':
      state.currentSuggestion = null;
      state.queuedSuggestion = null;
      if (msg.clearHistory) state.history = [];
      sendWs({ type: 'clear', clear_history: Boolean(msg.clearHistory) });
      broadcast(snapshot());
      return snapshot();
    case 'copilot-set-context':
      state.context = String(msg.context ?? '');
      await chrome.storage.local.set({ copilotContext: state.context });
      sendWs({ type: 'set_context', context: state.context });
      broadcast(snapshot());
      return snapshot();
    case 'copilot-set-model':
      state.model = String(msg.model || 'gemini-3.5-flash-lite');
      await chrome.storage.local.set({ copilotModel: state.model });
      sendWs({ type: 'set_model', model: state.model });
      broadcast(snapshot());
      return snapshot();
    default:
      return null;
  }
}

export function initCopilotBridge() {
  loadSavedPrefs().then(() => {
    if (state.enabled) {
      connectWs({ startOnOpen: true });
    }
  });

  chrome.runtime.onConnect.addListener((port) => {
    if (port.name !== 'vx-copilot') return;
    ports.add(port);
    loadSavedPrefs().then(() => {
      if (state.enabled && !state.connected) {
        connectWs({ startOnOpen: true });
      }
      try {
        port.postMessage(snapshot());
      } catch {
        ports.delete(port);
      }
    });
    port.onMessage.addListener((msg) => {
      handleCopilotAction(msg, port.sender).catch(() => {});
    });
    port.onDisconnect.addListener(() => {
      ports.delete(port);
    });
  });

  // When Chris switches to another tab during a call, make sure the overlay is injected there too.
  chrome.tabs.onActivated.addListener(async ({ tabId }) => {
    if (!state.enabled) return;
    const tab = await chrome.tabs.get(tabId).catch(() => null);
    if (tab) await ensureOverlayOnTab(tab);
  });
}
