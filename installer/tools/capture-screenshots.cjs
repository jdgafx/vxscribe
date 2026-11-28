// Capture the two wizard screenshots from a real chrome://extensions page.
//
//   node installer/tools/capture-screenshots.cjs <cdp-port> <out-dir>
//
// Connects to an already running Chrome over CDP (Playwright connectOverCDP), opens its own tab,
// reads where the Developer mode switch and the Load unpacked button are, saves the toolbar strip
// only (never the extension cards, so nobody's installed extensions end up in the repo), and
// closes the tab. It clicks nothing: Developer mode must already be on, because the Load unpacked
// button only exists then. Writes raw-toolbar.png and rects.json; annotate.sh draws the arrows.
'use strict';
const { chromium } = require('playwright');
const fs = require('node:fs');
const path = require('node:path');

const [port, outDir] = process.argv.slice(2);
if (!port || !outDir) {
  console.error('usage: node capture-screenshots.cjs <cdp-port> <out-dir>');
  process.exit(2);
}

(async () => {
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`);
  const context = browser.contexts()[0];
  if (!context) throw new Error(`no browser context on CDP port ${port}`);
  const page = await context.newPage();
  try {
    const cdp = await context.newCDPSession(page);
    // Only this tab: a fixed 1280-wide layout at 2x so the images are sharp and reproducible.
    await cdp.send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 800, deviceScaleFactor: 2, mobile: false });
    // One consistent look: this profile's browser theme is dark, so the page is asked for dark too.
    await cdp.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'dark' }] });
    await page.goto('chrome://extensions/');
    await page.waitForFunction(() => {
      const m = document.querySelector('extensions-manager');
      const tb = m && m.shadowRoot && m.shadowRoot.querySelector('extensions-toolbar');
      return tb && tb.shadowRoot && tb.shadowRoot.querySelector('#devMode');
    });
    await page.waitForTimeout(2500); // let the toggle and toolbar finish their transitions
    const rects = await page.evaluate(() => {
      const tb = document.querySelector('extensions-manager').shadowRoot.querySelector('extensions-toolbar');
      const box = (e) => {
        const r = e.getBoundingClientRect();
        return { x: r.x, y: r.y, width: r.width, height: r.height };
      };
      const dev = tb.shadowRoot.querySelector('#devMode');
      const load = tb.shadowRoot.querySelector('#loadUnpacked');
      return {
        dpr: window.devicePixelRatio,
        devModeOn: !!dev.checked,
        toolbar: box(tb),
        devMode: box(dev),
        loadUnpacked: load && load.offsetParent ? box(load) : null,
      };
    });
    if (!rects.devModeOn || !rects.loadUnpacked) {
      throw new Error('Developer mode is off in this Chrome, so there is no Load unpacked button to capture. Turn it on by hand and run this again.');
    }
    fs.mkdirSync(outDir, { recursive: true });
    const t = rects.toolbar;
    const shot = await cdp.send('Page.captureScreenshot', {
      format: 'png',
      clip: { x: 0, y: 0, width: t.width, height: t.y + t.height, scale: 1 }, // already at 2x from the metrics override
    });
    fs.writeFileSync(path.join(outDir, 'raw-toolbar.png'), Buffer.from(shot.data, 'base64'));
    fs.writeFileSync(path.join(outDir, 'rects.json'), JSON.stringify(rects, null, 2) + '\n');
    console.log(JSON.stringify(rects));
  } finally {
    await page.close();
    await browser.close(); // disconnects only; the user's Chrome keeps running
  }
})().catch((err) => {
  console.error(String(err && err.message ? err.message : err));
  process.exit(1);
});
