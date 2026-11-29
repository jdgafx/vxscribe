// First-run decisions that need no browser: what the daemon says about the Deepgram key, and the
// microphone test's verdict. The key itself never reaches the extension except as typed by the
// person, and it is sent only to the local daemon.

/** The Deepgram entry of GET /api/settings → { configured, source, where }. */
export function deepgramKey(settings) {
  const p = (settings?.providers || []).find((x) => x.vendor === 'deepgram');
  const key = p?.key || {};
  if (!key.configured) return { configured: false, source: null, where: null };
  const where =
    key.source === 'saved'
      ? 'saved in VX Scribe'
      : key.source === 'environment'
        ? 'from the DEEPGRAM_API_KEY environment variable'
        : key.source === 'detected'
          ? `found in ${shortPath(key.path)}`
          : 'found on this computer';
  return { configured: true, source: key.source, where };
}

/** What the notes model still lacks, from GET /api/settings → null when it is ready.
 *  The daemon's readiness names it as "<Provider> API key, for the notes (Settings › Providers)". */
export function notesNeed(settings) {
  const miss = (settings?.readiness?.missing || []).find((m) => /for the notes/.test(m));
  if (!miss) return null;
  const provider = miss.split(' API key')[0].trim() || 'notes model';
  return `Transcripts work now. Meeting notes and the Think out loud write-up also need a key for the notes model (${provider}). Add it in VX Scribe's settings (Settings › Providers); recordings made before then get their notes once it is saved.`;
}

function shortPath(p) {
  if (!p) return 'a shell profile';
  return String(p).replace(/^\/home\/[^/]+/, '~').replace(/^\/Users\/[^/]+/, '~');
}

/** Basic shape check before anything is sent: Deepgram keys are 40 hex characters today, but
 *  only reject what clearly is not a key (empty, spaces, too short). */
export function keyProblem(raw) {
  const k = (raw || '').trim();
  if (!k) return 'Paste your Deepgram API key first.';
  if (/\s/.test(k)) return 'That has spaces in it; paste only the key.';
  if (k.length < 20) return 'That is too short to be a Deepgram API key.';
  return null;
}

/** Plain text for a daemon answer to POST /api/providers/verify that was not 200. */
export function verifyHttpProblem(status, detail) {
  if (status === 404) return 'The VX Scribe app on this computer is older than this extension and cannot check keys. Update VX Scribe, then try again.';
  if (status === 401 || status === 403) return 'The VX Scribe app refused this extension. Pair again below.';
  return `The VX Scribe app answered ${status}${detail ? `: ${detail}` : ''}.`;
}

/** The daemon's answer to POST /api/providers/verify → { ok, saved, text, kind }.
 *  Anything but a 200 with { ok: boolean, message } is a problem in plain words; a daemon from
 *  before this route answers 404 ("unknown endpoint"). */
export function readVerify(status, body) {
  if (status !== 200) return { ok: false, saved: false, kind: 'error', text: verifyHttpProblem(status, body?.error) };
  if (!body || typeof body.ok !== 'boolean' || typeof body.message !== 'string') {
    return { ok: false, saved: false, kind: 'error', text: verifyHttpProblem(404) };
  }
  if (!body.ok) return { ok: false, saved: false, kind: 'error', text: body.message };
  return { ok: true, saved: Boolean(body.saved), kind: 'ok', text: `${body.message}${body.saved ? ' Saved in VX Scribe.' : ''}` };
}

/** Microphone test verdict from the loudest level seen (RMS, 0..1). */
export function micVerdict(peakRms) {
  if (!(peakRms > 0.0005)) return { ok: false, text: 'No sound reached the microphone. Check that the right input is selected in your system sound settings, and that it is not muted.' };
  if (peakRms < 0.01) return { ok: true, text: 'The microphone works but sounds quiet. Move closer or raise its input level in your system sound settings.' };
  return { ok: true, text: 'The microphone works.' };
}
