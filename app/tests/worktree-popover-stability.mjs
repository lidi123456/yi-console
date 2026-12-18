// Frame-by-frame Playwright E2E stability verification for NewSession WorktreePopover (S1-S14).
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import net from 'node:net';
import path from 'node:path';

const OUT_DIR = path.resolve(process.env.YI_OUT_DIR || 'out');
const DOWNLOAD_DIR = process.env.YI_DOWNLOAD_DIR || '';
await fs.mkdir(OUT_DIR, { recursive: true });
if (DOWNLOAD_DIR) await fs.mkdir(DOWNLOAD_DIR, { recursive: true });

async function pickFreePort() {
  if (process.env.YI_PORT) return Number(process.env.YI_PORT);
  return await new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      const port = typeof addr === 'object' && addr ? addr.port : 4196;
      srv.close(() => resolve(port));
    });
  });
}

const PORT = await pickFreePort();
const APP_DIR = process.env.YI_APP_DIR || path.resolve('.');
const BASE = `http://127.0.0.1:${PORT}`;
const isWin = process.platform === 'win32';

const vite = isWin
  ? spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], {
      cwd: APP_DIR,
      stdio: ['ignore', 'pipe', 'pipe'],
    })
  : spawn('npx', ['vite', '--host', '127.0.0.1', '--port', String(PORT), '--strictPort'], {
      cwd: APP_DIR,
      stdio: ['ignore', 'pipe', 'pipe'],
    });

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
  throw new Error(`Vite server did not start on ${url}`);
}

const manifest = [];
async function saveShot(page, name) {
  const outPath = path.join(OUT_DIR, name);
  await page.screenshot({ path: outPath });
  const buf = await fs.readFile(outPath);
  const sha256 = crypto.createHash('sha256').update(buf).digest('hex');
  let dlPath = '';
  if (DOWNLOAD_DIR) {
    dlPath = path.join(DOWNLOAD_DIR, name);
    await fs.copyFile(outPath, dlPath);
  }
  manifest.push({ name, bytes: buf.length, sha256, ...(dlPath ? { dlPath } : {}) });
}

async function installProbe(page) {
  await page.evaluate(() => {
    const prev = window.__WT_PROBE__;
    if (prev) {
      prev.mo?.disconnect();
      if (prev.rafId) cancelAnimationFrame(prev.rafId);
    }
    const readRect = (el) => {
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return { left: r.left, top: r.top, right: r.right, bottom: r.bottom, width: r.width, height: r.height };
    };
    const state = {
      firstMutation: null,
      frames: [],
      running: true,
      rafId: 0,
      mo: null,
    };
    const sample = () => {
      const pop = document.querySelector('.wt-pick-pop');
      if (!pop) return null;
      const cs = getComputedStyle(pop);
      const pageEl = document.querySelector('.page.ns-page');
      const firstRow = pop.querySelector('.wp-bw-list .wp-bw-item');
      return {
        ts: performance.now(),
        visibility: cs.visibility,
        pop: readRect(pop),
        main: readRect(pop.querySelector('.wt-pick-main')),
        tabs: readRect(pop.querySelector('.wp-bw-tabs')),
        search: readRect(pop.querySelector('.wp-bw-search')),
        firstRowWidth: firstRow ? firstRow.getBoundingClientRect().width : null,
        nsScrollTop: pageEl ? pageEl.scrollTop : 0,
      };
    };
    const mo = new MutationObserver(() => {
      if (!state.firstMutation) {
        const s = sample();
        if (s) state.firstMutation = s;
      }
    });
    mo.observe(document.body, { childList: true, subtree: true });
    state.mo = mo;
    const loop = () => {
      if (!state.running) return;
      const s = sample();
      if (s) state.frames.push(s);
      state.rafId = requestAnimationFrame(loop);
    };
    state.rafId = requestAnimationFrame(loop);
    window.__WT_PROBE__ = state;
  });
}

