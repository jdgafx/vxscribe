// Draw the arrows on the wizard screenshots with ImageMagick.
//
//   node installer/tools/annotate-screenshots.cjs <capture-dir> <assets-dir>
//
// Reads raw-toolbar.png and rects.json (from capture-screenshots.cjs) and writes
//   01-developer-mode.png  right half of the toolbar, arrow at the Developer mode switch
//   02-load-unpacked.png   left half of the toolbar, arrow at the Load unpacked button
'use strict';
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const [captureDir, assetsDir] = process.argv.slice(2);
if (!captureDir || !assetsDir) {
  console.error('usage: node annotate-screenshots.cjs <capture-dir> <assets-dir>');
  process.exit(2);
}
const rects = JSON.parse(fs.readFileSync(path.join(captureDir, 'rects.json'), 'utf8'));
const raw = path.join(captureDir, 'raw-toolbar.png');
const magick = ['magick', 'convert'].find((c) => spawnSync(c, ['-version']).status === 0);
if (!magick) throw new Error('ImageMagick (magick or convert) is required');

const s = rects.dpr;
const fullW = Math.round(rects.toolbar.width * s);
const stripH = Math.round((rects.toolbar.y + rects.toolbar.height) * s);
const halfW = Math.round(fullW / 2);
const bandH = 200; // caption band under the strip
const RED = '#ff4d4f';
const BG = '#191b1f';
const font = ['/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf', '/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf']
  .find((f) => fs.existsSync(f));

// Arrow from (x1,y1) to the tip (x2,y2): a thick shaft plus a filled head.
function arrow(x1, y1, x2, y2) {
  const a = Math.atan2(y2 - y1, x2 - x1);
  const len = 46;
  const spread = 0.5;
  const back = (d, off) => [x2 - d * Math.cos(a + off), y2 - d * Math.sin(a + off)];
  const [lx, ly] = back(len, spread);
  const [rx, ry] = back(len, -spread);
  const [sx, sy] = back(len * 0.8, 0); // stop the shaft inside the head so the tip stays sharp
  return [
    '-stroke', RED, '-strokewidth', '12', '-fill', 'none',
    '-draw', `line ${x1},${y1} ${sx.toFixed(1)},${sy.toFixed(1)}`,
    '-stroke', RED, '-strokewidth', '2', '-fill', RED,
    '-draw', `polygon ${x2},${y2} ${lx.toFixed(1)},${ly.toFixed(1)} ${rx.toFixed(1)},${ry.toFixed(1)}`,
  ];
}

function box(x0, y0, x1, y1) {
  return ['-stroke', RED, '-strokewidth', '7', '-fill', 'none', '-draw', `roundrectangle ${x0},${y0} ${x1},${y1} 18,18`];
}

function text(x, y, words) {
  return [
    ...(font ? ['-font', font] : []),
    '-stroke', 'none', '-fill', '#ffffff', '-pointsize', '46', '-annotate', `+${x}+${y}`, words,
  ];
}

function render(out, cropX, draw) {
  const args = [
    raw, '-crop', `${halfW}x${stripH}+${cropX}+0`, '+repage',
    '-background', BG, '-gravity', 'north', '-extent', `${halfW}x${stripH + bandH}`, '-gravity', 'northwest',
    ...draw,
    path.join(assetsDir, out),
  ];
  const r = spawnSync(magick, args, { encoding: 'utf8' });
  if (r.status !== 0) throw new Error(`${magick} failed for ${out}: ${r.stderr}`);
  console.log(`wrote ${path.join(assetsDir, out)}`);
}

fs.mkdirSync(assetsDir, { recursive: true });

// 1. Developer mode: the switch and its label, in the right half.
{
  const d = rects.devMode;
  const cx = halfW;
  const right = Math.round((d.x + d.width) * s) - cx + 14;
  const left = right - 330; // covers the "Developer mode" label to the switch's left
  const top = Math.round(d.y * s) - 22;
  const bottom = Math.round((d.y + d.height) * s) + 22;
  const tipX = Math.round((d.x + d.width / 2) * s) - cx; // the switch itself, not its label
  render('01-developer-mode.png', cx, [
    ...box(left, top, right, bottom),
    ...arrow(tipX - 300, stripH + 120, tipX, bottom + 10),
    ...text(40, stripH + 145, 'Step 1: turn on Developer mode'),
  ]);
}

// 2. Load unpacked: the first button of the developer toolbar, in the left half.
{
  const l = rects.loadUnpacked;
  const left = Math.round(l.x * s) - 12;
  const right = Math.round((l.x + l.width) * s) + 12;
  const top = Math.round(l.y * s) - 12;
  const bottom = Math.round((l.y + l.height) * s) + 12;
  render('02-load-unpacked.png', 0, [
    ...box(left, top, right, bottom),
    ...arrow(right + 300, stripH + 80, right + 12, Math.round((top + bottom) / 2) + 20),
    ...text(40, stripH + 145, 'Step 2: click Load unpacked'),
  ]);
}
