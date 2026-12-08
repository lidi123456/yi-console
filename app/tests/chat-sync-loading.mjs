// Playwright browser regression test for Option A chat sync loading indicators
// (inline tail row, scrolled-up floating pill fallback, connecting -> syncing handoff,
// offline silence, sync error + inline retry, cold empty hydration, and notification scroll-to-bottom).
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

const PORT = 4192;
const APP_DIR = process.env.YI_APP_DIR || 'D:\\agent-build\\yi-console\\app';
const BASE = `http://127.0.0.1:${PORT}`;

const vite = spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], {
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

try {
  await waitServer(`${BASE}/tests/chat-sync-loading.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 1120, height: 760 },
      deviceScaleFactor: 2,
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/tests/chat-sync-loading.html`);

    // 1. Cached messages + known-behind syncing: inline tail row appears after ~120ms, no top loading row
    const tail = page.locator('.chat-sync-tail');
    await tail.waitFor({ state: 'visible', timeout: 2000 });
    assert.equal(await page.locator('.chat-loading.top').count(), 0, 'legacy top loading banner must be gone');
    assert.match(await tail.innerText(), /正在同步最新消息/);
    assert.equal(await page.locator('.chat-sync-pill').count(), 0, 'no floating pill while scrolled at bottom');
    await saveShot(page, 'sync-01-tail-light.png');

    // 2. Slow upward scroll across 56..96px gap must NEVER snap back to bottom (ri-0 regression),
    //    and floating pill appears strictly above 96px and hides on downward scroll without yanking.
    const chatBox = page.locator('.chat');
    for (const targetGap of [64, 75, 88]) {
      const actualGap = await chatBox.evaluate((el, g) => {
        el.scrollTop = Math.max(0, el.scrollHeight - el.clientHeight - g);
        el.dispatchEvent(new Event('scroll'));
        return el.scrollHeight - el.scrollTop - el.clientHeight;
      }, targetGap);
      await page.waitForTimeout(40);
      const afterGap = await chatBox.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
      assert.ok(
        Math.abs(afterGap - actualGap) <= 4,
        `slow upward scroll at gap=${targetGap} must not snap back (before=${actualGap}, after=${afterGap})`,
      );
      assert.equal(await page.locator('.chat-sync-pill').count(), 0, `pill must stay hidden at gap=${targetGap}`);
    }

    // Scroll above 96px -> floating pill appears; scrolling down to gap=88 hides pill without snapping to bottom
    await chatBox.evaluate((el) => {
      el.scrollTop = Math.max(0, el.scrollHeight - el.clientHeight - 130);
      el.dispatchEvent(new Event('scroll'));
    });
    const pill = page.locator('.chat-sync-pill');
    await pill.waitFor({ state: 'visible', timeout: 2000 });
    const downGap = await chatBox.evaluate((el) => {
      el.scrollTop = Math.max(0, el.scrollHeight - el.clientHeight - 88);
      el.dispatchEvent(new Event('scroll'));
      return el.scrollHeight - el.scrollTop - el.clientHeight;
    });
    await page.waitForTimeout(40);
    const downAfterGap = await chatBox.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
    assert.ok(Math.abs(downAfterGap - downGap) <= 4, `crossing back below 96px must not yank scroll (before=${downGap}, after=${downAfterGap})`);
    assert.equal(await page.locator('.chat-sync-pill').count(), 0);

    // Scroll far up away from bottom -> floating pill replaces jump-bottom; clicking pill scrolls to bottom
    await chatBox.evaluate((el) => {
      el.scrollTop = 60;
      el.dispatchEvent(new Event('scroll'));
    });
    await pill.waitFor({ state: 'visible', timeout: 2000 });
    assert.equal(await page.locator('.jump-bottom').count(), 0, 'floating pill replaces jump-bottom cleanly');
    assert.match(await pill.innerText(), /正在同步最新消息/);
    await saveShot(page, 'sync-02-pill-scrolled-up.png');

    // Click floating pill -> scrolls back to bottom and hides floating pill
    await pill.click();
    await page.waitForFunction(() => {
      const el = document.querySelector('.chat');
      return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < 20;
    });
    assert.equal(await page.locator('.chat-sync-pill').count(), 0);

    // 3. Connecting -> Syncing seamless transition + offline silence
    await page.evaluate(() => {
      window.__fixture.setState({ hostStatus: 'connecting', syncing: false });
    });
    await page.waitForFunction(() => {
      const el = document.querySelector('.chat-sync-tail');
      return !!el && el.textContent.includes('正在连接主机');
    });
    await saveShot(page, 'sync-03-connecting.png');

    // Disconnected host must not spin
    await page.evaluate(() => {
      window.__fixture.setState({ hostStatus: 'disconnected', syncing: true });
    });
    assert.equal(await page.locator('.chat-sync-tail').count(), 0, 'disconnected host must stay quiet');

    // 4. Sync failed -> immediate inline error + Retry button (both tail and scrolled-up pill)
    await page.evaluate(() => {
      window.__fixture.setState({
        hostStatus: 'connected',
        loaded: false,
        syncing: false,
        subscribed: false,
        syncError: 'RPC timeout',
      });
    });
    const errTail = page.locator('.chat-sync-tail.is-error');
    await errTail.waitFor({ state: 'visible', timeout: 1000 });
    assert.match(await errTail.innerText(), /同步失败/);
    await saveShot(page, 'sync-04-error-light.png');

    // Dark theme check on error + syncing states
    await page.evaluate(() => window.__fixture.setTheme('dark'));
    await page.waitForTimeout(50);
    await saveShot(page, 'sync-05-error-dark.png');

    // Click inline Retry -> immediately swaps error out for syncing spinner with zero stale-error window (ri-1 regression)
    await errTail.locator('.chat-sync-retry').click();
    assert.equal(await page.evaluate(() => window.__fixture.getState().retryCount), 1);
    assert.equal(await page.locator('.chat-sync-tail.is-error').count(), 0, 'stale error must clear immediately on Retry');
    assert.equal(await page.locator('.chat-sync-tail:not(.is-error)').count(), 1, 'syncing spinner must replace error immediately');
    await saveShot(page, 'sync-06-syncing-dark.png');

    // 5. Sync completes with new reply -> tail loading disappears immediately and new reply appears
    await page.evaluate(() => window.__fixture.completeSyncWithNewReply());
    assert.equal(await page.locator('.chat-sync-tail').count(), 0);
    await page.locator('.msg-assistant:has-text("All changes are complete")').waitFor();

    // 6. Notification open clears mid-scroll and scrolls to bottom even when already mounted & scrolled up
    await chatBox.evaluate((el) => {
      el.scrollTop = 40;
    });
    await page.waitForFunction(() => {
      const el = document.querySelector('.chat');
      return !!el && el.scrollTop < 100;
    });
    await page.evaluate(() => window.__fixture.openViaNotification('sess-sync-1'));
    await page.waitForFunction(() => {
      const el = document.querySelector('.chat');
      return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < 20;
    });

    // 7. Cold unloaded session (hydrating) suppresses empty-state flash
    await page.evaluate(() => {
      window.__fixture.setTheme('light');
      window.__fixture.setState({
        sessionId: 'sess-cold',
        events: [],
        info: { ...window.__fixture.getState().info, id: 'sess-cold', lastSeq: 12 },
        hostStatus: 'connected',
        loaded: false,
        loading: false,
        hydrating: true,
        syncing: false,
        subscribed: false,
        contiguousSeq: 0,
        maxSeq: 0,
        syncError: null,
      });
    });
    assert.equal(await page.locator('.empty').count(), 0, 'must not flash empty state while hydrating');

    // English locale check on connecting + syncing
    await page.evaluate(() => {
      window.__fixture.setLang('en');
      window.__fixture.setState({ loading: true, hydrating: false });
    });
    await page.locator('.chat-loading:has-text("Fetching messages from host")').waitFor();

    assert.deepEqual(errors, [], `Unexpected page errors: ${errors.join('; ')}`);
    await fs.writeFile(path.join(OUT_DIR, 'manifest.json'), JSON.stringify(manifest, null, 2));
    console.log('ALL CHAT SYNC LOADING E2E ASSERTIONS PASSED:', manifest.map((m) => m.name).join(', '));
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    try {
      execFileSync('taskkill', ['/PID', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
    } catch {
      /* already exited */
    }
  }
}
