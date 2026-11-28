// One-click transcript export: the transcript exactly as the daemon formats it
// (GET /api/live/sessions/{id}/transcript?format=md|txt), copied to the clipboard and saved as a
// file from the same text. Nothing here reformats it.

export const FORMATS = { md: 'Markdown', txt: 'text' };

/** The file name the daemon suggests in Content-Disposition, or a plain fallback. */
export function filenameFrom(disposition, format) {
  const m = /filename\*?=(?:UTF-8'')?"?([^";]+)"?/i.exec(disposition || '');
  let name = m ? m[1] : '';
  try {
    name = decodeURIComponent(name);
  } catch {}
  return name || `transcript.${format}`;
}

/** True when the transcript has at least one spoken line ("[mm:ss] Speaker: ..."). */
export function hasWords(text) {
  return /\[\d{1,2}:\d{2}(?::\d{2})?\]/.test(text || '');
}

/**
 * Fetch once, copy, then download the same text.
 * deps: { fetchTranscript(id, format) -> Promise<Response-like>, copy(text), download(name, text, mime) }
 * Returns { name, copied, empty } and throws (with a plain message) when the transcript cannot be
 * fetched. A failed copy does not stop the download; it is reported in `copyError`.
 */
export async function exportTranscript(deps, sessionId, format) {
  if (!sessionId) throw new Error('There is no recording to export yet.');
  if (!FORMATS[format]) throw new Error(`Unknown export format "${format}".`);
  const res = await deps.fetchTranscript(sessionId, format);
  const text = await res.text();
  const name = filenameFrom(res.headers.get('content-disposition'), format);
  const mime = res.headers.get('content-type') || (format === 'md' ? 'text/markdown' : 'text/plain');
  let copied = false;
  let copyError = null;
  try {
    await deps.copy(text);
    copied = true;
  } catch (err) {
    copyError = err?.message || String(err);
  }
  await deps.download(name, text, mime);
  return { name, copied, copyError, empty: !hasWords(text), text };
}

/** One sentence saying what happened. */
export function exportSummary(result) {
  const parts = [`Saved “${result.name}”`];
  parts.push(result.copied ? 'and copied it to the clipboard.' : `but could not copy it (${result.copyError}).`);
  if (result.empty) parts.push('No words in it yet: the daemon may still be transcribing this recording.');
  return parts.join(' ');
}
