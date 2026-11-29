// The recording light: what the toolbar button (badge, icon, tooltip) shows. It is on only while
// the microphone is open for a recording, and off the moment Stop has released it (saving goes on
// in the background with the light off).

// The NewDawn.ai (ND-DS) alert red and amber, as in ui/vx-theme.css.
export const REC_COLOR = '#A33C2A';
export const WARN_COLOR = '#B88A2A';
export const IDLE_ICON = { 16: 'icons/icon16.png', 32: 'icons/icon32.png' };
export const REC_ICON = { 16: 'icons/rec16.png', 32: 'icons/rec32.png' };

/** Elapsed time since `fromIso` as m:ss, or h:mm:ss from an hour on. */
export function elapsed(fromIso, now = Date.now()) {
  const s = Math.max(0, Math.floor((now - Date.parse(fromIso)) / 1000));
  const two = (n) => String(n).padStart(2, '0');
  const h = Math.floor(s / 3600);
  const m = Math.floor(s / 60) % 60;
  return h > 0 ? `${h}:${two(m)}:${two(s % 60)}` : `${Math.floor(s / 60)}:${two(s % 60)}`;
}

/**
 * What the toolbar shows.
 * `active`: the stored activeSession (or null); `micOpen`: the recorder holds the microphone now.
 */
export function lightFor(active, micOpen) {
  // 'stopping' with the mic still open: Stop was pressed and the recorder is releasing it now.
  if (active && (active.state === 'recording' || active.state === 'stopping') && micOpen) {
    const what = active.mode === 'meeting' ? 'tab + microphone' : 'microphone';
    return { on: true, text: 'REC', color: REC_COLOR, icon: REC_ICON, title: `VX Scribe: RECORDING (${what})` };
  }
  if (active && active.state === 'interrupted') {
    return { on: false, text: '!', color: WARN_COLOR, icon: IDLE_ICON, title: 'VX Scribe: recording interrupted, not recording. Open to resume or save.' };
  }
  if (active && active.state === 'stopping') {
    return { on: false, text: '', color: WARN_COLOR, icon: IDLE_ICON, title: 'VX Scribe: stopped, saving the recording' };
  }
  return { on: false, text: '', color: REC_COLOR, icon: IDLE_ICON, title: 'VX Scribe' };
}
