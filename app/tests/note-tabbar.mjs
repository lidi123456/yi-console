// End-to-end Playwright verification for Notes NoteTabBar (Plan A: FilePanel-aligned flat underline + overflow).
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import os from 'node:os';

await fs.mkdir('out', { recursive: true });
const downloadsDir = path.join(os.homedir(), 'Downloads');

const PORT = 4197;
const APP_DIR = process.env.APP_DIR || 'D:\\agent-build\\yi-console\\app';
const BASE = `http://127.0.0.1:${PORT}`;

let viteLogs = '';
const viteEntry = path.join(APP_DIR, 'node_modules', 'vite', 'bin', 'vite.js');
const vite = spawn(process.execPath, [viteEntry, '--host', '127.0.0.1', '--port', String(PORT), '--strictPort'], {
  cwd: APP_DIR,
  stdio: ['ignore', 'pipe', 'pipe'],
});
vite.stdout.on('data', (d) => { viteLogs += d.toString(); });
vite.stderr.on('data', (d) => { viteLogs += d.toString(); });

async function waitServer(url, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(url);
      if (r.ok) return;
    } catch {
      /* wait */
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`Vite server did not start on ${url}\nLogs:\n${viteLogs}`);
}

async function saveShot(page, name) {
  const outPath = path.join('out', name);
  await page.screenshot({ path: outPath });
  try {
    await fs.copyFile(outPath, path.join(downloadsDir, name));
  } catch {
    /* ignore */
  }
}

