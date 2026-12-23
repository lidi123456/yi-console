// End-to-end Playwright verification for portaled browser toolbar & bookmark popovers,
// NativeWeb.computeNativeWebCover() hole cutting, drawer repositioning, scroll isolation,
// and bookmark bar hide/overflow state recovery.
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';

const OUT_DIR = path.resolve('out');
const DOWNLOAD_DIR = process.env.YI_DOWNLOAD_DIR || '';
await fs.mkdir(OUT_DIR, { recursive: true });
if (DOWNLOAD_DIR) await fs.mkdir(DOWNLOAD_DIR, { recursive: true });

const PORT = Number(process.env.YI_PORT || 4192);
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

async function assertUnclippedPopover(page, selector, label) {
  const loc = page.locator(selector);
  await loc.waitFor({ state: 'visible' });
  const info = await page.evaluate((sel) => {
    const el = document.querySelector(sel);
    if (!el) return null;
    const r = el.getBoundingClientRect();
    const cs = getComputedStyle(el);
    const hit = document.elementFromPoint(r.left + r.width / 2, r.top + Math.min(20, r.height / 2));
    return {
      parentTag: el.parentElement?.tagName ?? '',
      position: cs.position,
      zIndex: Number(cs.zIndex),
      visibility: cs.visibility,
      rect: { left: r.left, top: r.top, right: r.right, bottom: r.bottom, width: r.width, height: r.height },
      vw: window.innerWidth,
      vh: window.innerHeight,
      hitInside: Boolean(hit && (hit === el || el.contains(hit))),
    };
  }, selector);
  assert.ok(info, `${label} element missing`);
  assert.equal(info.parentTag, 'BODY', `${label} must be portaled directly under document.body`);
  assert.equal(info.position, 'fixed', `${label} must use position: fixed`);
  assert.equal(info.visibility, 'visible', `${label} must not be stuck visibility: hidden`);
  assert.ok(info.zIndex > 25 && info.zIndex < 39, `${label} z-index (${info.zIndex}) must sit below mobile sidebar scrim (39)`);
  assert.ok(info.rect.width > 40 && info.rect.height > 20, `${label} must have visible dimensions`);
  assert.ok(info.rect.left >= 0 && info.rect.right <= info.vw, `${label} must stay inside viewport horizontally`);
  assert.ok(info.rect.top >= 0 && info.rect.bottom <= info.vh, `${label} must stay inside viewport vertically`);
  assert.equal(info.hitInside, true, `${label} must not be clipped by .wb-bar overflow-x: auto`);
  return info;
}