async function collectProbe(page) {
  return await page.evaluate(() => {
    const p = window.__WT_PROBE__;
    if (!p) return null;
    p.running = false;
    p.mo?.disconnect();
    if (p.rafId) cancelAnimationFrame(p.rafId);
    const all = p.firstMutation ? [p.firstMutation, ...p.frames] : [...p.frames];
    const spread = (getter) => {
      const vals = all.map(getter).filter((v) => typeof v === 'number' && Number.isFinite(v));
      if (vals.length === 0) return null;
      return Math.max(...vals) - Math.min(...vals);
    };
    const maxScrollTop = all.reduce((acc, f) => Math.max(acc, f.nsScrollTop ?? 0), 0);
    return {
      frameCount: all.length,
      firstMutation: p.firstMutation,
      maxDelta: {
        popLeft: spread((f) => f.pop?.left),
        popTop: spread((f) => f.pop?.top),
        popBottom: spread((f) => f.pop?.bottom),
        popWidth: spread((f) => f.pop?.width),
        popHeight: spread((f) => f.pop?.height),
        mainTop: spread((f) => f.main?.top),
        tabsTop: spread((f) => f.tabs?.top),
        tabsLeft: spread((f) => f.tabs?.left),
        tabsHeight: spread((f) => f.tabs?.height),
        searchTop: spread((f) => f.search?.top),
        searchLeft: spread((f) => f.search?.left),
        firstRowWidth: spread((f) => f.firstRowWidth),
      },
      maxScrollTop,
    };
  });
}

function assertZeroJump(report, label, opts = {}) {
  assert.ok(report && report.frameCount > 0, `${label}: expected captured frames`);
  if (opts.checkFirstPaint) {
    assert.ok(report.firstMutation, `${label}: MutationObserver did not capture first mount`);
    assert.equal(report.firstMutation.visibility, 'visible', `${label}: first paint must be visible`);
    assert.ok(
      report.firstMutation.pop && report.firstMutation.pop.width > 100 && report.firstMutation.pop.height > 100,
      `${label}: first paint rect must be non-zero`,
    );
  }
  const fields = ['popLeft', 'popTop', 'popBottom', 'popWidth', 'popHeight', 'mainTop', 'tabsTop', 'searchTop'];
  if (opts.checkRowWidth) fields.push('firstRowWidth');
  for (const key of fields) {
    const d = report.maxDelta[key];
    if (d !== null) {
      assert.ok(d <= 1, `${label}: ${key} drifted by ${d.toFixed(2)}px (limit 1px)`);
    }
  }
  if (opts.checkNoPageScroll) {
    assert.equal(report.maxScrollTop, 0, `${label}: .ns-page scrollTop became ${report.maxScrollTop}`);
  }
}

const metrics = {};

