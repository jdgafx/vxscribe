// Build: check the manifest and every file it and the pages reference, then copy the runtime
// files (no tests, no scripts) to dist/, which is what gets loaded unpacked.
import { readFileSync, rmSync, mkdirSync, cpSync, existsSync, readdirSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createHash } from 'node:crypto';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const dist = join(root, 'dist');
const manifest = JSON.parse(readFileSync(join(root, 'manifest.json'), 'utf8'));
const problems = [];
const need = (rel, why) => existsSync(join(root, rel)) || problems.push(`${rel} (${why}) is missing`);

if (manifest.manifest_version !== 3) problems.push('manifest_version must be 3');
need(manifest.background.service_worker, 'service worker');
need(manifest.action.default_popup, 'popup');
need(manifest.side_panel.default_path, 'side panel');
need(manifest.options_page, 'options page');
for (const p of Object.values(manifest.icons)) need(p, 'icon');
// The theme shared with the dashboard and the phone app; styles.css imports it as vx-theme.css.
const theme = join(root, '..', 'ui', 'vx-theme.css');
if (!existsSync(theme)) problems.push('../ui/vx-theme.css (the shared theme) is missing');
for (const f of ['offscreen.html', 'offscreen.js', 'capture-worklet.js', 'permission.html', 'welcome.html', 'welcome.js', 'icons/rec16.png', 'icons/rec32.png']) need(f, 'runtime');

// Every relative import / src / href in the runtime files must exist.
const runtime = ['.', 'lib'].flatMap((d) => readdirSync(join(root, d)).filter((f) => /\.(js|html)$/.test(f)).map((f) => join(d, f)));
for (const file of runtime) {
  const text = readFileSync(join(root, file), 'utf8');
  for (const m of text.matchAll(/(?:from\s+'|import\s+'|src="|href=")(\.{0,2}\/?[\w./-]+\.(?:js|css|png|html))/g)) {
    const target = join(dirname(file), m[1]);
    need(target, `referenced by ${file}`);
  }
}
const id = [...createHash('sha256').update(Buffer.from(manifest.key, 'base64')).digest('hex').slice(0, 32)]
  .map((c) => String.fromCharCode(97 + parseInt(c, 16)))
  .join('');
if (id !== 'ceoaaengebmlofhfbgihcbcpbpjoemak') problems.push(`manifest key gives extension id ${id}, but the daemon trusts ceoaaengebmlofhfbgihcbcpbpjoemak`);

if (problems.length) {
  console.error(`build failed:\n- ${problems.join('\n- ')}`);
  process.exit(1);
}
rmSync(dist, { recursive: true, force: true });
mkdirSync(dist);
for (const entry of ['manifest.json', 'icons', 'lib', ...readdirSync(root).filter((f) => /\.(js|html|css)$/.test(f))]) {
  cpSync(join(root, entry), join(dist, entry), { recursive: true });
}
cpSync(theme, join(dist, 'vx-theme.css'));
console.log(`built ${dist} (extension id ${id}, version ${manifest.version})`);
