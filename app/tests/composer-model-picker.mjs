// Run with windows-remote while Vite serves the app (default http://127.0.0.1:3001).
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';

await fs.mkdir('out', { recursive: true });
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const baseUrl = process.env.FIXTURE_BASE_URL ?? 'http://127.0.0.1:3001';
const url = `${baseUrl}/tests/cursor-model-picker.html`;
const errors = [];

const cases = [
  {
    name: 'composer-opencode-desktop',
    viewport: { width: 1100, height: 600 },
    query:
      '?composer&tool=opencode&capabilities=none&effort=xhigh&width=768&modelName=' +
      encodeURIComponent('Google AI Ultra plan / Gemini 4 Neon'),
    lang: 'zh',
    expectText: 'Google AI Ultra plan',
    openMenu: false,
    expectCappedWidth: 280,
  },
  {
    name: 'composer-superlong-desktop-menu',
    viewport: { width: 1100, height: 600 },
    query:
      '?composer&tool=opencode&capabilities=none&effort=xhigh&width=768&modelName=' +
      encodeURIComponent('Google AI Ultra plan / Gemini 4 Neon Thinking Preview Ultra'),
    lang: 'zh',
    expectText: 'Google AI Ultra plan',
    openMenu: true,
    expectCappedWidth: 280,
  },
  {
    name: 'composer-short-desktop',
    viewport: { width: 1100, height: 600 },
    query:
      '?composer&tool=claude&capabilities=none&effort=&width=768&modelName=' +
      encodeURIComponent('Claude Sonnet 4.6'),
    lang: 'en',
    expectText: 'Claude Sonnet 4.6',
    openMenu: false,
    minWidth: 100,
    expectUntruncated: true,
  },
  {
    name: 'composer-narrow-split',
    viewport: { width: 1100, height: 600 },
    query:
      '?composer&tool=opencode&capabilities=none&effort=xhigh&width=440&split&modelName=' +
      encodeURIComponent('Google AI Ultra plan / Gemini 4 Neon'),
    lang: 'zh',
    expectText: 'Google AI Ultra plan',
    openMenu: false,
    minWidth: 60,
  },
  {
    name: 'composer-mobile-390',
    viewport: { width: 390, height: 700 },
    query:
      '?composer&tool=opencode&capabilities=none&effort=xhigh&width=366&modelName=' +
      encodeURIComponent('Google AI Ultra plan / Gemini 4 Neon'),
    lang: 'zh',
    expectText: 'Google AI Ultra plan',
    openMenu: false,
    minWidth: 80,
  },
];

try {
  for (const tc of cases) {
    const page = await browser.newPage({ viewport: tc.viewport });
    page.on('pageerror', (error) => errors.push(`${tc.name}: ${error.message}`));
    await page.goto(url + tc.query);
    await page.locator('.model-btn').waitFor();
    await page.waitForFunction(
      (needle) => document.querySelector('.model-btn')?.textContent?.includes(needle),
      tc.expectText,
    );
    if (tc.lang) {
      await page.evaluate((l) => window.fixtureLang(l), tc.lang);
      await page.waitForTimeout(50);
    }
    if (tc.openMenu) {
      await page.locator('.model-btn').click();
      await page.locator('.model-menu').waitFor();
    }
    const metrics = await page.evaluate(() => {
      const tools = document.querySelector('.composer-tools').getBoundingClientRect();
      const wrap = document.querySelector('.model-menu-wrap').getBoundingClientRect();
      const btn = document.querySelector('.model-btn').getBoundingClientRect();
      const label = document.querySelector('.model-btn > .truncate');
      const send = document.querySelector('.send-btn, .send-split').getBoundingClientRect();
      const menu = document.querySelector('.model-menu')?.getBoundingClientRect();
      return {
        toolsW: Math.round(tools.width),
        wrapW: Math.round(wrap.width),
        btnW: Math.round(btn.width),
        labelScrollW: label ? Math.round(label.scrollWidth) : 0,
        labelClientW: label ? Math.round(label.clientWidth) : 0,
        ghostGap: wrap.right - btn.right,
        gapToSend: send.left - btn.right,
        btnOverflowWrap: btn.right - wrap.right,
        sendOverflowTools: send.right - tools.right,
        menuRightDelta: menu ? Math.abs(menu.right - btn.right) : 0,
      };
    });
    console.log(tc.name, JSON.stringify(metrics));
    assert.ok(metrics.wrapW > 0 && metrics.btnW > 0, `${tc.name} collapsed to zero width: ${JSON.stringify(metrics)}`);
    if (tc.minWidth) {
      assert.ok(
        metrics.wrapW >= tc.minWidth && metrics.btnW >= tc.minWidth,
        `${tc.name} width below minimum ${tc.minWidth}: ${JSON.stringify(metrics)}`,
      );
    }
    assert.ok(Math.abs(metrics.ghostGap) <= 1, `${tc.name} wrapper ghost gap: ${JSON.stringify(metrics)}`);
    assert.ok(metrics.gapToSend >= 0 && metrics.gapToSend <= 14, `${tc.name} gap to send: ${JSON.stringify(metrics)}`);
    assert.ok(metrics.btnOverflowWrap <= 1, `${tc.name} button overflows wrapper: ${JSON.stringify(metrics)}`);
    assert.ok(metrics.sendOverflowTools <= 1, `${tc.name} send button overflows toolbar: ${JSON.stringify(metrics)}`);
    assert.ok(metrics.menuRightDelta <= 1, `${tc.name} menu misaligned from button: ${JSON.stringify(metrics)}`);
    if (tc.expectCappedWidth) {
      assert.ok(
        metrics.wrapW >= tc.expectCappedWidth - 2 &&
          metrics.wrapW <= tc.expectCappedWidth + 1 &&
          metrics.btnW >= tc.expectCappedWidth - 2 &&
          metrics.btnW <= tc.expectCappedWidth + 1,
        `${tc.name} expected width near cap ${tc.expectCappedWidth}: ${JSON.stringify(metrics)}`,
      );
    }
    if (tc.expectUntruncated) {
      assert.ok(
        metrics.labelClientW > 0 && metrics.labelScrollW <= metrics.labelClientW + 1,
        `${tc.name} short model label unexpectedly truncated: ${JSON.stringify(metrics)}`,
      );
    }
    const box = await page.locator('.composer').boundingBox();
    const extraTop = tc.openMenu ? 210 : 16;
    const x = Math.max(0, Math.floor(box.x - 12));
    const y = Math.max(0, Math.floor(box.y - extraTop));
    const w = Math.min(tc.viewport.width - x, Math.ceil(box.width + 24));
    const h = Math.min(tc.viewport.height - y, Math.ceil(box.height + extraTop + 16));
    await page.screenshot({ path: `out/${tc.name}.png`, clip: { x, y, width: w, height: h } });
    await page.close();
  }
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}
console.log('PASS: composer model picker layout, truncation, narrow split, mobile and popup alignment');
