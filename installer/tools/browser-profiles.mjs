#!/usr/bin/env node
// Browser profiles for the VX Scribe installers (install.sh and install.ps1).
//
//   node browser-profiles.mjs list  [--tsv|--json] [--ext <folder>] [--dir <user-data-dir>]...
//   node browser-profiles.mjs check --dir <user-data-dir> --profile <dir> [--ext <folder>] [--wait <s>]
//   node browser-profiles.mjs open  --dir <user-data-dir> --profile <dir> [--dry-run]
//
// list   finds every Chromium-family user-data-dir (Chrome stable/beta/dev/canary, Chromium
//        including snap and flatpak, Brave, Edge, Vivaldi, any folder a running browser was
//        started with --user-data-dir, and custom folders such as ~/.chrome-*), reads each
//        "Local State" profile.info_cache and prints one line per profile. Read-only.
// check  reads the profile's Preferences / Secure Preferences (read-only) and says whether
//        VX Scribe is loaded and enabled. Exit 0 enabled, 1 not loaded, 2 loaded but switched
//        off, 3 loaded only for this browser session (a DevTools load, gone at the next start).
// open   brings up that profile so the user can click Load unpacked. When the browser is already
//        running with a DevTools port and that port belongs to this profile, chrome://extensions
//        opens there and Developer mode is switched on through the page's own API (what the
//        switch does). Otherwise the browser is started with --profile-directory (a running
//        browser takes this as "open a window in that profile"); the user types
//        chrome://extensions there, because Chrome ignores chrome:// addresses given on its
//        command line (seen on Chrome 158).
//
// Chrome does not let a script install an extension that is not from the Chrome Web Store:
// Load unpacked is the user's click. Nothing here writes Preferences or any profile file.

import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

export const EXTENSION_ID = 'ceoaaengebmlofhfbgihcbcpbpjoemak';
// Set on extensions loaded through DevTools (Extensions.loadUnpacked); Chrome drops them at the
// next start (observed on Chrome 158).
const DEVTOOLS_LOAD_FLAG = 1 << 15;

const HOME = os.homedir();
const PLATFORM = process.platform;

// ------------------------------------------------------------------------------- arguments
function parseArgs(argv) {
  const out = { _: [], dir: [] };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith('--')) { out._.push(a); continue; }
    const [k, inline] = a.slice(2).split(/=(.*)/s, 2);
    if (['tsv', 'json', 'dry-run'].includes(k)) { out[k] = true; continue; }
    const v = inline !== undefined ? inline : argv[++i];
    if (v === undefined) throw new Error(`--${k} needs a value`);
    if (k === 'dir') out.dir.push(v); else out[k] = v;
  }
  return out;
}

// ------------------------------------------------------------------------- known browsers
function exists(p) { try { fs.accessSync(p); return true; } catch { return false; } }
function isExe(p) { try { fs.accessSync(p, fs.constants.X_OK); return fs.statSync(p).isFile(); } catch { return false; } }
function which(name) {
  for (const d of (process.env.PATH || '').split(path.delimiter)) {
    if (!d) continue;
    for (const ext of PLATFORM === 'win32' ? ['.exe', ''] : ['']) {
      const p = path.join(d, name + ext);
      if (isExe(p) || (PLATFORM === 'win32' && exists(p))) return p;
    }
  }
  return null;
}
function firstBin(cands) {
  for (const c of cands) {
    if (!c) continue;
    if (path.isAbsolute(c)) { if (PLATFORM === 'win32' ? exists(c) : isExe(c)) return c; }
    else { const w = which(c); if (w) return w; }
  }
  return null;
}