try {
  await waitServer(`${BASE}/tests/browser-popovers.html`);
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
      if (msg.type() === 'error') console.error('[console.error]', msg.text());
    });
    await page.goto(`${BASE}/tests/browser-popovers.html`, { waitUntil: 'networkidle' });
    await page.waitForFunction(() => Boolean(window.__BP_TEST__));

    // Confirm .wb-bar genuinely has overflow-x: auto (so unportaled popovers WOULD be clipped)
    const wbBarOverflow = await page.evaluate(() => {
      const bar = document.querySelector('.wb-bar');
      const cs = bar ? getComputedStyle(bar) : null;
      return cs ? { overflowX: cs.overflowX, overflowY: cs.overflowY } : null;
    });
    assert.equal(wbBarOverflow?.overflowX, 'auto');
    assert.equal(wbBarOverflow?.overflowY, 'auto');

    // Real computeNativeWebCover: idle viewport has zero holes
    const idleCover = await page.evaluate(() => window.__BP_TEST__.computeStageCover());
    assert.deepEqual(idleCover, { full: false, holes: [] });

    // 1. Light theme: Downloads button stays persistently visible even when downloads list is empty
    await page.evaluate(() => {
      window.__BP_TEST__.setTheme('light');
      window.__BP_TEST__.setLang('zh');
      window.__BP_TEST__.setDownloads([]);
    });
    const dlBtn = page.locator('.bs-dl-btn');
    await dlBtn.waitFor({ state: 'visible' });
    await dlBtn.click();
    await assertUnclippedPopover(page, '.pop.bs-dl-pop', 'Empty Downloads popover');
    const dlPop = page.locator('.pop.bs-dl-pop');
    await dlPop.locator('.bs-dl-pop-empty').waitFor({ state: 'visible' });
    assert.match(await dlPop.innerText(), /暂无下载记录/);
    await saveShot(page, 'e2e-00-light-downloads-empty.png');
    await page.keyboard.press('Escape');
    await dlPop.waitFor({ state: 'hidden' });
    assert.equal(await dlBtn.isVisible(), true, 'Downloads button must stay visible after closing empty popover');

    // Restore downloads and verify active progress bars
    await page.evaluate(() => {
      window.__BP_TEST__.setDownloads([
        {
          id: 'ndl-1',
          name: 'dot-jump-game-v2.zip',
          url: 'https://gemini.google.com/export/dot-jump-game-v2.zip',
          state: 'inProgress',
          path: 'C:\\Users\\demo\\Downloads\\dot-jump-game-v2.zip',
          receivedBytes: 18_400_000,
          totalBytes: 50_000_000,
          updatedAt: Date.now(),
        },
        {
          id: 'ndl-2',
          name: 'stream-export.bin',
          url: 'https://gemini.google.com/export/stream-export.bin',
          state: 'inProgress',
          path: 'C:\\Users\\demo\\Downloads\\stream-export.bin',
          receivedBytes: 2_450_000,
          totalBytes: 0,
          updatedAt: Date.now() - 1000,
        },
        {
          id: 'ndl-3',
          name: 'design-spec.pdf',
          url: 'https://gemini.google.com/export/design-spec.pdf',
          state: 'completed',
          path: 'C:\\Users\\demo\\Downloads\\design-spec.pdf',
          receivedBytes: 1_248_576,
          totalBytes: 1_248_576,
          updatedAt: Date.now() - 5000,
        },
      ]);
    });
    await dlBtn.click();
    const dlPopInfo = await assertUnclippedPopover(page, '.pop.bs-dl-pop', 'Downloads popover');
    assert.match(await dlPop.innerText(), /dot-jump-game-v2\.zip/);
    assert.match(await dlPop.innerText(), /37%/);

    // Active disabled row must keep opacity: 1 (not washed out)
    const rowOpacity = await dlPop.locator('.bs-dl-row-trigger').first().evaluate((el) => getComputedStyle(el).opacity);
    assert.equal(rowOpacity, '1');

    // Live progress updates in-place
    await page.evaluate(() => window.__BP_TEST__.updateDownloadProgress('ndl-1', 34_000_000, 50_000_000));
    assert.match(await dlPop.innerText(), /68%/);
    const barWidth = await dlPop.locator('.bs-dl-bar-fill').first().evaluate((el) => el.style.width);
    assert.equal(barWidth, '68%');

    // Real computeNativeWebCover carves exact rounded hole for Downloads popover
    const dlCover = await page.evaluate(() => window.__BP_TEST__.computeStageCover());
    assert.equal(dlCover.full, false);
    assert.equal(dlCover.holes.length, 1);
    assert.equal(Math.round(dlCover.holes[0].w), 300);
    assert.equal(dlCover.holes[0].r, 12);

    await saveShot(page, 'e2e-01-light-downloads-progress.png');

    // 2. Opening & resizing right drawer shifts .bs-dl-btn left without resizing it -> popover MUST follow
    await page.evaluate(() => window.__BP_TEST__.setDrawerOpen(true, 360));
    await page.waitForTimeout(80);
    const alignedAfterDrawerOpen = await page.evaluate(() => {
      const btn = document.querySelector('.bs-dl-btn').getBoundingClientRect();
      const pop = document.querySelector('.pop.bs-dl-pop').getBoundingClientRect();
      return { btnRight: btn.right, popRight: pop.right, delta: Math.abs(btn.right - pop.right) };
    });
    assert.ok(
      alignedAfterDrawerOpen.delta <= 2,
      `Downloads popover must track button after drawer open (got delta=${alignedAfterDrawerOpen.delta})`,
    );

    // 3. Scrolling inside unrelated drawer scroller or .bs-dl-pop-list must NOT spam NativeWeb relayouts
    await page.evaluate(() => {
      // Add many rows so .bs-dl-pop-list itself is scrollable
      const many = Array.from({ length: 12 }, (_, i) => ({
        id: `ndl-many-${i}`,
        name: `archive-${i}.zip`,
        url: `https://example.com/archive-${i}.zip`,
        state: i === 0 ? 'inProgress' : 'completed',
        path: `C:\\Users\\demo\\Downloads\\archive-${i}.zip`,
        receivedBytes: i === 0 ? 34_000_000 : 1_000_000,
        totalBytes: i === 0 ? 50_000_000 : 1_000_000,
        updatedAt: Date.now() - i * 1000,
      }));
      window.__BP_TEST__.setDownloads(many);
    });
    await page.waitForTimeout(60);
    await page.evaluate(() => {
      window.__BP_TEST__.resetRelayoutCount();
      const popList = document.querySelector('.bs-dl-pop-list');
      const drawerScroll = document.querySelector('[data-testid="unrelated-scroller"]');
      popList.scrollTop = 120;
      popList.dispatchEvent(new Event('scroll'));
      drawerScroll.scrollTop = 240;
      drawerScroll.dispatchEvent(new Event('scroll'));
    });
    await page.waitForTimeout(40);
    const spuriousRelayouts = await page.evaluate(() => window.__BP_TEST__.getRelayoutCount());
    assert.equal(spuriousRelayouts, 0, 'Unrelated scroll events must not trigger NativeWeb overlay relayout');

    await page.evaluate(() => window.__BP_TEST__.setDrawerOpen(false));
    await page.waitForTimeout(60);
    // Restore compact 3-item list for subsequent tests
    await page.evaluate(() => {
      window.__BP_TEST__.setDownloads([
        {
          id: 'ndl-1',
          name: 'dot-jump-game-v2.zip',
          url: 'https://gemini.google.com/export/dot-jump-game-v2.zip',
          state: 'inProgress',
          path: 'C:\\Users\\demo\\Downloads\\dot-jump-game-v2.zip',
          receivedBytes: 34_000_000,
          totalBytes: 50_000_000,
          updatedAt: Date.now(),
        },
        {
          id: 'ndl-2',
          name: 'stream-export.bin',
          url: 'https://gemini.google.com/export/stream-export.bin',
          state: 'inProgress',
          path: 'C:\\Users\\demo\\Downloads\\stream-export.bin',
          receivedBytes: 2_450_000,
          totalBytes: 0,
          updatedAt: Date.now() - 1000,
        },
        {
          id: 'ndl-3',
          name: 'design-spec.pdf',
          url: 'https://gemini.google.com/export/design-spec.pdf',
          state: 'completed',
          path: 'C:\\Users\\demo\\Downloads\\design-spec.pdf',
          receivedBytes: 1_248_576,
          totalBytes: 1_248_576,
          updatedAt: Date.now() - 5000,
        },
      ]);
    });

    // 4. Clicking Cancel inside portaled popover must NOT dismiss popover before click handler runs
    const cancelBtn = dlPop.locator('.bs-dl-row-acts.always button').nth(1);
    await cancelBtn.click();
    assert.deepEqual(await page.evaluate(() => window.__BP_TEST__.getCanceledIds()), ['ndl-2']);
    assert.equal(await dlPop.isVisible(), true);

    // 5. Clicking download button again toggles popover closed
    await dlBtn.click();
    await dlPop.waitFor({ state: 'hidden' });

    // 6. Download start auto-pops immediately with progress bar + Escape cancels auto-pop cleanly
    await page.evaluate(() => {
      window.__BP_TEST__.triggerDownloadStart({
        id: 'ndl-4',
        name: 'model-weights.tar.gz',
        url: 'https://example.com/model-weights.tar.gz',
        state: 'inProgress',
        path: 'C:\\Users\\demo\\Downloads\\model-weights.tar.gz',
        receivedBytes: 12_000_000,
        totalBytes: 100_000_000,
        updatedAt: Date.now(),
      });
    });
    await assertUnclippedPopover(page, '.pop.bs-dl-pop', 'Auto-popped Downloads popover');
    assert.match(await dlPop.innerText(), /model-weights\.tar\.gz/);
    assert.match(await dlPop.innerText(), /12%/);

    // Dark theme screenshot with active download progress popover
    await page.evaluate(() => window.__BP_TEST__.setTheme('dark'));
    await page.waitForTimeout(220);
    await saveShot(page, 'e2e-02-dark-downloads-progress.png');
    await page.keyboard.press('Escape');
    await dlPop.waitFor({ state: 'hidden' });

    // 7. Zoom popover inside .wb-addr inside .wb-bar: unclipped, interactive, AND detected by computeNativeWebCover even with thin top-edge overlap
    await page.evaluate(() => window.__BP_TEST__.setTheme('light'));
    await page.locator('.bs-zoom-btn').click();
    await assertUnclippedPopover(page, '.pop.bs-zoom-pop', 'Zoom popover');
    const zoomCover = await page.evaluate(() => window.__BP_TEST__.computeStageCover());
    assert.equal(zoomCover.holes.length, 1, 'computeNativeWebCover must detect thin top-edge zoom popover overlap');
    await page.locator('.pop.bs-zoom-pop button').nth(1).click();
    assert.equal(await page.evaluate(() => window.__BP_TEST__.getZoom()), 1.1);
    await saveShot(page, 'e2e-03-light-zoom-popover.png');
    await page.keyboard.press('Escape');
    await page.locator('.pop.bs-zoom-pop').waitFor({ state: 'hidden' });

    // 8. Bookmark star popover inside .wb-bar: unclipped + carved by computeNativeWebCover
    await page.getByTestId('star-btn').click();
    await assertUnclippedPopover(page, '.pop.bs-bm-pop', 'Bookmark star popover');
    const bmStarCover = await page.evaluate(() => window.__BP_TEST__.computeStageCover());
    assert.equal(bmStarCover.holes.length, 1);
    await page.keyboard.press('Escape');
    await page.locator('.pop.bs-bm-pop').waitFor({ state: 'hidden' });

    // 9. Bookmark folder dropdown: portaled, unclipped, carved, AND recovers cleanly after hide/show & overflow reflow
    await page.locator('button.bs-bm-chip.folder').click();
    await assertUnclippedPopover(page, '.pop.bs-bm-folder-pop', 'Bookmark folder popover');
    const bmFolderCover = await page.evaluate(() => window.__BP_TEST__.computeStageCover());
    assert.equal(bmFolderCover.holes.length, 1);
    await saveShot(page, 'e2e-04-light-bookmark-folder.png');

    // Hide bookmarks bar while folder is open -> menu resets (no stuck hidden portal when re-shown)
    await page.evaluate(() => window.__BP_TEST__.setBookmarksVisible(false));
    await page.locator('.pop.bs-bm-folder-pop').waitFor({ state: 'detached' });
    await page.evaluate(() => window.__BP_TEST__.setBookmarksVisible(true));
    await page.waitForTimeout(40);
    assert.equal(await page.locator('.pop.bs-bm-folder-pop').count(), 0, 'Re-showing bar must not resurrect stale folder menu');

    // Re-open folder -> shrink viewport so folder moves into overflow -> widen back -> re-clicking folder must render visibly!
    await page.locator('button.bs-bm-chip.folder').click();
    await assertUnclippedPopover(page, '.pop.bs-bm-folder-pop', 'Re-opened bookmark folder popover');
    await page.setViewportSize({ width: 340, height: 700 });
    await page.waitForTimeout(80);
    assert.equal(await page.locator('.pop.bs-bm-folder-pop').count(), 0, 'Folder moving into overflow must close and reset');
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.waitForTimeout(80);
    await page.locator('button.bs-bm-chip.folder').click();
    await assertUnclippedPopover(page, '.pop.bs-bm-folder-pop', 'Re-mounted bookmark folder popover after overflow roundtrip');
    await page.keyboard.press('Escape');
    await page.locator('.pop.bs-bm-folder-pop').waitFor({ state: 'hidden' });

    // 10. NativeWeb computeNativeWebCover edge cases:
    //     (a) visibility: hidden overlay ignored
    //     (b) non-portaled dropdown inside painted top bar bleeding 0.3px into stage is NOT swallowed by top bar
    const edgeCover = await page.evaluate(() => {
      const stage = document.querySelector('[data-testid="native-stage"]');
      const sr = stage.getBoundingClientRect();

      const hiddenPop = document.createElement('div');
      hiddenPop.className = 'pop';
      hiddenPop.style.cssText = `position:fixed;left:${sr.left + 20}px;top:${sr.top + 20}px;width:120px;height:60px;visibility:hidden;background:#fff;`;
      document.body.appendChild(hiddenPop);
      const resHidden = window.__BP_TEST__.computeStageCover();
      hiddenPop.remove();

      const topBar = document.createElement('div');
      topBar.style.cssText = `position:fixed;left:${sr.left}px;top:${sr.top - 29.7}px;width:400px;height:30px;background:#f6f8fb;z-index:35;overflow:visible;`;
      const childPop = document.createElement('div');
      childPop.className = 'pop';
      childPop.style.cssText = 'position:absolute;left:40px;top:30px;bottom:auto;right:auto;width:180px;height:90px;background:#ffffff;border-radius:10px;';
      topBar.appendChild(childPop);
      document.body.appendChild(topBar);
      const resBleed = window.__BP_TEST__.computeStageCover();
      topBar.remove();

      return { resHidden, resBleed };
    });
    assert.deepEqual(edgeCover.resHidden, { full: false, holes: [] }, 'visibility: hidden overlay must produce zero holes');
    assert.equal(edgeCover.resBleed.holes.length, 1, 'Painted top bar with 0.3px subpixel bleed must not swallow child popover');
    assert.equal(Math.round(edgeCover.resBleed.holes[0].w), 180);
    assert.equal(Math.round(edgeCover.resBleed.holes[0].h), 90);

    // 11. Narrow split-pane viewport (where .wb-bar scrolls horizontally) still clamps Downloads popover cleanly
    await page.setViewportSize({ width: 520, height: 700 });
    await dlBtn.scrollIntoViewIfNeeded();
    await dlBtn.click();
    await assertUnclippedPopover(page, '.pop.bs-dl-pop', 'Narrow viewport Downloads popover');
    await saveShot(page, 'e2e-05-narrow-downloads-popover.png');

    assert.deepEqual(errors, [], `Unexpected page errors: ${errors.join('; ')}`);
    console.log(JSON.stringify({ ok: true, dlPopInfo, alignedAfterDrawerOpen, spuriousRelayouts, manifest }, null, 2));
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
