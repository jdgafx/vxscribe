// Renders every VX Scribe icon from the three marks in crates/vx-app/assets/tray/*.svg (idle,
// recording, processing; NewDawn.ai ND-DS colours), so the tray, the web app, the extension and the
// Android app show the same mark:
//   tray     crates/vx-app/assets/tray/vxscribe-<state>-<16..64>.rgba  (raw straight-alpha RGBA)
//   web app  ui/icon.svg, ui/icon-192.png, ui/icon-512.png, ui/icon-maskable-512.png
//   extension extension/icons/icon{16,32,48,128}.png, rec{16,32}.png
//   android  android/app/src/main/res/mipmap-*/ic_launcher.png
// Needs Playwright's Chromium (rendering) and ImageMagick (`magick`, PNG to raw RGBA).
//   node scripts/render-icons.mjs
import { createRequire } from 'node:module';
import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync, mkdirSync, copyFileSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { homedir } from 'node:os';

const repo = join(dirname(fileURLToPath(import.meta.url)), '..');
const require = createRequire(process.env.PLAYWRIGHT_FROM || join(homedir(), 'dev/user-checks/package.json'));
const { chromium } = require('playwright');
const tray = join(repo, 'crates/vx-app/assets/tray');
const svg = (state) => readFileSync(join(tray, `vxscribe-${state}.svg`), 'utf8');

const browser = await chromium.launch();
const page = await browser.newPage();

async function png(markup, size, out, { pad = 0, bg = null } = {}) {
  const inner = size - 2 * pad;
  await page.setViewportSize({ width: size, height: size });
  await page.setContent(
    `<html><body style="margin:0;background:${bg || 'transparent'}"><div style="width:${size}px;height:${size}px;display:grid;place-items:center">` +
      markup.replace('<svg ', `<svg width="${inner}" height="${inner}" `) +
      '</div></body></html>',
  );
  mkdirSync(dirname(out), { recursive: true });
  await page.screenshot({ path: out, omitBackground: !bg, clip: { x: 0, y: 0, width: size, height: size } });
}

const tmp = join(repo, 'target', 'icon-render');
for (const state of ['idle', 'recording', 'processing']) {
  for (const size of [16, 22, 24, 32, 48, 64]) {
    const p = join(tmp, `${state}-${size}.png`);
    await png(svg(state), size, p);
    execFileSync('magick', [p, '-depth', '8', `rgba:${join(tray, `vxscribe-${state}-${size}.rgba`)}`]);
  }
}

copyFileSync(join(tray, 'vxscribe-idle.svg'), join(repo, 'ui/icon.svg'));
await png(svg('idle'), 192, join(repo, 'ui/icon-192.png'));
await png(svg('idle'), 512, join(repo, 'ui/icon-512.png'));
// Maskable: the mark inside the 80% safe zone on the ND night background.
await png(svg('idle'), 512, join(repo, 'ui/icon-maskable-512.png'), { pad: 64, bg: '#0C0C0B' });

for (const size of [16, 32, 48, 128]) await png(svg('idle'), size, join(repo, `extension/icons/icon${size}.png`));
for (const size of [16, 32]) await png(svg('recording'), size, join(repo, `extension/icons/rec${size}.png`));

const mipmaps = { mdpi: 48, hdpi: 72, xhdpi: 96, xxhdpi: 144, xxxhdpi: 192 };
for (const [dpi, size] of Object.entries(mipmaps)) {
  await png(svg('idle'), size, join(repo, `android/app/src/main/res/mipmap-${dpi}/ic_launcher.png`));
}

await browser.close();
writeFileSync(join(tmp, 'done'), new Date().toISOString());
console.log('icons rendered');