try {
  await waitServer(`${BASE}/tests/worktree-popover-stability.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, deviceScaleFactor: 2 });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => {
      errors.push(e.message);
      console.error('[pageerror]', e.message);
    });
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        const txt = msg.text();
        console.error('[console.error]', txt);
        if (!txt.includes('status of 403')) errors.push(txt);
      }
    });

    await page.goto(`${BASE}/tests/worktree-popover-stability.html`, { waitUntil: 'networkidle' });
    await page.waitForFunction(() => Boolean(window.__WT_TEST__));
    await page.evaluate(() => {
      window.__WT_TEST__.setTheme('light');
      window.__WT_TEST__.setLang('zh');
    });

    // S1: Cold open -> 280ms async 8 branches arrival (anchored above, zero jump)
    await page.evaluate(() => window.__WT_TEST__.loadPreset('cold-8-branches'));
    await installProbe(page);
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-loading-inline').waitFor({ state: 'visible' });
    await page.waitForTimeout(150);
    await saveShot(page, '01-desktop-above-loading.png');
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    await page.waitForTimeout(80);
    await saveShot(page, '02-desktop-above-loaded.png');
    metrics.S1 = await collectProbe(page);
    assertZeroJump(metrics.S1, 'S1 cold-open async branches', {
      checkFirstPaint: true,
      checkRowWidth: true,
      checkNoPageScroll: true,
    });

    // S2: Switch tabs New <-> Existing (0) without moving mouse
    await installProbe(page);
    await page.locator('.wt-pick-pop [role="tab"]').nth(1).click();
    await page.locator('.wt-pick-pop .wp-bw-empty').waitFor({ state: 'visible' });
    await page.waitForTimeout(60);
    await saveShot(page, '03-desktop-tab-existing-empty.png');
    await page.locator('.wt-pick-pop [role="tab"]').nth(0).click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    await page.waitForTimeout(60);
    metrics.S2 = await collectProbe(page);
    assertZeroJump(metrics.S2, 'S2 tab switch 8 <-> 0', { checkNoPageScroll: true });

    // S3: Instant search filtering (8 -> 1 -> 0 -> clear 8) + clear focus no page scroll
    await installProbe(page);
    const searchInput = page.locator('.wt-pick-pop .wp-bw-search input');
    await searchInput.fill('master');
    await page.waitForTimeout(50);
    assert.equal(await page.locator('.wt-pick-pop .wp-bw-item').count(), 1);
    await saveShot(page, '04-desktop-search-filtered.png');
    await searchInput.fill('zzz-nomatch');
    await page.locator('.wt-pick-pop .wp-bw-empty').waitFor({ state: 'visible' });
    await page.waitForTimeout(50);
    await page.locator('.wt-pick-pop .wp-bw-search .icon-btn').click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    await page.waitForTimeout(50);
    metrics.S3 = await collectProbe(page);
    assertZeroJump(metrics.S3, 'S3 search filter and clear', { checkNoPageScroll: true });

    // S4: Collapsible temp branches + custom branch apply button + 100ms hostSessions heartbeat
    await page.evaluate(() => {
      window.__WT_TEST__.enableTempBranches();
      window.__WT_TEST__.startHeartbeat(100);
    });
    await installProbe(page);
    await page.locator('.wt-pick-pop .wp-bw-merged-toggle').click();
    await page.waitForTimeout(120);
    await page.locator('.wt-pick-pop .wp-bw-merged-toggle').click();
    await page.locator('.wt-pick-pop .wt-pick-foot input').fill('feat/custom-name');
    await page.locator('.wt-pick-pop .wt-pick-foot-apply').waitFor({ state: 'visible' });
    await page.waitForTimeout(260);
    assert.equal(await page.locator('.wt-pick-pop .wt-pick-foot input').inputValue(), 'feat/custom-name');
    metrics.S4 = await collectProbe(page);
    assertZeroJump(metrics.S4, 'S4 collapsible group + custom footer + heartbeat', { checkNoPageScroll: true });
    await page.evaluate(() => window.__WT_TEST__.stopHeartbeat());

    // S5: Existing worktree cold detailsLoading + merged toggle + 20s hot detailsLoading (zero inline flicker)
    await page.evaluate(() => window.__WT_TEST__.loadPreset('existing-details'));
    await page.locator('.ns-wt-chip').click();
    await installProbe(page);
    await page.locator('.wt-pick-pop [role="tab"]').nth(1).click();
    await page.locator('.wt-pick-pop .wt-pick-loading-inline').waitFor({ state: 'visible' });
    await page.locator('.wt-pick-pop .wp-bw-merged-toggle').waitFor({ state: 'visible' });
    await page.locator('.wt-pick-pop .wp-bw-merged-toggle').click();
    await page.waitForTimeout(50);
    await page.locator('.wt-pick-pop .wp-bw-merged-toggle').click();
    // Hot refresh after all non-prunable items already have dirtyCount -> zero inline loading row
    await page.evaluate(() => window.__WT_TEST__.triggerHotDetailsRefresh(180));
    await page.waitForTimeout(60);
    const hotInlineCount = await page.locator('.wt-pick-pop .wt-pick-loading-inline').count();
    assert.equal(hotInlineCount, 0, 'S5 hot details refresh must not render .wt-pick-loading-inline');
    await page.waitForTimeout(180);
    metrics.S5 = await collectProbe(page);
    assertZeroJump(metrics.S5, 'S5 existing cold + hot details refresh', { checkNoPageScroll: true });

    // S6: Hot 4-branch background refresh uses header spinner without bottom inline loading row
    await page.evaluate(() => window.__WT_TEST__.loadPreset('hot-4-branches'));
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(3).waitFor({ state: 'visible' });
    const headerHeightBefore = await page.locator('.wt-pick-pop .wt-pick-sec').evaluate((el) => el.getBoundingClientRect().height);
    await installProbe(page);
    await page.evaluate(() => window.__WT_TEST__.triggerHotBranchesRefresh(220));
    await page.waitForTimeout(80);
    assert.equal(await page.locator('.wt-pick-pop .wt-pick-loading-inline').count(), 0, 'S6 hot branch refresh must not render inline row');
    assert.equal(await page.locator('.wt-pick-pop .wt-pick-sec-meta .spinner.mini').count(), 1, 'S6 header mini spinner must appear');
    const headerHeightDuring = await page.locator('.wt-pick-pop .wt-pick-sec').evaluate((el) => el.getBoundingClientRect().height);
    assert.ok(Math.abs(headerHeightDuring - headerHeightBefore) <= 1, 'S6 header height must not grow with spinner');
    await page.waitForTimeout(200);
    metrics.S6 = await collectProbe(page);
    assertZeroJump(metrics.S6, 'S6 hot 4-branch refresh', { checkNoPageScroll: true });

    // S7: Tight top space -> below placement, zero jump and no side flip
    await page.evaluate(() => window.__WT_TEST__.loadPreset('top-tight'));
    await installProbe(page);
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    const belowCheck = await page.evaluate(() => {
      const a = document.querySelector('.ns-wt-chip').getBoundingClientRect();
      const p = document.querySelector('.wt-pick-pop').getBoundingClientRect();
      return { anchorBottom: a.bottom, popTop: p.top, popBottom: p.bottom, vh: window.innerHeight };
    });
    assert.ok(belowCheck.popTop > belowCheck.anchorBottom, 'S7 must open below anchor');
    assert.ok(belowCheck.popBottom <= belowCheck.vh - 8, 'S7 must not clip bottom');
    await saveShot(page, '05-desktop-below-placement.png');
    await page.locator('.wt-pick-pop [role="tab"]').nth(1).click();
    await page.waitForTimeout(40);
    await page.locator('.wt-pick-pop [role="tab"]').nth(0).click();
    await page.locator('.wt-pick-pop .wp-bw-search input').fill('main');
    await page.waitForTimeout(50);
    metrics.S7 = await collectProbe(page);
    assertZeroJump(metrics.S7, 'S7 below placement');

    // S8: Short desktop viewport (1280x480) + empty state zero phantom scrollbar
    await page.setViewportSize({ width: 1280, height: 480 });
    await page.evaluate(() => window.__WT_TEST__.loadPreset('short-viewport'));
    await installProbe(page);
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    await page.locator('.wt-pick-pop .wp-bw-search input').fill('zzz');
    await page.locator('.wt-pick-pop .wp-bw-empty').waitFor({ state: 'visible' });
    await page.waitForTimeout(50);
    const shortBounds = await page.evaluate(() => {
      const p = document.querySelector('.wt-pick-pop').getBoundingClientRect();
      const l = document.querySelector('.wt-pick-pop .wp-bw-list');
      return {
        top: p.top,
        bottom: p.bottom,
        vh: window.innerHeight,
        scrollHeight: l.scrollHeight,
        clientHeight: l.clientHeight,
      };
    });
    assert.ok(shortBounds.top >= 8 && shortBounds.bottom <= 472, `S8 clipped: ${JSON.stringify(shortBounds)}`);
    assert.ok(
      shortBounds.scrollHeight <= shortBounds.clientHeight + 1,
      `S8 phantom scrollbar in empty state: ${shortBounds.scrollHeight} > ${shortBounds.clientHeight}`,
    );
    await saveShot(page, '06-desktop-short-viewport.png');
    metrics.S8 = await collectProbe(page);
    assertZeroJump(metrics.S8, 'S8 short viewport 1280x480');

    // S9: Keyboard navigation (no page scroll bleed), IME Escape guard, Escape close, scrim close
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.evaluate(() => window.__WT_TEST__.loadPreset('hot-4-branches'));
    await page.evaluate(() => window.__WT_TEST__.enableTempBranches());
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-item').first().waitFor({ state: 'visible' });
    for (let i = 0; i < 6; i++) await page.keyboard.press('ArrowDown');
    await page.keyboard.press('ArrowUp');
    const scrollAfterKeys = await page.evaluate(() => document.querySelector('.page.ns-page').scrollTop);
    assert.equal(scrollAfterKeys, 0, 'S9 keyboard scrolling must not scroll .ns-page');
    // IME composition Escape must NOT close popover
    await page.evaluate(() => {
      const ev = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
      Object.defineProperty(ev, 'isComposing', { value: true });
      window.dispatchEvent(ev);
    });
    await page.waitForTimeout(40);
    assert.equal(await page.evaluate(() => window.__WT_TEST__.isOpen()), true, 'S9 IME Escape must not close popover');
    await page.keyboard.press('Escape');
    await page.locator('.wt-pick-pop').waitFor({ state: 'detached' });
    // Reopen and close via scrim
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop').waitFor({ state: 'visible' });
    await page.mouse.click(20, 20);
    await page.locator('.wt-pick-pop').waitFor({ state: 'detached' });

    // S10: Dark theme desktop + Mobile portrait (390x844) fixed sheet height
    await page.evaluate(() => {
      window.__WT_TEST__.setTheme('dark');
      window.__WT_TEST__.loadPreset('cold-8-branches');
    });
    await installProbe(page);
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    await page.waitForTimeout(80);
    await saveShot(page, '07-desktop-dark-theme.png');
    await page.locator('.wt-pick-pop [role="tab"]').nth(1).click();
    await page.waitForTimeout(50);
    metrics.S10_dark = await collectProbe(page);
    assertZeroJump(metrics.S10_dark, 'S10 desktop dark theme', { checkFirstPaint: true });

    await page.setViewportSize({ width: 390, height: 844 });
    await page.evaluate(() => {
      window.__WT_TEST__.setTheme('light');
      window.__WT_TEST__.loadPreset('cold-8-branches');
    });
    await installProbe(page);
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    await page.waitForTimeout(80);
    await saveShot(page, '08-mobile-portrait-sheet.png');
    await page.locator('.wt-pick-pop [role="tab"]').nth(1).click();
    await page.waitForTimeout(60);
    await page.locator('.wt-pick-pop [role="tab"]').nth(0).click();
    await page.locator('.wt-pick-pop .wp-bw-search input').fill('main');
    await page.waitForTimeout(60);
    metrics.S10_mobile = await collectProbe(page);
    assertZeroJump(metrics.S10_mobile, 'S10 mobile portrait 390x844');
    const mobileHeight = await page.locator('.wt-pick-pop').evaluate((el) => el.getBoundingClientRect().height);
    assert.ok(Math.abs(mobileHeight - 460) <= 1, `S10 mobile height expected 460px, got ${mobileHeight}`);

    // S13: Mobile landscape (667x375) fixed height 281px + zero phantom scrollbar in both empty states
    await page.setViewportSize({ width: 667, height: 375 });
    await page.evaluate(() => window.__WT_TEST__.loadPreset('cold-8-branches'));
    await installProbe(page);
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    await page.locator('.wt-pick-pop [role="tab"]').nth(1).click();
    await page.locator('.wt-pick-pop .wp-bw-empty').waitFor({ state: 'visible' });
    const landExistingEmpty = await page.evaluate(() => {
      const p = document.querySelector('.wt-pick-pop').getBoundingClientRect();
      const l = document.querySelector('.wt-pick-pop .wp-bw-list');
      return { height: p.height, scrollHeight: l.scrollHeight, clientHeight: l.clientHeight };
    });
    assert.ok(Math.abs(landExistingEmpty.height - 281.25) <= 1.5, `S13 landscape height got ${landExistingEmpty.height}`);
    assert.ok(landExistingEmpty.scrollHeight <= landExistingEmpty.clientHeight + 1, 'S13 existing empty phantom scrollbar');
    await page.locator('.wt-pick-pop [role="tab"]').nth(0).click();
    await page.locator('.wt-pick-pop .wp-bw-search input').fill('zzz');
    await page.locator('.wt-pick-pop .wp-bw-empty').waitFor({ state: 'visible' });
    await page.waitForTimeout(50);
    const landNewEmpty = await page.evaluate(() => {
      const l = document.querySelector('.wt-pick-pop .wp-bw-list');
      return { scrollHeight: l.scrollHeight, clientHeight: l.clientHeight };
    });
    assert.ok(landNewEmpty.scrollHeight <= landNewEmpty.clientHeight + 1, 'S13 new empty phantom scrollbar');
    await saveShot(page, '09-mobile-landscape-empty.png');
    metrics.S13 = await collectProbe(page);
    assertZeroJump(metrics.S13, 'S13 mobile landscape 667x375');

    // S11: Ancestor resize (stats +120px, sidebar +240px) + container scroll tracking + offscreen clamp
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.evaluate(() => {
      window.__WT_TEST__.loadPreset('hot-4-branches');
      window.__WT_TEST__.setScrollPadding(400, 900);
    });
    await page.evaluate(() => {
      document.querySelector('.page.ns-page').scrollTop = 360;
    });
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop').waitFor({ state: 'visible' });
    await page.evaluate(() => window.__WT_TEST__.setStatsHeight(400));
    await page.waitForTimeout(60);
    await page.evaluate(() => window.__WT_TEST__.setSidebarWidth(240));
    await page.waitForTimeout(60);
    const afterAncestorResize = await page.evaluate(() => {
      const a = document.querySelector('.ns-wt-chip').getBoundingClientRect();
      const p = document.querySelector('.wt-pick-pop').getBoundingClientRect();
      return { gap: Math.abs((a.top - 6) - p.bottom), leftDelta: Math.abs(a.left - p.left) };
    });
    assert.ok(afterAncestorResize.gap <= 2, `S11 ancestor resize vertical drift: ${afterAncestorResize.gap}`);
    assert.ok(afterAncestorResize.leftDelta <= 2, `S11 sidebar resize horizontal drift: ${afterAncestorResize.leftDelta}`);

    // Scroll anchor offscreen bottom -> clamped inside [8, vh - 8]
    await page.evaluate(() => {
      document.querySelector('.page.ns-page').scrollTop = 0;
    });
    await page.waitForTimeout(60);
    const offBottom = await page.evaluate(() => {
      const p = document.querySelector('.wt-pick-pop').getBoundingClientRect();
      return { top: p.top, bottom: p.bottom, vh: window.innerHeight };
    });
    assert.ok(offBottom.top >= 8 && offBottom.bottom <= offBottom.vh - 8, `S11 off-bottom clip: ${JSON.stringify(offBottom)}`);

    // Scroll anchor offscreen top -> flips below and clamps inside [8, vh - 8]
    await page.evaluate(() => {
      const scroller = document.querySelector('.page.ns-page');
      scroller.scrollTop = scroller.scrollHeight;
    });
    await page.waitForTimeout(60);
    const offTop = await page.evaluate(() => {
      const p = document.querySelector('.wt-pick-pop').getBoundingClientRect();
      return { top: p.top, bottom: p.bottom, vh: window.innerHeight };
    });
    assert.ok(offTop.top >= 8 && offTop.bottom <= offTop.vh - 8, `S11 off-top clip: ${JSON.stringify(offTop)}`);
    metrics.S11 = { afterAncestorResize, offBottom, offTop };

    // S12: Chip snapshot freeze prevents wrap while open + multi-path unfreeze + onPointerDown filtering
    await page.evaluate(() => window.__WT_TEST__.loadPreset('narrow-wrap'));
    // Right-click & middle-click must NOT prefetch
    await page.evaluate(() => {
      const btn = document.querySelector('.ns-wt-chip');
      btn.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse', button: 2 }));
      btn.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse', button: 1 }));
    });
    assert.equal(await page.evaluate(() => window.__WT_TEST__.getEnsureCount()), 0, 'S12 non-primary mouse buttons must not prefetch');
    // Busy state must NOT prefetch
    await page.evaluate(() => window.__WT_TEST__.setBusy(true));
    await page.evaluate(() => {
      const btn = document.querySelector('.ns-wt-chip');
      btn.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse', button: 0 }));
    });
    assert.equal(await page.evaluate(() => window.__WT_TEST__.getEnsureCount()), 0, 'S12 busy state must not prefetch');
    await page.evaluate(() => window.__WT_TEST__.setBusy(false));
    // Primary pointerdown when idle and closed MUST prefetch
    await page.evaluate(() => {
      const btn = document.querySelector('.ns-wt-chip');
      btn.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'mouse', button: 0 }));
    });
    assert.equal(await page.evaluate(() => window.__WT_TEST__.getEnsureCount()), 1, 'S12 primary pointerdown must prefetch');

    // Open popover, push super-long branch name while open -> chip stays frozen, zero anchor wrap
    const beforeChipText = await page.evaluate(() => window.__WT_TEST__.getChipText());
    const anchorBefore = await page.locator('.ns-wt-chip').evaluate((el) => el.getBoundingClientRect().toJSON());
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop').waitFor({ state: 'visible' });
    await page.evaluate(() =>
      window.__WT_TEST__.pushBackgroundChoiceLabel('feature/extremely-long-branch-name-that-would-wrap-chip-row-immediately'),
    );
    await page.waitForTimeout(50);
    const frozenChipText = await page.evaluate(() => window.__WT_TEST__.getChipText());
    const anchorFrozen = await page.locator('.ns-wt-chip').evaluate((el) => el.getBoundingClientRect().toJSON());
    assert.equal(frozenChipText, beforeChipText, 'S12 chip text must stay frozen while popover is open');
    assert.ok(Math.abs(anchorFrozen.top - anchorBefore.top) <= 1, 'S12 chip row must not wrap while open');
    // Switch context (cwd) while open -> unfreezes immediately
    await page.evaluate(() =>
      window.__WT_TEST__.setContext('local', '/repo/another-repo', {
        kind: 'existing',
        path: '/wt/release-v2',
        branch: 'release-v2',
      }),
    );
    await page.waitForTimeout(40);
    const afterCwdText = await page.evaluate(() => window.__WT_TEST__.getChipText());
    assert.match(afterCwdText, /release-v2/, 'S12 cwd switch must immediately unfreeze chip snapshot');
    // Switch language while open -> unfreezes immediately (EN "Attach · release-v2" vs ZH localized prefix)
    await page.evaluate(() => window.__WT_TEST__.setLang('en'));
    await page.waitForTimeout(40);
    const afterLangEn = await page.evaluate(() => window.__WT_TEST__.getChipText());
    assert.match(afterLangEn, /^Attach/, `S12 expected English Attach prefix, got "${afterLangEn}"`);
    await page.evaluate(() => window.__WT_TEST__.setLang('zh'));
    await page.waitForTimeout(40);
    const afterLangZh = await page.evaluate(() => window.__WT_TEST__.getChipText());
    assert.notEqual(afterLangEn, afterLangZh, 'S12 language switch must immediately unfreeze chip snapshot');
    // Selecting an item closes & unfreezes same frame
    await page.locator('.wt-pick-pop .wt-pick-main').click();
    await page.locator('.wt-pick-pop').waitFor({ state: 'detached' });
    const afterPickMain = await page.evaluate(() => window.__WT_TEST__.getChipText());
    assert.notEqual(afterPickMain, afterLangZh, 'S12 selecting main must unfreeze chip immediately');

    // S14: Cold-open typing before async arrival -> auto sel=0 + Enter selects; hover preserved otherwise
    await page.evaluate(() => {
      window.__WT_TEST__.loadPreset('cold-8-branches');
      window.__WT_TEST__.setBranchDelayMs(300);
    });
    await page.locator('.ns-wt-chip').click();
    await page.locator('.wt-pick-pop .wp-bw-search input').fill('feat/');
    // Before 300ms arrival, 0 matches
    assert.equal(await page.locator('.wt-pick-pop .wp-bw-item').count(), 0);
    // Wait for async 8 branches -> 3 feat/* matches arrive, first item auto-selected (.sel)
    await page.locator('.wt-pick-pop .wp-bw-item.sel').first().waitFor({ state: 'visible' });
    const autoSelIdx = await page.locator('.wt-pick-pop .wp-bw-item.sel').first().getAttribute('data-wt-idx');
    assert.equal(autoSelIdx, '0', 'S14 first matching branch must auto-select when async results arrive');
    await page.keyboard.press('Enter');
    await page.locator('.wt-pick-pop').waitFor({ state: 'detached' });
    const picked = await page.evaluate(() => window.__WT_TEST__.getSelectedHistory());
    assert.equal(picked.length, 1);
    assert.equal(picked[0].kind, 'new');
    assert.match(picked[0].base, /^feat\//);

    // S14b: Cold-open hover without search term is preserved across async arrival
    await page.evaluate(() => {
      window.__WT_TEST__.loadPreset('cold-8-branches');
      window.__WT_TEST__.setBranchDelayMs(300);
    });
    await page.locator('.ns-wt-chip').click();
    const firstItem = page.locator('.wt-pick-pop .wp-bw-item').first();
    await firstItem.waitFor({ state: 'visible' });
    await firstItem.hover();
    assert.equal(await page.locator('.wt-pick-pop .wp-bw-item.sel').getAttribute('data-wt-idx'), '0');
    await page.locator('.wt-pick-pop .wp-bw-item').nth(7).waitFor({ state: 'visible' });
    assert.equal(
      await page.locator('.wt-pick-pop .wp-bw-item.sel').getAttribute('data-wt-idx'),
      '0',
      'S14b hovered item must not lose selection when async branches arrive',
    );

    // S14c: Hovering idx=1 with active search term is preserved when a new matching branch arrives
    await page.locator('.wt-pick-pop .wp-bw-search input').fill('feat/');
    await page.locator('.wt-pick-pop .wp-bw-item').nth(1).hover();
    assert.equal(await page.locator('.wt-pick-pop .wp-bw-item.sel').getAttribute('data-wt-idx'), '1');
    await page.evaluate(() => window.__WT_TEST__.appendBranch('feat/z-late-arrival'));
    await page.waitForTimeout(50);
    assert.equal(
      await page.locator('.wt-pick-pop .wp-bw-item.sel').getAttribute('data-wt-idx'),
      '1',
      'S14c hovered idx=1 must not snap back to 0 on additional match arrival',
    );

    assert.deepEqual(errors, [], `Unexpected page/console errors: ${errors.join('; ')}`);
    console.log(JSON.stringify({ ok: true, scenarios: 'S1-S14', metrics, manifest }, null, 2));
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    if (isWin) {
      try {
        execFileSync('taskkill', ['/PID', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
      } catch {
        /* already exited */
      }
    } else {
      vite.kill('SIGTERM');
    }
  }
}
