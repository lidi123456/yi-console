// Playwright browser regression test for viewport-centered frosted sync pill:
// verifies 0px layout shift (scrollHeight & message Y positions unchanged when pill appears/disappears),
// viewport vertical & horizontal centering across bottom/scrolled-up/cold-empty/narrow-sidecar states,
// concise bilingual labels, frosted backdrop-filter + non-blocking anchor, smooth fade-out,
// scrolled-up independence from jump-bottom, connecting -> syncing handoff, offline silence,
// clickable in-place error retry pill, static read-only ChatView (SubagentTab) never showing sync pill,
// cold empty hydration, and notification scroll-to-bottom.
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

async function assertCenteredInChat(page, label) {
  const m = await page.evaluate(() => {
    const chat = document.querySelector('.chat');
    const badge = document.querySelector('.chat-sync-badge:not(.is-leaving)');
    const anchor = document.querySelector('.chat-sync-float-anchor');
    if (!chat || !badge || !anchor) return null;
    const cr = chat.getBoundingClientRect();
    const br = badge.getBoundingClientRect();
    const cs = getComputedStyle(badge);
    const as = getComputedStyle(anchor);
    return {
      chatCenterX: cr.left + cr.width / 2,
      chatCenterY: cr.top + cr.height / 2,
      badgeCenterX: br.left + br.width / 2,
      badgeCenterY: br.top + br.height / 2,
      badgeWidth: br.width,
      badgeHeight: br.height,
      anchorHeight: anchor.getBoundingClientRect().height,
      anchorPointerEvents: as.pointerEvents,
      backdropFilter: cs.backdropFilter || cs.webkitBackdropFilter || '',
      userSelect: cs.userSelect,
      webkitUserSelect: cs.webkitUserSelect,
    };
  });
  assert.ok(m, `${label}: chat and sync badge must be present`);
  assert.equal(m.anchorHeight, 0, `${label}: floating anchor must take 0px height`);
  assert.equal(m.anchorPointerEvents, 'none', `${label}: floating anchor must not intercept clicks/scroll`);
  assert.match(m.backdropFilter, /blur\(/, `${label}: sync pill must apply backdrop-filter blur`);
  assert.equal(m.userSelect, 'none', `${label}: sync pill must disallow text selection`);
  assert.equal(m.webkitUserSelect, 'none', `${label}: sync pill must set -webkit-user-select: none`);
  assert.ok(
    Math.abs(m.badgeCenterX - m.chatCenterX) <= 6,
    `${label}: badge must be horizontally centered (badgeX=${m.badgeCenterX}, chatX=${m.chatCenterX})`,
  );
  assert.ok(
    Math.abs(m.badgeCenterY - m.chatCenterY) <= 8,
    `${label}: badge must be vertically centered in chat viewport (badgeY=${m.badgeCenterY}, chatY=${m.chatCenterY})`,
  );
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

    // 1. Centered frosted sync pill appears after ~120ms, outside .chat-inner, with concise status text
    const badge = page.locator('.chat-sync-badge:not(.is-leaving)');
    await badge.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(200);
    assert.equal(await page.locator('.chat-inner .chat-sync-badge').count(), 0, 'badge must sit outside .chat-inner');
    assert.equal(await page.locator('.chat-sync-tail').count(), 0, 'no inline tail inside message flow');
    assert.equal(await page.locator('.chat-loading').count(), 0, 'no legacy loading block inside .chat-inner');
    assert.equal((await badge.innerText()).trim(), '同步中…', 'warm syncing pill must show concise zh syncing text');
    assert.equal(await badge.locator('.status-spin').count(), 1, 'spinner SVG must be present');
    await assertCenteredInChat(page, 'warm-bottom-light');

    const anchorMetrics = await page.evaluate(() => {
      const chat = document.querySelector('.chat');
      const lastMsg = document.querySelector('.chat-inner > :last-child');
      return {
        scrollHeight: chat ? chat.scrollHeight : -1,
        lastMsgBottom: lastMsg ? Math.round(lastMsg.getBoundingClientRect().bottom) : -1,
      };
    });
    await saveShot(page, 'sync-float-01-light.png');

    // 2. Completing sync with no new messages causes ZERO layout shift (0px scrollHeight & message position delta)
    await page.evaluate(() => window.__fixture.completeSyncWithoutNewMessages());
    await page.waitForFunction(() => document.querySelectorAll('.chat-sync-badge').length === 0, null, { timeout: 1500 });
    const afterMetrics = await page.evaluate(() => {
      const chat = document.querySelector('.chat');
      const lastMsg = document.querySelector('.chat-inner > :last-child');
      return {
        scrollHeight: chat ? chat.scrollHeight : -1,
        lastMsgBottom: lastMsg ? Math.round(lastMsg.getBoundingClientRect().bottom) : -1,
      };
    });
    assert.equal(afterMetrics.scrollHeight, anchorMetrics.scrollHeight, 'scrollHeight must not change when badge disappears');
    assert.equal(afterMetrics.lastMsgBottom, anchorMetrics.lastMsgBottom, 'messages must not jump when badge disappears');

    // 3. Re-enter syncing, scroll up: pill stays centered in viewport while jump-bottom works independently
    await page.evaluate(() => {
      window.__fixture.setState({
        info: { ...window.__fixture.getState().info, lastSeq: 42 },
        syncing: true,
        subscribed: false,
      });
    });
    await badge.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(200);
    const chatBox = page.locator('.chat');
    await chatBox.evaluate((el) => {
      el.scrollTop = 40;
      el.dispatchEvent(new Event('scroll'));
    });
    await page.locator('.jump-bottom').waitFor({ state: 'visible', timeout: 2000 });
    await assertCenteredInChat(page, 'warm-scrolled-up');
    await saveShot(page, 'sync-float-02-scrolled-up.png');

    // Verify connecting copy and English copy
    await page.evaluate(() => {
      window.__fixture.setState({ hostStatus: 'connecting' });
    });
    await page.waitForTimeout(220);
    assert.equal((await badge.innerText()).trim(), '连接中…', 'connecting pill must show concise zh connecting text');
    await page.evaluate(() => {
      window.__fixture.setLang('en');
      window.__fixture.setState({ hostStatus: 'connected', syncing: true });
    });
    await page.waitForTimeout(220);
    assert.equal((await badge.innerText()).trim(), 'Syncing…', 'English syncing pill must show concise en text');
    await page.evaluate(() => window.__fixture.setLang('zh'));

    // Click jump-bottom -> returns smoothly to bottom, then slow upward scroll from bottom stays at gap=70 without snapping back
    await page.locator('.jump-bottom').click();
    await page.waitForFunction(() => {
      const el = document.querySelector('.chat');
      return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < 10;
    });
    await page.waitForFunction(() => document.querySelectorAll('.jump-bottom').length === 0);
    await chatBox.evaluate((el) => {
      el.scrollTop = Math.max(0, el.scrollHeight - el.clientHeight - 70);
      el.dispatchEvent(new Event('scroll'));
    });
    await page.waitForTimeout(40);
    const gapAfterSlowUp = await chatBox.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
    assert.ok(Math.abs(gapAfterSlowUp - 70) <= 4, `slow upward scroll must not snap back (gap=${gapAfterSlowUp})`);

    // 4. Disconnected host must hide badge cleanly
    await page.evaluate(() => {
      window.__fixture.setState({ hostStatus: 'disconnected', syncing: true });
    });
    await page.waitForFunction(() => document.querySelectorAll('.chat-sync-badge').length === 0, null, { timeout: 1500 });

    // 5. Sync error -> immediate clickable centered retry pill (light & dark); clicking swaps immediately to spinner pill
    await page.evaluate(() => {
      window.__fixture.setState({
        hostStatus: 'connected',
        loaded: false,
        syncing: false,
        subscribed: false,
        syncError: 'RPC timeout',
      });
    });
    const errBadge = page.locator('.chat-sync-badge.is-error:not(.is-leaving) .chat-sync-badge-btn');
    await errBadge.waitFor({ state: 'visible', timeout: 1000 });
    await page.waitForTimeout(200);
    assert.equal((await errBadge.innerText()).trim(), '同步失败 · 重试', 'error retry pill must show failure + retry label');
    await assertCenteredInChat(page, 'error-light');
    await saveShot(page, 'sync-float-03-error-light.png');

    await page.evaluate(() => window.__fixture.setTheme('dark'));
    await page.waitForTimeout(50);
    await saveShot(page, 'sync-float-04-error-dark.png');

    await errBadge.click();
    assert.equal(await page.evaluate(() => window.__fixture.getState().retryCount), 1);
    assert.equal(await page.locator('.chat-sync-badge.is-error:not(.is-leaving)').count(), 0, 'error pill must switch immediately on click');
    assert.equal(await page.locator('.chat-sync-badge:not(.is-error):not(.is-leaving) .status-spin').count(), 1, 'spinner must appear immediately on Retry');
    assert.equal((await badge.innerText()).trim(), '同步中…', 'clicking retry must immediately return to syncing label');
    await page.waitForTimeout(60);
    await saveShot(page, 'sync-float-05-syncing-dark.png');

    // 6. Sync completes with new reply -> badge fades out, new reply appears
    await page.evaluate(() => window.__fixture.completeSyncWithNewReply());
    await page.locator('.msg-assistant:has-text("All changes are complete")').waitFor();
    await page.waitForFunction(() => document.querySelectorAll('.chat-sync-badge').length === 0, null, { timeout: 1500 });

    // 7. Notification open scrolls mounted view to bottom
    await chatBox.evaluate((el) => {
      el.scrollTop = 40;
      el.dispatchEvent(new Event('scroll'));
    });
    await page.evaluate(() => window.__fixture.openViaNotification('sess-sync-1'));
    await page.waitForFunction(() => {
      const el = document.querySelector('.chat');
      return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < 20;
    });

    // 8. Static read-only ChatView (SubagentTab pattern: hostId + info.lastSeq > 0, no stream props) NEVER shows sync badge
    await page.evaluate(() => {
      window.__fixture.setTheme('light');
      window.__fixture.setState({
        readOnlyMode: true,
        info: { ...window.__fixture.getState().info, lastSeq: 99 },
      });
    });
    await page.waitForTimeout(300);
    assert.equal(await page.locator('.chat-sync-badge').count(), 0, 'read-only SubagentTab ChatView must never show sync pill');

    // 9. Cold unloaded session suppresses empty-state flash while hydrating and shows centered loading pill
    await page.evaluate(() => {
      window.__fixture.setState({
        readOnlyMode: false,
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

    await page.evaluate(() => {
      window.__fixture.setState({ loading: true, hydrating: false });
    });
    await page.locator('.chat-sync-badge:not(.is-leaving) .status-spin').waitFor({ state: 'visible', timeout: 1000 });
    await page.waitForTimeout(200);
    assert.equal((await badge.innerText()).trim(), '加载中…', 'cold empty loading pill must show concise zh loading text');
    await assertCenteredInChat(page, 'cold-empty-light');
    await saveShot(page, 'sync-float-06-cold-empty.png');

    // 10. Narrow sidecar / mobile viewport still centers cleanly without overflowing
    await page.setViewportSize({ width: 360, height: 700 });
    await page.waitForTimeout(80);
    await assertCenteredInChat(page, 'narrow-cold-empty');
    await saveShot(page, 'sync-float-07-narrow.png');

    // 11. Cold load completing with messages must keep "加载中…" throughout the 160ms fade-out (no flash to "同步中…")
    await page.evaluate(() => {
      const seen = [];
      const record = () => {
        for (const el of document.querySelectorAll('.chat-sync-badge')) {
          seen.push({ text: el.innerText.trim(), leaving: el.classList.contains('is-leaving') });
        }
      };
      const obs = new MutationObserver(record);
      obs.observe(document.querySelector('.chat'), {
        childList: true,
        subtree: true,
        characterData: true,
        attributes: true,
        attributeFilter: ['class'],
      });
      window.__leavingCheck = { seen, stop: () => obs.disconnect() };
      window.__fixture.completeColdLoadWithMessages();
    });
    await page.waitForFunction(() => document.querySelectorAll('.chat-sync-badge').length === 0, null, { timeout: 1500 });
    const leavingSamples = await page.evaluate(() => {
      window.__leavingCheck.stop();
      return window.__leavingCheck.seen;
    });
    assert.ok(leavingSamples.some((s) => s.leaving), 'cold load completion must enter leaving fade-out state');
    assert.ok(
      leavingSamples.every((s) => s.text === '加载中…'),
      `cold load fade-out must keep "加载中…" without flashing "同步中…" (saw: ${JSON.stringify(leavingSamples)})`,
    );

    // 12. Scrolling up to load older history shows the exact same viewport-centered frosted loading pill with 0px shift
    await page.setViewportSize({ width: 1120, height: 760 });
    await page.evaluate(() => {
      window.__fixture.setTheme('light');
      window.__fixture.setLang('zh');
      window.__fixture.enterScrollOlderSession();
    });
    await page.locator('.msg-user:has-text("Recent turn 1:")').waitFor();
    await page.waitForTimeout(80);
    assert.equal(await page.locator('.chat-sync-badge').count(), 0, 'caught-up session must not show sync pill before scrolling up');

    // Scroll partway up first (as a user scrolling up from bottom), then reach top (<40px) to trigger onLoadOlder
    await page.locator('.chat').evaluate((el) => {
      el.scrollTop = 120;
      el.dispatchEvent(new Event('scroll'));
    });
    await page.locator('.jump-bottom').waitFor({ state: 'visible', timeout: 2000 });

    const olderBeforeMetrics = await page.evaluate(() => {
      const chat = document.querySelector('.chat');
      chat.scrollTop = 0;
      chat.dispatchEvent(new Event('scroll'));
      const firstMsg = document.querySelector('[data-key="e101"]');
      return {
        scrollTop: chat.scrollTop,
        scrollHeight: chat.scrollHeight,
        firstMsgTop: firstMsg ? Math.round(firstMsg.getBoundingClientRect().top) : -1,
        loadOlderCalls: window.__fixture.getState().loadOlderCalls,
        loadingOlder: window.__fixture.getState().loadingOlder,
      };
    });
    assert.equal(olderBeforeMetrics.loadOlderCalls, 1, 'scrolling to top must trigger onLoadOlder');
    assert.equal(olderBeforeMetrics.loadingOlder, true, 'scrolling to top must enter loadingOlder state');

    await badge.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(200);
    assert.equal(await page.locator('.chat-inner .chat-sync-badge').count(), 0, 'older-loading badge must sit outside .chat-inner');
    assert.equal((await badge.innerText()).trim(), '加载中…', 'older-loading pill must match session-open zh loading copy');
    assert.equal(await badge.getAttribute('aria-label'), '正在加载更早的消息…', 'older-loading pill must expose zh aria-label');
    assert.equal(await badge.locator('.status-spin').count(), 1, 'older-loading pill must render StatusSpinner');
    await assertCenteredInChat(page, 'loading-older-top-light');

    const olderDuringMetrics = await page.evaluate(() => {
      const chat = document.querySelector('.chat');
      const firstMsg = document.querySelector('[data-key="e101"]');
      return {
        scrollHeight: chat.scrollHeight,
        firstMsgTop: firstMsg ? Math.round(firstMsg.getBoundingClientRect().top) : -1,
      };
    });
    assert.equal(olderDuringMetrics.scrollHeight, olderBeforeMetrics.scrollHeight, 'older-loading pill must cause 0px scrollHeight shift');
    assert.equal(olderDuringMetrics.firstMsgTop, olderBeforeMetrics.firstMsgTop, 'older-loading pill must not shift top message');
    await saveShot(page, 'sync-float-08-older-light.png');

    // Verify dark mode and English label for older-history loading pill
    await page.evaluate(() => {
      window.__fixture.setTheme('dark');
    });
    await page.waitForTimeout(60);
    await assertCenteredInChat(page, 'loading-older-top-dark');
    await saveShot(page, 'sync-float-09-older-dark.png');

    await page.evaluate(() => {
      window.__fixture.setLang('en');
    });
    await page.waitForTimeout(50);
    assert.equal((await badge.innerText()).trim(), 'Loading…', 'older-loading pill must match session-open en loading copy');
    assert.equal(await badge.getAttribute('aria-label'), 'Loading earlier messages…', 'older-loading pill must expose en aria-label');
    await page.evaluate(() => {
      window.__fixture.setLang('zh');
      window.__fixture.setTheme('light');
    });
    await page.waitForTimeout(40);

    // Completing loadOlder prepends history, preserves top message viewport position via keepFrom, and fades out keeping "加载中…"
    await page.evaluate(() => {
      const seen = [];
      const record = () => {
        for (const el of document.querySelectorAll('.chat-sync-badge')) {
          seen.push({ text: el.innerText.trim(), leaving: el.classList.contains('is-leaving') });
        }
      };
      const obs = new MutationObserver(record);
      obs.observe(document.querySelector('.chat'), {
        childList: true,
        subtree: true,
        characterData: true,
        attributes: true,
        attributeFilter: ['class'],
      });
      window.__olderLeavingCheck = { seen, stop: () => obs.disconnect() };
      window.__fixture.completeLoadOlderWithHistory(true);
    });
    await page.locator('.msg-user:has-text("Older turn 1:")').waitFor();
    await page.waitForFunction(() => document.querySelectorAll('.chat-sync-badge').length === 0, null, { timeout: 1500 });
    const olderAfter = await page.evaluate(() => {
      window.__olderLeavingCheck.stop();
      const firstMsg = document.querySelector('[data-key="e101"]');
      return {
        seen: window.__olderLeavingCheck.seen,
        firstMsgTop: firstMsg ? Math.round(firstMsg.getBoundingClientRect().top) : -1,
      };
    });
    assert.ok(olderAfter.seen.some((s) => s.leaving), 'older load completion must enter leaving fade-out state');
    assert.ok(
      olderAfter.seen.every((s) => s.text === '加载中…'),
      `older load fade-out must keep "加载中…" without flashing "同步中…" (saw: ${JSON.stringify(olderAfter.seen)})`,
    );
    assert.ok(
      Math.abs(olderAfter.firstMsgTop - olderBeforeMetrics.firstMsgTop) <= 4,
      `prepending older messages must preserve anchor message Y (before=${olderBeforeMetrics.firstMsgTop}, after=${olderAfter.firstMsgTop})`,
    );

    // 13. Fast local loadOlder (<120ms) must not flash the floating pill
    const fastFlashCount = await page.evaluate(async () => {
      let sawBadge = 0;
      const obs = new MutationObserver(() => {
        if (document.querySelector('.chat-sync-badge')) sawBadge++;
      });
      obs.observe(document.querySelector('.chat'), { childList: true, subtree: true });
      window.__fixture.setState({ loadingOlder: true });
      await new Promise((r) => setTimeout(r, 35));
      window.__fixture.setState({ loadingOlder: false });
      await new Promise((r) => setTimeout(r, 220));
      obs.disconnect();
      return sawBadge;
    });
    assert.equal(fastFlashCount, 0, 'fast local loadOlder (<120ms) must not flash the floating loading pill');

    // 14. Stale loadingOlder with hasMore=false on a cleared empty session must stay silent (no loading pill, empty state visible)
    await page.evaluate(() => {
      window.__fixture.setState({
        events: [],
        hasMore: false,
        loadingOlder: true,
        loaded: true,
        loading: false,
        hydrating: false,
        syncing: false,
        subscribed: true,
      });
    });
    await page.waitForTimeout(220);
    assert.equal(await page.locator('.chat-sync-badge').count(), 0, 'stale loadingOlder with hasMore=false must not show loading pill');
    assert.equal(await page.locator('.empty').count(), 1, 'cleared empty session must keep empty state visible');

    assert.deepEqual(errors, [], `Unexpected page errors: ${errors.join('; ')}`);
    await fs.writeFile(path.join(OUT_DIR, 'manifest.json'), JSON.stringify(manifest, null, 2));
    console.log('ALL CENTERED SYNC PILL E2E ASSERTIONS PASSED:', manifest.map((m) => m.name).join(', '));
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
