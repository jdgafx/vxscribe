// Shared by the popup, side panel and options page.

export function send(type, payload = {}) {
  return chrome.runtime.sendMessage({ type, ...payload }).then((r) => {
    if (!r) throw new Error('the extension did not answer');
    if (!r.ok) throw new Error(r.error);
    return r;
  });
}

export async function daemon() {
  const { daemon } = await chrome.storage.local.get('daemon');
  if (!daemon) throw new Error('Not paired with the VX Scribe daemon yet.');
  return daemon;
}

export async function api(path, init = {}) {
  const d = await daemon();
  const res = await fetch(`${d.url}${path}`, { ...init, headers: { ...(init.headers || {}), Authorization: `Bearer ${d.token}` } });
  if (!res.ok) {
    let detail = '';
    try {
      detail = (await res.json()).error || '';
    } catch {}
    throw new Error(`daemon answered ${res.status}${detail ? `: ${detail}` : ''}`);
  }
  return res;
}

/** Download the session's transcript (`txt` or `md`) as the daemon formats it. */
export async function downloadTranscript(sessionId, format) {
  const res = await api(`/api/live/sessions/${sessionId}/transcript?format=${format}`);
  const disposition = res.headers.get('content-disposition') || '';
  const name = /filename="([^"]+)"/.exec(disposition)?.[1] || `transcript.${format}`;
  const url = URL.createObjectURL(await res.blob());
  const a = document.createElement('a');
  a.href = url;
  a.download = name;
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 10000);
  return name;
}

export async function micPermission() {
  try {
    return (await navigator.permissions.query({ name: 'microphone' })).state;
  } catch {
    return 'prompt';
  }
}

export function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === 'class') node.className = v;
    else if (k.startsWith('on')) node.addEventListener(k.slice(2), v);
    else node.setAttribute(k, v);
  }
  for (const c of children.flat()) if (c != null) node.append(c);
  return node;
}

export function elapsed(fromIso) {
  const s = Math.max(0, Math.floor((Date.now() - Date.parse(fromIso)) / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}