// Each entry: browser name, its default user-data-dir, how to start it, and the sandbox it runs in
// (snap and flatpak browsers cannot read ~/.local, so they load a copy of the extension).
function knownBrowsers() {
  const list = [];
  const add = (browser, dir, bins, extra = {}) => list.push({ browser, dir, bins, sandbox: 'none', ...extra });
  if (PLATFORM === 'linux') {
    const cfg = process.env.XDG_CONFIG_HOME || path.join(HOME, '.config');
    add('Google Chrome', path.join(cfg, 'google-chrome'), ['/opt/google/chrome/chrome', 'google-chrome-stable', 'google-chrome']);
    add('Google Chrome Beta', path.join(cfg, 'google-chrome-beta'), ['/opt/google/chrome-beta/chrome', 'google-chrome-beta']);
    add('Google Chrome Dev', path.join(cfg, 'google-chrome-unstable'), ['/opt/google/chrome-unstable/chrome', 'google-chrome-unstable']);
    add('Google Chrome Canary', path.join(cfg, 'google-chrome-canary'), ['/opt/google/chrome-canary/chrome', 'google-chrome-canary']);
    add('Chromium', path.join(cfg, 'chromium'), ['/usr/lib/chromium/chromium', '/usr/lib64/chromium-browser/chromium-browser', 'chromium', 'chromium-browser']);
    add('Brave', path.join(cfg, 'BraveSoftware/Brave-Browser'), ['/opt/brave.com/brave/brave', 'brave-browser', 'brave']);
    add('Brave Beta', path.join(cfg, 'BraveSoftware/Brave-Browser-Beta'), ['brave-browser-beta']);
    add('Brave Nightly', path.join(cfg, 'BraveSoftware/Brave-Browser-Nightly'), ['brave-browser-nightly']);
    add('Microsoft Edge', path.join(cfg, 'microsoft-edge'), ['/opt/microsoft/msedge/msedge', 'microsoft-edge-stable', 'microsoft-edge']);
    add('Microsoft Edge Beta', path.join(cfg, 'microsoft-edge-beta'), ['microsoft-edge-beta']);
    add('Microsoft Edge Dev', path.join(cfg, 'microsoft-edge-dev'), ['microsoft-edge-dev']);
    add('Vivaldi', path.join(cfg, 'vivaldi'), ['/opt/vivaldi/vivaldi', 'vivaldi-stable', 'vivaldi']);
    add('Vivaldi Snapshot', path.join(cfg, 'vivaldi-snapshot'), ['vivaldi-snapshot']);
    const snap = (name, sub, browser) => add(browser, path.join(HOME, 'snap', name, sub), [`/snap/bin/${name}`],
      { sandbox: 'snap', extDir: path.join(HOME, 'snap', name, 'common', 'vxscribe-extension'), defaultDir: true });
    snap('chromium', 'common/chromium', 'Chromium (snap)');
    snap('brave', 'current/.config/BraveSoftware/Brave-Browser', 'Brave (snap)');
    const flat = (app, sub, browser) => add(browser, path.join(HOME, '.var/app', app, 'config', sub), [],
      { sandbox: 'flatpak', flatpak: app, extDir: path.join(HOME, '.var/app', app, 'vxscribe-extension'), defaultDir: true });
    flat('org.chromium.Chromium', 'chromium', 'Chromium (flatpak)');
    flat('io.github.ungoogled_software.ungoogled_chromium', 'chromium', 'Ungoogled Chromium (flatpak)');
    flat('com.google.Chrome', 'google-chrome', 'Google Chrome (flatpak)');
    flat('com.google.ChromeDev', 'google-chrome-unstable', 'Google Chrome Dev (flatpak)');
    flat('com.brave.Browser', 'BraveSoftware/Brave-Browser', 'Brave (flatpak)');
    flat('com.microsoft.Edge', 'microsoft-edge', 'Microsoft Edge (flatpak)');
    flat('com.vivaldi.Vivaldi', 'vivaldi', 'Vivaldi (flatpak)');
  } else if (PLATFORM === 'darwin') {
    const as = path.join(HOME, 'Library/Application Support');
    const app = (n, exe) => [`/Applications/${n}.app/Contents/MacOS/${exe || n}`, path.join(HOME, `Applications/${n}.app/Contents/MacOS/${exe || n}`)];
    add('Google Chrome', path.join(as, 'Google/Chrome'), app('Google Chrome'));
    add('Google Chrome Beta', path.join(as, 'Google/Chrome Beta'), app('Google Chrome Beta'));
    add('Google Chrome Dev', path.join(as, 'Google/Chrome Dev'), app('Google Chrome Dev'));
    add('Google Chrome Canary', path.join(as, 'Google/Chrome Canary'), app('Google Chrome Canary'));
    add('Chromium', path.join(as, 'Chromium'), app('Chromium'));
    add('Brave', path.join(as, 'BraveSoftware/Brave-Browser'), app('Brave Browser'));
    add('Brave Beta', path.join(as, 'BraveSoftware/Brave-Browser-Beta'), app('Brave Browser Beta'));
    add('Microsoft Edge', path.join(as, 'Microsoft Edge'), app('Microsoft Edge'));
    add('Microsoft Edge Beta', path.join(as, 'Microsoft Edge Beta'), app('Microsoft Edge Beta'));
    add('Vivaldi', path.join(as, 'Vivaldi'), app('Vivaldi'));
  } else if (PLATFORM === 'win32') {
    const la = process.env.LOCALAPPDATA || path.join(HOME, 'AppData/Local');
    const pf = process.env.ProgramFiles || 'C:\\Program Files';
    const pf86 = process.env['ProgramFiles(x86)'] || 'C:\\Program Files (x86)';
    const inst = (rel) => [path.join(pf, rel), path.join(pf86, rel), path.join(la, rel)];
    add('Google Chrome', path.join(la, 'Google/Chrome/User Data'), inst('Google/Chrome/Application/chrome.exe'));
    add('Google Chrome Beta', path.join(la, 'Google/Chrome Beta/User Data'), inst('Google/Chrome Beta/Application/chrome.exe'));
    add('Google Chrome Dev', path.join(la, 'Google/Chrome Dev/User Data'), inst('Google/Chrome Dev/Application/chrome.exe'));
    add('Google Chrome Canary', path.join(la, 'Google/Chrome SxS/User Data'), inst('Google/Chrome SxS/Application/chrome.exe'));
    add('Chromium', path.join(la, 'Chromium/User Data'), inst('Chromium/Application/chrome.exe'));
    add('Brave', path.join(la, 'BraveSoftware/Brave-Browser/User Data'), inst('BraveSoftware/Brave-Browser/Application/brave.exe'));
    add('Microsoft Edge', path.join(la, 'Microsoft/Edge/User Data'), inst('Microsoft/Edge/Application/msedge.exe'));
    add('Microsoft Edge Beta', path.join(la, 'Microsoft/Edge Beta/User Data'), inst('Microsoft/Edge Beta/Application/msedge.exe'));
    add('Vivaldi', path.join(la, 'Vivaldi/User Data'), inst('Vivaldi/Application/vivaldi.exe'));
  }
  for (const b of list) if (b.sandbox === 'none') b.defaultDir = true;
  return list;
}

