// Live view of the transcript: final pieces from the daemon plus the latest interim words per
// channel, read as paragraphs (same speaker, less than 2 s apart) in time order.

export const MERGE_GAP_SEC = 2.0;

export function stamp(sec) {
  const t = Math.max(0, Math.floor(sec));
  const h = Math.floor(t / 3600);
  const m = Math.floor(t / 60) % 60;
  const s = t % 60;
  const two = (n) => String(n).padStart(2, '0');
  return h > 0 ? `${two(h)}:${two(m)}:${two(s)}` : `${two(m)}:${two(s)}`;
}

export class LiveTranscript {
  constructor() {
    this.finals = [];
    this.interim = new Map(); // channel -> pieces
  }

  reset(finals = []) {
    this.finals = finals.slice();
    this.interim.clear();
  }

  apply(msg) {
    if (msg.type !== 'transcript') return;
    const pieces = (msg.pieces || []).filter((p) => p.text && p.text.trim());
    if (msg.final) {
      this.finals.push(...pieces);
      this.interim.delete(msg.channel);
    } else {
      this.interim.set(msg.channel, pieces);
    }
  }

  /** Paragraphs: [{ label, start, end, text, interim }] sorted by start. */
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

  speakers() {
    return [...new Set(this.finals.map((p) => p.label))];
  }
}
