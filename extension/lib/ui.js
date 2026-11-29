// Shared by the popup, side panel, options and first-run pages.
import { exportTranscript, exportSummary } from './export.js';
export { elapsed } from './light.js';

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

/** The dashboard (library, meeting pages with write-ups, retry, delete, Drive, settings), opened
 *  signed in: the owner token rides in the URL fragment, which the page keeps and strips at once. */
export async function openDashboard(meetingId = null) {
  const d = await daemon();
  const hash = new URLSearchParams({ token: d.token });
  if (meetingId) hash.set('meeting', meetingId);
  await chrome.tabs.create({ url: `${d.url}/#${hash}` });
}

/** Save `text` as a file named `name` (the browser's normal download). */
export function saveFile(name, text, mime = 'text/plain') {
  const url = URL.createObjectURL(new Blob([text], { type: mime }));
  const a = document.createElement('a');
  a.href = url;
  a.download = name;
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 10000);
}

/** One click: the transcript as the daemon formats it (`md` or `txt`), copied to the clipboard
 *  and saved as a file. Returns the sentence to show. */
export async function exportSession(sessionId, format) {
  const result = await exportTranscript(
    {
      fetchTranscript: (id, f) => api(`/api/live/sessions/${id}/transcript?format=${f}`),
      copy: (text) => navigator.clipboard.writeText(text),
      download: saveFile,
    },
    sessionId,
    format,
  );
  return exportSummary(result);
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