// ------------------------------------------------------------------------ running browsers
// One record per running browser process (not its helper processes): exe, user-data-dir (or
// null for the browser's default folder), DevTools port, profile it was started with.
function runningBrowsers() {
  const cmdlines = [];
  try {
    if (PLATFORM === 'linux') {
      for (const pid of fs.readdirSync('/proc')) {
        if (!/^\d+$/.test(pid)) continue;
        let argv, exe;
        try {
          argv = fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').filter(Boolean);
          exe = fs.readlinkSync(`/proc/${pid}/exe`);
        } catch { continue; }
        // Chrome rewrites its process title into one space-joined string: split it at " --".
        if (argv.length === 1 && argv[0].includes(' --')) argv = argv[0].split(/ (?=--)/);
        cmdlines.push({ pid: Number(pid), exe, argv });
      }
    } else if (PLATFORM === 'darwin') {
      const out = execFileSync('ps', ['-axww', '-o', 'pid=,command='], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
      for (const line of out.split('\n')) {
        const m = line.match(/^\s*(\d+)\s+(.*)$/);
        if (!m) continue;
        // The executable path has spaces ("Google Chrome.app"); flags start at " --".
        const parts = m[2].split(/ (?=--)/);
        cmdlines.push({ pid: Number(m[1]), exe: parts[0], argv: parts });
      }
    } else if (PLATFORM === 'win32') {
      const ps = "Get-CimInstance Win32_Process -Filter \"Name='chrome.exe' or Name='msedge.exe' or Name='brave.exe' or Name='vivaldi.exe'\" | ForEach-Object { \"$($_.ProcessId)`t$($_.ExecutablePath)`t$($_.CommandLine)\" }";
      const out = execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', ps], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
      for (const line of out.split(/\r?\n/)) {
        const [pid, exe, cmd] = line.split('\t');
        if (!cmd) continue;
        const argv = cmd.match(/(?:[^\s"]+|"[^"]*")+/g).map((a) => a.replace(/"/g, ''));
        cmdlines.push({ pid: Number(pid), exe, argv });
      }
    }
  } catch { /* no process list: running state is only informational */ }
  const out = [];
  const browserExe = /(\/chrome|\/chromium|\/chromium-browser|\/brave|\/msedge|\/vivaldi-bin|\/vivaldi|Google Chrome[^/]*|Chromium|Brave Browser[^/]*|Microsoft Edge[^/]*|Vivaldi|\\chrome\.exe|\\msedge\.exe|\\brave\.exe|\\vivaldi\.exe)$/i;
  for (const c of cmdlines) {
    if (!browserExe.test(c.exe)) continue;
    if (c.argv.some((a) => a.startsWith('--type='))) continue;   // renderer, GPU, utility ...
    const flag = (n) => { const a = c.argv.find((x) => x.startsWith(`--${n}=`)); return a ? a.slice(n.length + 3) : null; };
    const port = parseInt(flag('remote-debugging-port') || '', 10) || null;
    // From a one-string title the last flag still carries the URLs after it ("--user-data-dir=/x
    // about:blank"): drop trailing words until the folder has a Local State.
    let dir = flag('user-data-dir');
    if (dir && !exists(path.join(dir, 'Local State'))) {
      const words = dir.split(' ');
      while (words.length > 1 && !exists(path.join(words.join(' '), 'Local State'))) words.pop();
      if (exists(path.join(words.join(' '), 'Local State'))) dir = words.join(' ');
    }
    const headless = c.argv.some((a) => a === '--headless' || a.startsWith('--headless='));
    out.push({ pid: c.pid, exe: c.exe, dir, port, headless });
  }
  return out;
}

// Linux and macOS: SingletonLock is a symlink "<host>-<pid>" while the browser runs.
function lockPid(dir) {
  try {
    const t = fs.readlinkSync(path.join(dir, 'SingletonLock'));
    const i = t.lastIndexOf('-');
    if (t.slice(0, i) !== os.hostname()) return null;
    const pid = Number(t.slice(i + 1));
    process.kill(pid, 0);
    return pid;
  } catch { return null; }
}
function windowsLocked(dir) {
  const f = path.join(dir, 'lockfile');
  if (!exists(f)) return false;
  try { fs.closeSync(fs.openSync(f, 'r+')); return false; } catch { return true; }
}

function samePath(a, b) {
  const n = (p) => { try { p = fs.realpathSync(p); } catch { p = path.resolve(p); } return PLATFORM === 'win32' ? p.toLowerCase() : p; };
  return n(a) === n(b);
}

// ------------------------------------------------------------------------------- the scan
function readJson(p) { try { return JSON.parse(fs.readFileSync(p, 'utf8')); } catch { return null; } }

function customDirCandidates() {
  if (PLATFORM === 'win32') return [];
  const out = [];
  const roots = [HOME, path.join(HOME, '.config')];
  for (const root of roots) {
    let names = [];
    try { names = fs.readdirSync(root); } catch { continue; }
    for (const n of names) {
      if (/^\.?(chrome|chromium|brave|edge|vivaldi)[-_.]/i.test(n) || /^\.?(chrome|chromium)-?data$/i.test(n)) out.push(path.join(root, n));
    }
  }
  return out;
}

export function vxState(dir, profile, extDir) {
  let entry = null;
  for (const f of ['Secure Preferences', 'Preferences']) {
    const j = readJson(path.join(dir, profile, f));
    const e = j?.extensions?.settings?.[EXTENSION_ID];
    if (e && (e.path || e.location !== undefined)) { entry = { ...(entry || {}), ...e }; }
  }
  if (!entry) return { state: 'no' };
  const flags = Number(entry.creation_flags) || 0;
  const reasons = Array.isArray(entry.disable_reasons) ? entry.disable_reasons.length : Number(entry.disable_reasons) || 0;
  let state = 'enabled';
  if (flags & DEVTOOLS_LOAD_FLAG) state = 'session';
  else if (reasons || entry.state === 0) state = 'disabled';
  let loadedFrom = entry.path || '';
  if (loadedFrom && !path.isAbsolute(loadedFrom)) loadedFrom = path.join(dir, profile, 'Extensions', loadedFrom);
  const otherFolder = !!(extDir && loadedFrom && !samePath(loadedFrom, extDir));
  return { state, loadedFrom, otherFolder };
}

export function scan({ extDir = '', extraDirs = [] } = {}) {
  const known = knownBrowsers();
  const running = runningBrowsers();
  const dirs = new Map();   // path -> record
  const addDir = (dir, info) => {
    if (!dir || !exists(path.join(dir, 'Local State'))) return;
    for (const [k, v] of dirs) if (samePath(k, dir)) { if (info.explicit) v.explicit = true; return; }
    dirs.set(dir, info);
  };
  for (const b of known) addDir(b.dir, { ...b });
  const guessBin = () => process.env.VX_CHROME_BIN || firstBin(known.filter((b) => b.sandbox === 'none' && b.browser.startsWith('Google Chrome')).flatMap((b) => b.bins))
    || firstBin(known.filter((b) => b.sandbox === 'none').flatMap((b) => b.bins));
  // A custom folder is named after the browser that runs it (or would start it).
  const customFor = (dir, exe) => {
    const prog = exe || guessBin();
    const k = prog && known.find((b) => b.sandbox === 'none' && (b.bins.includes(prog) || firstBin(b.bins) === prog));
    return { browser: k ? k.browser : 'Chrome', custom: true, dir, bins: exe ? [exe] : [], sandbox: 'none' };
  };
  const customs = new Map();
  // Folders of running browsers (not headless ones: nobody can click Load unpacked there).
  // VX_PROFILES_NO_PROCESS_DIRS=1 (the installer tests): only folders under HOME and --dir.
  if (process.env.VX_PROFILES_NO_PROCESS_DIRS !== '1') {
    for (const r of running) if (r.dir && !r.headless) customs.set(path.resolve(r.dir), r.exe);
  }
  for (const d of customDirCandidates()) if (!customs.has(d)) customs.set(d, null);
  for (const d of extraDirs) if (!customs.has(path.resolve(d))) customs.set(path.resolve(d), null);
  for (const d of [...customs.keys()].sort()) addDir(d, customFor(d, customs.get(d)));

  const rows = [];
  for (const [dir, b] of dirs) {
    const st = readJson(path.join(dir, 'Local State'));
    const cache = st?.profile?.info_cache || {};
    // The process that has this folder open: by --user-data-dir, or (no flag) the default folder.
    const proc = running.find((r) => (r.dir ? samePath(r.dir, dir) : (b.defaultDir && !b.custom && firstBin(b.bins) && samePath(r.exe, firstBin(b.bins)))));
    const pid = PLATFORM === 'win32' ? (windowsLocked(dir) ? proc?.pid || -1 : null) : lockPid(dir);
    let port = proc?.port || null;
    if (!port) {
      const dap = (() => { try { return fs.readFileSync(path.join(dir, 'DevToolsActivePort'), 'utf8').split('\n')[0].trim(); } catch { return ''; } })();
      if (pid && /^\d+$/.test(dap)) port = Number(dap);
      if (!port && pid && process.env.VX_CHROME_CDP_PORT && process.env.VX_CHROME_USER_DATA_DIR && samePath(process.env.VX_CHROME_USER_DATA_DIR, dir)) port = Number(process.env.VX_CHROME_CDP_PORT);
    }
    const bin = (proc && proc.exe && (PLATFORM === 'win32' || isExe(proc.exe)) ? proc.exe : null)
      || firstBin(b.bins) || (b.custom ? guessBin() : null);
    const profiles = Object.keys(cache).sort((x, y) => (x === 'Default' ? -1 : y === 'Default' ? 1 : x.localeCompare(y, 'en', { numeric: true })));
    for (const profile of profiles) {
      const info = cache[profile] || {};
      const ext = b.extDir || extDir;
      const vx = vxState(dir, profile, ext);
      rows.push({
        browser: b.browser + (b.custom ? ' (custom folder)' : ''),
        sandbox: b.sandbox,
        flatpak: b.flatpak || '',
        dir,
        profile,
        name: info.name || profile,
        account: info.user_name || '',
        signedIn: !!(info.user_name || info.gaia_id),
        vx: vx.state,
        vxFolder: vx.loadedFrom || '',
        vxOtherFolder: !!vx.otherFolder,
        running: !!pid,
        cdpPort: pid ? port : null,
        bin: bin || '',
        defaultDir: !!b.defaultDir && !b.custom,
        extDir: ext,
      });
    }
  }
  return rows;
}

// ------------------------------------------------------------------------ DevTools helpers
async function cdpConnect(wsUrl) {
  if (typeof WebSocket !== 'function') throw new Error('this Node has no WebSocket (Node 22 or newer has one)');
  const ws = new WebSocket(wsUrl);
  await new Promise((res, rej) => { ws.addEventListener('open', res, { once: true }); ws.addEventListener('error', () => rej(new Error('DevTools connection failed')), { once: true }); });
  let id = 0; const waits = new Map();
  ws.addEventListener('message', (e) => {
    const m = JSON.parse(e.data);
    if (m.id && waits.has(m.id)) { const w = waits.get(m.id); waits.delete(m.id); m.error ? w.rej(new Error(m.error.message)) : w.res(m.result); }
  });
  const send = (method, params = {}, sessionId) => new Promise((res, rej) => {
    const n = ++id; waits.set(n, { res, rej });
    ws.send(JSON.stringify({ id: n, method, params, ...(sessionId ? { sessionId } : {}) }));
    setTimeout(() => { if (waits.has(n)) { waits.delete(n); rej(new Error(`${method} timed out`)); } }, 10000);
  });
  return { send, close: () => ws.close() };
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function evaluate(send, sessionId, expression) {
  const r = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }, sessionId);
  if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || 'page script failed');
  return r.result?.value;
}
async function waitFor(send, sessionId, expression, ms = 8000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    try { if (await evaluate(send, sessionId, expression)) return true; } catch { /* page still loading */ }
    await sleep(200);
  }
  return false;
}

const DEVMODE_ON = `new Promise((r) => chrome.developerPrivate.updateProfileConfiguration({ inDeveloperMode: true },
  () => r(chrome.runtime.lastError ? chrome.runtime.lastError.message : 'ok')))`;
const DEVMODE_GET = `new Promise((r) => chrome.developerPrivate.getProfileConfiguration((c) => r(!!c.inDeveloperMode)))`;

// Open chrome://extensions in the browser behind `port`, if the browser's own profile is this one.
async function openOverDevTools(port, dir, profile) {
  const ver = await (await fetch(`http://127.0.0.1:${port}/json/version`, { signal: AbortSignal.timeout(3000) })).json();
  const { send, close } = await cdpConnect(ver.webSocketDebuggerUrl);
  try {
    // A hidden chrome://version page says which profile the DevTools port's browser runs.
    const probe = await send('Target.createTarget', { url: 'chrome://version/', hidden: true, background: true });
    let profilePath = '';
    try {
      const { sessionId } = await send('Target.attachToTarget', { targetId: probe.targetId, flatten: true });
      await waitFor(send, sessionId, `!!document.getElementById('profile_path')?.textContent`, 5000);
      profilePath = await evaluate(send, sessionId, `document.getElementById('profile_path').textContent`);
    } finally { await send('Target.closeTarget', { targetId: probe.targetId }).catch(() => {}); }
    if (!profilePath || !samePath(profilePath, path.join(dir, profile))) return { opened: false, why: `DevTools port ${port} belongs to ${profilePath || 'another profile'}` };
    const page = await send('Target.createTarget', { url: 'chrome://extensions/' });
    const { sessionId } = await send('Target.attachToTarget', { targetId: page.targetId, flatten: true });
    await send('Target.activateTarget', { targetId: page.targetId }).catch(() => {});
    let devMode = 'unknown';
    if (await waitFor(send, sessionId, `!!(window.chrome && chrome.developerPrivate)`)) {
      const was = await evaluate(send, sessionId, DEVMODE_GET);
      if (was) devMode = 'already on';
      else devMode = (await evaluate(send, sessionId, DEVMODE_ON)) === 'ok' && (await evaluate(send, sessionId, DEVMODE_GET)) ? 'turned on' : 'could not turn on';
    }
    await send('Target.detachFromTarget', { sessionId }).catch(() => {});
    return { opened: true, how: `DevTools port ${port}`, devMode };
  } finally { close(); }
}

function launchArgs(row) {
  const args = [];
  // The browser's own folder needs no --user-data-dir (and a sandboxed browser sees it as its own).
  if (!row.defaultDir) args.push(`--user-data-dir=${row.dir}`);
  // No address: Chrome ignores chrome://extensions on its command line and opens a new tab.
  args.push(`--profile-directory=${row.profile}`);
  if (row.sandbox === 'flatpak') return { cmd: 'flatpak', args: ['run', row.flatpak, ...args] };
  return { cmd: row.bin, args };
}

// ------------------------------------------------------------------------------- commands
function findRow(rows, dir, profile) {
  return rows.find((r) => samePath(r.dir, dir) && r.profile === profile);
}

// TSV for the shell: no tabs or newlines inside a field, and "-" for an empty one (bash's read
// would merge two tabs in a row).
function clean(s) { const v = String(s ?? '').replace(/[\t\r\n]+/g, ' ').trim(); return v === '' ? '-' : v; }

async function main() {
  const a = parseArgs(process.argv.slice(2));
  const cmd = a._[0];
  if (cmd === 'list') {
    const rows = scan({ extDir: a.ext || '', extraDirs: a.dir });
    if (a.json) { process.stdout.write(JSON.stringify(rows, null, 2) + '\n'); return 0; }
    if (a.tsv) {
      // n, browser, sandbox, dir, profile, name, account, vx, running, cdp port, ext folder, vx folder
      rows.forEach((r, i) => process.stdout.write([i + 1, r.browser, r.sandbox, r.dir, r.profile, r.name, r.account,
        r.vx + (r.vxOtherFolder ? '-other-folder' : ''), r.running ? 'running' : '-', r.cdpPort || '-', r.extDir, r.vxFolder || '-'].map(clean).join('\t') + '\n'));
      return 0;
    }
    if (!rows.length) { console.log('No Chrome, Chromium, Brave, Edge or Vivaldi profiles found.'); return 0; }
    rows.forEach((r, i) => console.log(`${String(i + 1).padStart(3)}. ${r.browser} · ${r.name} [${r.profile}] · ${r.signedIn ? r.account : 'not signed in'} · VX: ${r.vx}${r.running ? ' · running' : ''}${r.cdpPort ? ` (DevTools ${r.cdpPort})` : ''}\n       ${r.dir}`));
    return 0;
  }
  if (cmd === 'check') {
    if (!a.dir[0] || !a.profile) throw new Error('check needs --dir and --profile');
    const wait = Number(a.wait || 0);
    const end = Date.now() + wait * 1000;
    let st;
    for (;;) {
      st = vxState(a.dir[0], a.profile, a.ext || '');
      if (st.state === 'enabled' || Date.now() >= end) break;
      await sleep(1000);
    }
    const say = { enabled: 'VX Scribe is loaded and switched on', no: 'VX Scribe is not loaded in this profile',
      disabled: 'VX Scribe is loaded but switched off (turn it on in chrome://extensions)',
      session: 'VX Scribe is loaded for this browser session only (a DevTools load); Chrome drops it at the next start' }[st.state];
    console.log(say + (st.otherFolder ? ` (from ${st.loadedFrom}, not ${a.ext})` : ''));
    return { enabled: 0, no: 1, disabled: 2, session: 3 }[st.state];
  }
  if (cmd === 'open') {
    if (!a.dir[0] || !a.profile) throw new Error('open needs --dir and --profile');
    const rows = scan({ extraDirs: a.dir });
    const row = findRow(rows, a.dir[0], a.profile);
    if (!row) throw new Error(`no profile "${a.profile}" in ${a.dir[0]}`);
    if (row.running && row.cdpPort) {
      if (a['dry-run']) { console.log(`would open chrome://extensions over DevTools port ${row.cdpPort} and turn Developer mode on`); return 0; }
      try {
        const r = await openOverDevTools(row.cdpPort, row.dir, row.profile);
        if (r.opened) { console.log(`opened chrome://extensions over ${r.how}; Developer mode: ${r.devMode}`); return 0; }
        console.log(`${r.why}; opening a window in this profile instead`);
      } catch (e) { console.log(`DevTools port ${row.cdpPort} did not answer (${e.message}); opening a window in this profile instead`); }
    }
    const { cmd: exe, args } = launchArgs(row);
    if (!exe) { console.log('browser program not found: open this profile yourself and go to chrome://extensions'); return 2; }
    if (a['dry-run']) { console.log(`would run: ${[exe, ...args].map((x) => (/\s/.test(x) ? JSON.stringify(x) : x)).join(' ')}`); return 0; }
    const child = spawn(exe, args, { detached: true, stdio: 'ignore', windowsHide: false });
    const started = await new Promise((res) => { child.once('spawn', () => res(null)); child.once('error', (e) => res(e)); });
    if (started) { console.log(`could not start ${exe} (${started.message}): open this profile yourself and go to chrome://extensions`); return 2; }
    // A browser that dies at once (no display, a locked folder) did not open anything.
    const early = await new Promise((res) => { const t = setTimeout(() => res(null), 1500); child.once('exit', (code) => { clearTimeout(t); res(code); }); });
    child.unref();
    if (early !== null && early !== 0) { console.log(`${exe} stopped at once (exit ${early}): open this profile yourself and go to chrome://extensions`); return 2; }
    console.log(`opened a ${row.browser} window in this profile (${row.running ? 'new window in the running browser' : 'started the browser'}): type chrome://extensions in its address bar`);
    return 0;
  }
  console.error('usage: browser-profiles.mjs list|check|open ... (see the top of this file)');
  return 64;
}

if (import.meta.url === `file://${process.argv[1]}` || process.argv[1]?.endsWith('browser-profiles.mjs')) {
  main().then((code) => process.exit(code ?? 0), (e) => { console.error(`browser-profiles: ${e.message}`); process.exit(70); });
}