try {
  await waitServer(`${BASE}/tests/note-tabbar.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 1180, height: 640 },
      deviceScaleFactor: 2,
      locale: 'zh-CN',
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/tests/note-tabbar.html`);
    await page.locator('.ne-tab.active').waitFor({ state: 'visible' });
    await page.waitForTimeout(80);

    // 1. Initial overflow state: rightmost active tab & its close button are fully inside strip, + and v are visible
    const initMetrics = await page.evaluate(() => {
      const strip = document.querySelector('.ne-tabs-strip');
      const active = document.querySelector('.ne-tab.active');
      const closeBtn = active?.querySelector('.ne-tab-x');
      const addBtn = document.querySelector('.ne-tab-add');
      const moreBtn = document.querySelector('.ne-tabs-more');
      const rightBox = document.querySelector('.ne-tabs-right');
      const sr = strip.getBoundingClientRect();
      const ar = active.getBoundingClientRect();
      const xr = closeBtn.getBoundingClientRect();
      const pr = addBtn.getBoundingClientRect();
      const mr = moreBtn?.getBoundingClientRect();
      const rr = rightBox.getBoundingClientRect();
      return {
        isOverflow: strip.classList.contains('is-overflow'),
        fadeL: strip.classList.contains('fade-l'),
        fadeR: strip.classList.contains('fade-r'),
        scrollLeft: strip.scrollLeft,
        activeLeftOk: ar.left >= sr.left - 1,
        activeRightOk: ar.right <= sr.right + 1,
        closeVisibleOk: xr.right <= sr.right + 1 && xr.width > 0,
        addRightOfStrip: pr.left >= sr.right - 1,
        hasMoreBtn: !!mr && mr.width > 0,
        noOverlapRight: (mr ? mr.right : pr.right) <= rr.left + 1,
      };
    });
    assert.equal(initMetrics.isOverflow, true, 'expected strip to overflow with 9 tabs');
    assert.equal(initMetrics.fadeL, true, 'expected left fade when scrolled to rightmost tab');
    assert.equal(initMetrics.fadeR, false, 'expected no right fade at rightmost end');
    assert.equal(initMetrics.activeLeftOk && initMetrics.activeRightOk, true, 'active tab must be completely within strip');
    assert.equal(initMetrics.closeVisibleOk, true, 'active tab close button must not be clipped');
    assert.equal(initMetrics.addRightOfStrip, true, '+ button must sit outside right of strip');
    assert.equal(initMetrics.hasMoreBtn, true, 'v overflow dropdown button must be visible');
    assert.equal(initMetrics.noOverlapRight, true, '+ / v must not overlap right controls');

    // 2. Click v dropdown: verify reverse order, active highlight, and jump to leftmost pinned tab
    await page.locator('.ne-tabs-more').click();
    await page.locator('.ctx-menu').waitFor({ state: 'visible' });
    const menuItems = await page.locator('.ctx-menu button').allInnerTexts();
    assert.equal(menuItems.length, 9, `expected 9 tabs in overflow menu, got ${menuItems.length}`);
    assert.match(menuItems[0], /TCL Push Rust重构/, 'most recently opened rightmost tab must be first');
    assert.match(menuItems[menuItems.length - 1], /Welcome/, 'leftmost pinned tab must be last');
    await saveShot(page, 'notes-tabbar-e2e-light-dropdown.png');

    await page.locator('.ctx-menu button').last().click();
    await page.waitForTimeout(80);
    const afterJumpLeft = await page.evaluate(() => {
      const strip = document.querySelector('.ne-tabs-strip');
      const active = document.querySelector('.ne-tab.active');
      const sr = strip.getBoundingClientRect();
      const ar = active.getBoundingClientRect();
      return {
        title: active.textContent?.trim(),
        scrollLeft: strip.scrollLeft,
        fadeL: strip.classList.contains('fade-l'),
        fadeR: strip.classList.contains('fade-r'),
        fullyVisible: ar.left >= sr.left - 1 && ar.right <= sr.right + 1,
      };
    });
    assert.equal(afterJumpLeft.title, 'Welcome');
    assert.equal(afterJumpLeft.scrollLeft, 0);
    assert.equal(afterJumpLeft.fadeL, false);
    assert.equal(afterJumpLeft.fadeR, true);
    assert.equal(afterJumpLeft.fullyVisible, true);

    // 3. Vertical mouse wheel scrolls strip horizontally
    const stripBox = await page.locator('.ne-tabs-strip').boundingBox();
    await page.mouse.move(stripBox.x + 80, stripBox.y + 20);
    await page.mouse.wheel(0, 220);
    await page.waitForTimeout(80);
    const wheelState = await page.evaluate(() => {
      const strip = document.querySelector('.ne-tabs-strip');
      return { scrollLeft: strip.scrollLeft, fadeL: strip.classList.contains('fade-l') };
    });
    assert.ok(wheelState.scrollLeft > 0, `expected wheel deltaY to scroll strip right, got ${wheelState.scrollLeft}`);
    assert.equal(wheelState.fadeL, true);

    // 3b. Re-selecting the already-active tab from v dropdown after scrolling away reveals it again
    await page.locator('.ne-tabs-more').click();
    await page.locator('.ctx-menu').waitFor({ state: 'visible' });
    await page.locator('.ctx-menu button').last().click();
    await page.waitForTimeout(80);
    const afterReselect = await page.evaluate(() => document.querySelector('.ne-tabs-strip').scrollLeft);
    assert.equal(afterReselect, 0, 're-selecting already-active tab from overflow menu must scroll it back into view');

    // 4. Narrowing container via resize keeps active inner tab fully visible (ResizeObserver)
    await page.evaluate(() => {
      window.setFixtureActive('上线手册/GitLab AI Assistant MR 审核指南.md');
      window.setFixtureWidth(760);
    });
    await page.waitForTimeout(120);
    const narrowCheck = await page.evaluate(() => {
      const strip = document.querySelector('.ne-tabs-strip');
      const active = document.querySelector('.ne-tab.active');
      const sr = strip.getBoundingClientRect();
      const ar = active.getBoundingClientRect();
      return {
        leftOk: ar.left >= sr.left - 1,
        rightOk: ar.right <= sr.right + 1,
      };
    });
    assert.equal(narrowCheck.leftOk && narrowCheck.rightOk, true, 'ResizeObserver must keep active tab in view');

    // 5. Dark mode screenshot at standard width with rightmost active tab
    await page.evaluate(() => {
      window.setFixtureWidth(1060);
      window.setFixtureActive('TCL Push Rust重构 4C24G 压测报告.md');
      window.setFixtureTheme('dark');
    });
    await page.waitForTimeout(100);
    await saveShot(page, 'notes-tabbar-e2e-dark.png');

    // 6. Single long active tab: + sits immediately adjacent (no Chromium % max-width ghost gap) & v is hidden
    await page.evaluate(() => {
      window.setFixtureTheme('light');
      window.setFixtureTabs([{ path: 'TCL Push Rust重构 4C24G 压测报告.md' }], 'TCL Push Rust重构 4C24G 压测报告.md');
    });
    await page.waitForTimeout(80);
    const soloMetrics = await page.evaluate(() => {
      const tab = document.querySelector('.ne-tab');
      const add = document.querySelector('.ne-tab-add');
      const more = document.querySelector('.ne-tabs-more');
      const tr = tab.getBoundingClientRect();
      const pr = add.getBoundingClientRect();
      return {
        gap: Math.round(pr.left - tr.right),
        hasMore: !!more,
      };
    });
    assert.ok(soloMetrics.gap >= 0 && soloMetrics.gap <= 12, `expected + right next to solo tab, got gap=${soloMetrics.gap}px`);
    assert.equal(soloMetrics.hasMore, false, 'v dropdown must hide when not overflowing');

    // 7. Double-clicking empty space on tab bar creates a new draft tab
    const barBox = await page.locator('.ne-tabs-bar').boundingBox();
    const addBox = await page.locator('.ne-tab-add').boundingBox();
    await page.mouse.dblclick(addBox.x + addBox.width + 60, barBox.y + barBox.height / 2);
    await page.waitForTimeout(80);
    const afterDbl = await page.evaluate(() => window.getFixtureState());
    assert.equal(afterDbl.newCount, 1, 'double-clicking empty tab bar space should create a new draft tab');
    assert.equal(afterDbl.tabs.length, 2);

    assert.equal(errors.length, 0, `unexpected page errors: ${errors.join('; ')}`);
    console.log('NOTE_TABBAR_E2E_PASS');
  } finally {
    await browser.close();
  }
} finally {
  try {
    if (process.platform === 'win32' && vite.pid) {
      execFileSync('taskkill', ['/PID', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
    } else {
      vite.kill('SIGTERM');
    }
  } catch {
    /* ignore */
  }
}
