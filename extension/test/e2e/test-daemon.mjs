// This checkout's `vxscribe serve` on its own port with its own config, data and state folders,
// so a test never touches the running vxscribe.service, its database or its recordings. The
// Deepgram key is found the way the real daemon finds it (DEEPGRAM_API_KEY in the environment or
// shell profile); notes use a provider with no key, so finished sessions wait instead of calling out.

import { spawn, execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync, readFileSync, openSync } from 'node:fs';
import { join } from 'node:path';
import net from 'node:net';

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function waitFor(fn, { timeout = 15000, every = 250, what = 'condition' } = {}) {
  const end = Date.now() + timeout;
  let last;
  while (Date.now() < end) {
    try {
      last = await fn();
      if (last) return last;
    } catch (err) {
      last = err;
    }
    await sleep(every);
  }
  throw new Error(`timed out waiting for ${what}${last instanceof Error ? `: ${last.message}` : ''}`);
}

export function portOpen(port) {
  return new Promise((res) => {
    const s = net.connect(port, '127.0.0.1');
    s.on('connect', () => (s.destroy(), res(true)));
    s.on('error', () => res(false));
  });
}

export class TestDaemon {
  /** `noKey`: the daemon finds no Deepgram key (env var removed, HOME without shell profiles).
   *  `llm`: the notes model as `{ vendor, model }` (default: a provider with no key). */
  constructor({ bin, work, port, noKey = false, llm = null }) {
    this.bin = bin;
    this.work = work;
    this.port = port;
    this.runs = 0;
    this.proc = null;
    this.dirs = {
      XDG_CONFIG_HOME: join(work, 'config'),
      XDG_DATA_HOME: join(work, 'data'),
      XDG_STATE_HOME: join(work, 'state'),
    };
    for (const d of Object.values(this.dirs)) mkdirSync(join(d, 'universal-vxscribe'), { recursive: true });
    this.env = { ...process.env, ...this.dirs, RUST_LOG: 'info,vx_app=debug' };
    if (noKey) {
      delete this.env.DEEPGRAM_API_KEY;
      this.env.HOME = join(work, 'home-without-profiles');
      mkdirSync(this.env.HOME, { recursive: true });
    }
    this.cfgDir = join(this.dirs.XDG_CONFIG_HOME, 'universal-vxscribe');
    writeFileSync(
      join(this.cfgDir, 'config.json'),
      JSON.stringify(
        {
          bind_addr: `127.0.0.1:${port}`,
          external_base_url: null,
          default_stt_vendor: 'deepgram',
          default_stt_model: 'nova-3',
          default_tts_vendor: 'deepgram',
          default_tts_model: 'aura-2-thalia-en',
          default_llm_vendor: llm?.vendor || 'anthropic',
          default_llm_model: llm?.model || 'claude-sonnet-4-5',
          default_audio_format: 'flac',
          sample_rate: 16000,
          auto_detect_meetings: false,
          auto_detect_speakerphone: false,
          bleed_window_sec: 1.5,
          bleed_jaccard: 0.6,
          default_profile: 'personal',
          work_domains: [],
          android_apk_path: null,
        },
        null,
        2,
      ),
    );
  }

  get logs() {
    return Array.from({ length: this.runs }, (_, i) => join(this.work, `daemon-${i + 1}.log`));
  }

  async start() {
    if (await portOpen(this.port)) throw new Error(`port ${this.port} is already in use`);
    this.runs += 1;
    const out = openSync(join(this.work, `daemon-${this.runs}.log`), 'a');
    this.proc = spawn(this.bin, ['serve', '--no-tray'], { env: this.env, stdio: ['ignore', out, out] });
    await waitFor(() => portOpen(this.port), { what: `daemon on ${this.port}`, timeout: 20000 });
    this.token = readFileSync(join(this.cfgDir, 'owner_token'), 'utf8').trim();
  }

  stop(signal = 'SIGTERM') {
    return new Promise((res) => {
      const p = this.proc;
      if (!p || p.exitCode !== null || p.signalCode) return res();
      p.once('exit', () => res());
      p.kill(signal);
    });
  }

  async api(path, init = {}) {
    const res = await fetch(`http://127.0.0.1:${this.port}${path}`, { ...init, headers: { Authorization: `Bearer ${this.token}` } });
    if (!res.ok) throw new Error(`${path}: HTTP ${res.status} ${await res.text()}`);
    return res;
  }

  deepgramConnections() {
    return this.logs.reduce((n, f) => n + readFileSync(f, 'utf8').split('Deepgram live stream connected').length - 1, 0);
  }
}

/** RMS of each channel of an audio file, decoded with ffmpeg (sox misreads seeks in these FLACs). */
export function channelRms(path, channels) {
  const pcm = execFileSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-i', path, '-f', 's16le', '-ac', String(channels), '-'], { maxBuffer: 256 << 20 });
  const sums = new Array(channels).fill(0);
  const n = pcm.length / 2 / channels;
  for (let i = 0; i < n; i++) for (let c = 0; c < channels; c++) sums[c] += (pcm.readInt16LE((i * channels + c) * 2) / 32768) ** 2;
  return sums.map((s) => Math.sqrt(s / n));
}
