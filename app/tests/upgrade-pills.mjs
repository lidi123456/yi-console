// End-to-end Playwright verification for title-bar & mobile-bar upgrade status pills.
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

const PORT = 4189;
const APP_DIR = process.env.YI_APP_DIR || 'D:\\agent-build\\yi-console-upgrade-pills\\app';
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
  await waitServer(`${BASE}/tests/upgrade-pills.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    // 1. Desktop light & dark verification
    const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, deviceScaleFactor: 2 });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await page.goto(`${BASE}/tests/upgrade-pills.html`, { waitUntil: 'networkidle' });
    await page.waitForFunction(() => Boolean(window.__UPGRADE_TEST__));

    // Verify no legacy corner toast elements exist and send button is unobstructed
    await page.evaluate(async () => {
      window.__UPGRADE_TEST__.setTheme('light');
      window.__UPGRADE_TEST__.setLang('zh');
      await window.__UPGRADE_TEST__.triggerUpdateAvailable('1.4.2');
      window.__UPGRADE_TEST__.setUpgrades({
        local: { phase: 'waiting', message: '有 2 个会话正在进行，结束后自动升级 yi-agentd' },
        'gpu-01': { phase: 'waiting', message: '有 1 个会话正在进行，结束后自动升级 yi-agentd' },
      });
    });

    // Both pills visible in titlebar; zero overlap with bottom-right send button
    const daemonPill = page.locator('.titlebar .tb-pill-warn');
    const appSplitPill = page.locator('.titlebar .tb-pill-split');
    await daemonPill.waitFor({ state: 'visible' });
    await appSplitPill.waitFor({ state: 'visible' });
    assert.match(await daemonPill.innerText(), /2 台主机待升级/);
    assert.match(await appSplitPill.innerText(), /v1\.4\.2/);
    assert.match(await appSplitPill.innerText(), /立即更新/);
    assert.equal(await page.locator('.upgrade-toast').count(), 0);

    // Verify send button at bottom-right is unobstructed
    const sendBox = await page.getByTestId('send-btn').boundingBox();
    const hitSend = await page.evaluate(({ x, y }) => {
      const el = document.elementFromPoint(x, y);
      return Boolean(el?.closest('[data-testid="send-btn"]'));
    }, { x: sendBox.x + sendBox.width / 2, y: sendBox.y + sendBox.height / 2 });
    assert.equal(hitSend, true, 'Bottom-right send button must not be obstructed');

    await saveShot(page, 'e2e-01-desktop-light-both.png');

    // Click daemon pill -> multi-host popover opens, verify viewport bounds
    await daemonPill.click();
    const pop = page.locator('.tb-status-pop');
    await pop.waitFor({ state: 'visible' });
    assert.equal(await pop.locator('.tb-host-row').count(), 2);
    const popBox = await pop.boundingBox();
    assert.ok(popBox.x >= 8 && popBox.x + popBox.width <= 1272, `Popover out of bounds: ${JSON.stringify(popBox)}`);
    await saveShot(page, 'e2e-02-daemon-popover.png');

    // Click app version area -> mutual exclusion switches popover to app notes
    await page.locator('.titlebar .tb-pill-main').click();
    await page.locator('.tb-app-pop').waitFor({ state: 'visible' });
    assert.equal(await page.locator('.tb-daemon-pop').count(), 0);
    await saveShot(page, 'e2e-03-app-available-popover.png');

    // Escape closes popover
    await page.keyboard.press('Escape');
    assert.equal(await page.locator('.tb-status-pop').count(), 0);

    // Direct-action CTA on split pill starts download immediately
    await page.locator('.titlebar .tb-pill-cta').click();
    await page.waitForFunction(() => window.__UPGRADE_TEST__.hasProgressListener());
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.emitProgress(18_400_000, 38_200_000);
    });
    const dlPill = page.locator('.titlebar .tb-pill-dl');
    await dlPill.waitFor({ state: 'visible' });
    assert.match(await dlPill.innerText(), /更新中 48%/);

    // Dark theme + open download popover
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setTheme('dark');
    });
    await dlPill.click();
    await page.locator('.tb-app-pop').waitFor({ state: 'visible' });
    await saveShot(page, 'e2e-04-desktop-dark-downloading.png');

    // Click daemon "立即升级" triggers hub_call
    await daemonPill.click();
    await page.locator('.tb-daemon-pop .tb-host-row button').first().click();
    await page.waitForFunction(() => window.__UPGRADE_TEST__.hubCalls.length > 0);
    const calls = await page.evaluate(() => window.__UPGRADE_TEST__.hubCalls);
    assert.equal(calls.length, 1);
    assert.equal(calls[0].method, 'hosts.upgrade');
    assert.deepEqual(calls[0].params, { id: 'local' });

    // Error state recovery & English locale check
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setLang('en');
      window.__UPGRADE_TEST__.failInstall('Connection timed out');
    });
    const errPill = page.locator('.titlebar .tb-pill-err');
    await errPill.waitFor({ state: 'visible' });
    assert.match(await errPill.innerText(), /Update failed/);

    // Dismiss available update with direct-action X button
    await page.evaluate(async () => {
      await window.__UPGRADE_TEST__.triggerUpdateAvailable('1.4.3');
    });
    await page.locator('.titlebar .tb-pill-x').click();
    assert.equal(await page.locator('.titlebar .tb-pill-split').count(), 0);

    // 1b. SSH upgrade fails -> error modal with Close/Retry -> Close unlocks UI
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setTheme('light');
      window.__UPGRADE_TEST__.setLang('zh');
      window.__UPGRADE_TEST__.setUpgrades({});
      window.__UPGRADE_TEST__.clearHubCalls();
      window.__UPGRADE_TEST__.setHubUpgradeBehavior('fail-with-event');
      return window.__UPGRADE_TEST__.triggerHostUpgrade('gpu-01');
    });
    const upgModal = page.locator('.upgrade-modal');
    await upgModal.waitFor({ state: 'visible' });
    assert.match(await upgModal.innerText(), /gpu-dev-01/);
    assert.match(await upgModal.innerText(), /升级失败：SSH 连接失败/);
    await upgModal.getByRole('button', { name: '关闭' }).waitFor({ state: 'visible' });
    await upgModal.getByRole('button', { name: '重试' }).waitFor({ state: 'visible' });
    const blockedWhileModal = await page.evaluate(({ x, y }) => {
      const el = document.elementFromPoint(x, y);
      return Boolean(el?.closest('[data-testid="send-btn"]'));
    }, { x: sendBox.x + sendBox.width / 2, y: sendBox.y + sendBox.height / 2 });
    assert.equal(blockedWhileModal, false, 'Upgrade modal should block underlying UI while open');
    await saveShot(page, 'e2e-06-ssh-upgrade-error.png');

    await upgModal.getByRole('button', { name: '关闭' }).click();
    assert.equal(await upgModal.count(), 0);
    const unlockedAfterClose = await page.evaluate(({ x, y }) => {
      const el = document.elementFromPoint(x, y);
      return Boolean(el?.closest('[data-testid="send-btn"]'));
    }, { x: sendBox.x + sendBox.width / 2, y: sendBox.y + sendBox.height / 2 });
    assert.equal(unlockedAfterClose, true, 'Closing failed SSH upgrade must unlock UI');

    // 1c. Background during uploading -> title-bar pill & popover -> immediate SSH reconnect failure -> Close
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setHubUpgradeBehavior('hold');
      void window.__UPGRADE_TEST__.triggerHostUpgrade('gpu-01');
    });
    await upgModal.waitFor({ state: 'visible' });
    await upgModal.getByRole('button', { name: '取消' }).waitFor({ state: 'visible' });
    await upgModal.getByRole('button', { name: '后台运行' }).waitFor({ state: 'visible' });
    await saveShot(page, 'e2e-07-ssh-upgrade-uploading-actions.png');

    await upgModal.getByRole('button', { name: '后台运行' }).click();
    assert.equal(await upgModal.count(), 0);
    const unlockedInBg = await page.evaluate(({ x, y }) => {
      const el = document.elementFromPoint(x, y);
      return Boolean(el?.closest('[data-testid="send-btn"]'));
    }, { x: sendBox.x + sendBox.width / 2, y: sendBox.y + sendBox.height / 2 });
    assert.equal(unlockedInBg, true, 'Running upgrade in background must keep UI usable');

    await page.evaluate(() => {
      window.__UPGRADE_TEST__.emitHubEvent({
        type: 'upgrade',
        hostId: 'gpu-01',
        phase: 'uploading',
        message: '正在上传新版 yi-agentd（2.0 / 4.0 MB）',
        progress: 0.5,
      });
    });
    const activePill = page.locator('.titlebar .tb-status .tb-pill');
    await activePill.waitFor({ state: 'visible' });
    assert.match(await activePill.innerText(), /gpu-dev-01 · 50%/);

    await activePill.click();
    const bgPop = page.locator('.tb-daemon-pop');
    await bgPop.waitFor({ state: 'visible' });
    await saveShot(page, 'e2e-08-background-upgrade-popover.png');

    await bgPop.getByRole('button', { name: '查看' }).click();
    await upgModal.waitFor({ state: 'visible' });
    await upgModal.getByRole('button', { name: '后台运行' }).click();
    assert.equal(await upgModal.count(), 0);

    await page.evaluate(() => {
      window.__UPGRADE_TEST__.emitHubEvent({
        type: 'upgrade',
        hostId: 'gpu-01',
        phase: 'error',
        message: '升级后重连失败：SSH 连接失败: Connection refused',
        progress: null,
      });
      window.__UPGRADE_TEST__.resolveHeldUpgrade();
    });
    const bgErrPill = page.locator('.titlebar .tb-pill-err');
    await bgErrPill.waitFor({ state: 'visible' });
    assert.match(await bgErrPill.innerText(), /gpu-dev-01 · 升级失败/);
    await bgErrPill.click();
    await bgPop.waitFor({ state: 'visible' });
    assert.match(await bgPop.innerText(), /升级后重连失败/);
    await saveShot(page, 'e2e-09-background-upgrade-error-popover.png');
    await bgPop.getByRole('button', { name: '关闭' }).click();
    assert.equal(await page.locator('.titlebar .tb-pill-wrap').count(), 0);

    // 1d. Cancel during uploading invokes hosts.cancelUpgrade and clears modal
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.clearHubCalls();
      window.__UPGRADE_TEST__.setHubUpgradeBehavior('hold');
      void window.__UPGRADE_TEST__.triggerHostUpgrade('gpu-01');
    });
    await upgModal.waitFor({ state: 'visible' });
    await upgModal.getByRole('button', { name: '取消' }).click();
    assert.equal(await upgModal.count(), 0);
    await page.waitForFunction(() =>
      window.__UPGRADE_TEST__.hubCalls.some((c) => c.method === 'hosts.cancelUpgrade' && c.params?.id === 'gpu-01'),
    );

    // 1e. English translation & Escape dismisses error modal; fallback error when RPC rejects without event
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setLang('en');
      window.__UPGRADE_TEST__.setUpgrades({
        'gpu-01': { phase: 'error', message: '升级后重连失败：认证失败（用户 root，方式 key）' },
      });
    });
    await upgModal.waitFor({ state: 'visible' });
    assert.match(await upgModal.innerText(), /Reconnect failed after upgrade: Authentication failed \(user root, method key\)/);
    await page.keyboard.press('Escape');
    assert.equal(await upgModal.count(), 0);

    await page.evaluate(async () => {
      window.__UPGRADE_TEST__.setUpgrades({
        'gpu-01': { phase: 'uploading', message: '正在检测远程平台…', progress: 0 },
      });
      window.__UPGRADE_TEST__.setHubUpgradeBehavior('fail-without-event');
      await window.__UPGRADE_TEST__.triggerHostUpgrade('gpu-01');
    });
    await upgModal.waitFor({ state: 'visible' });
    await upgModal.getByRole('button', { name: 'Close' }).waitFor({ state: 'visible' });
    assert.match(await upgModal.innerText(), /Connection closed/);
    await upgModal.getByRole('button', { name: 'Close' }).click();
    assert.equal(await upgModal.count(), 0);

    // 1f. Monotonic event seq & hosts.list snapshot watermark
    await page.evaluate(async () => {
      window.__UPGRADE_TEST__.setLang('zh');
      window.__UPGRADE_TEST__.setUpgrades({});
      // Live uploading(10) -> cancelled(11) -> late uploading(10) must stay cancelled
      window.__UPGRADE_TEST__.emitHubEvent({
        type: 'upgrade',
        hostId: 'gpu-01',
        phase: 'uploading',
        message: '正在检测远程平台…',
        progress: 0,
        seq: 10,
      });
      window.__UPGRADE_TEST__.emitHubEvent({
        type: 'upgrade',
        hostId: 'gpu-01',
        phase: 'cancelled',
        message: '',
        progress: null,
        seq: 11,
      });
      window.__UPGRADE_TEST__.emitHubEvent({
        type: 'upgrade',
        hostId: 'gpu-01',
        phase: 'uploading',
        message: '正在上传新版 yi-agentd（1.0 / 4.0 MB）',
        progress: 0.25,
        seq: 10,
      });
    });
    assert.equal(await upgModal.count(), 0, 'Out-of-order stale seq event must not reopen modal');

    await page.evaluate(async () => {
      // Stale hosts.list snapshot (seq 10) after cancelled(11) must not resurrect modal
      window.__UPGRADE_TEST__.setMockHostsListResponse({
        upgrades: {
          'gpu-01': { phase: 'uploading', message: '正在检测远程平台…', progress: 0, seq: 10 },
        },
        upgradeSeq: 10,
      });
      await window.__UPGRADE_TEST__.refreshHosts();
    });
    assert.equal(await upgModal.count(), 0, 'Stale hosts.list snapshot must not resurrect cancelled modal');

    await page.evaluate(async () => {
      // Newer live event (seq 12) must not be wiped by an older snapshot (upgradeSeq 11)
      window.__UPGRADE_TEST__.emitHubEvent({
        type: 'upgrade',
        hostId: 'gpu-01',
        phase: 'uploading',
        message: '正在上传新版 yi-agentd（1.0 / 4.0 MB）',
        progress: 0.25,
        seq: 12,
      });
      window.__UPGRADE_TEST__.setMockHostsListResponse({
        upgrades: {},
        upgradeSeq: 11,
      });
      await window.__UPGRADE_TEST__.refreshHosts();
    });
    await upgModal.waitFor({ state: 'visible' });
    await page.evaluate(() => window.__UPGRADE_TEST__.setUpgrades({}));
    assert.equal(await upgModal.count(), 0);

    // 1g. Multi-host pill counts per actual phase
    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setUpgrades({
        local: { phase: 'waiting', message: '有 1 个会话正在进行，结束后自动升级 yi-agentd' },
        'gpu-01': { phase: 'error', message: '升级失败：SSH 连接失败', background: true },
      });
    });
    const mixedErrPill = page.locator('.titlebar .tb-pill-err');
    await mixedErrPill.waitFor({ state: 'visible' });
    assert.match(await mixedErrPill.innerText(), /gpu-dev-01 · 升级失败/);

    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setUpgrades({
        local: { phase: 'waiting', message: '有 1 个会话正在进行，结束后自动升级 yi-agentd' },
        'gpu-01': { phase: 'uploading', message: '正在上传新版 yi-agentd（2.0 / 4.0 MB）', progress: 0.5, background: true },
      });
    });
    const mixedActivePill = page.locator('.titlebar .tb-status .tb-pill');
    await mixedActivePill.waitFor({ state: 'visible' });
    assert.match(await mixedActivePill.innerText(), /gpu-dev-01 · 50%/);

    await page.evaluate(() => {
      window.__UPGRADE_TEST__.setUpgrades({
        local: { phase: 'waiting', message: '有 1 个会话正在进行，结束后自动升级 yi-agentd' },
        'gpu-01': { phase: 'error', message: '升级失败：SSH 连接失败', background: true },
        'gpu-02': { phase: 'error', message: '升级失败：SSH 连接失败', background: true },
      });
    });
    await mixedErrPill.waitFor({ state: 'visible' });
    assert.match(await mixedErrPill.innerText(), /2 台主机升级失败/);
    await page.evaluate(() => window.__UPGRADE_TEST__.setUpgrades({}));

    assert.deepEqual(errors, [], `Desktop page errors: ${errors.join('; ')}`);
    await ctx.close();

    // 2. Mobile viewport (390x844, real Android UA so customFrame=false and only .mobile-bar shows)
    const mctx = await browser.newContext({
      viewport: { width: 390, height: 844 },
      deviceScaleFactor: 2,
      userAgent: 'Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Mobile Safari/537.36',
    });
    const mpage = await mctx.newPage();
    const merrors = [];
    mpage.on('pageerror', (e) => merrors.push(e.message));
    await mpage.goto(`${BASE}/tests/upgrade-pills.html?mobile=1`, { waitUntil: 'networkidle' });
    await mpage.waitForFunction(() => Boolean(window.__UPGRADE_TEST__));
    await mpage.evaluate(async () => {
      window.__UPGRADE_TEST__.setTheme('light');
      window.__UPGRADE_TEST__.setLang('zh');
      await window.__UPGRADE_TEST__.triggerUpdateAvailable('1.4.2');
      window.__UPGRADE_TEST__.setUpgrades({
        local: { phase: 'waiting', message: '有 1 个会话正在进行，结束后自动升级 yi-agentd' },
      });
    });

    const mDaemon = mpage.locator('.mobile-bar .tb-pill-warn');
    const mApp = mpage.locator('.mobile-bar .tb-pill-split');
    await mDaemon.waitFor({ state: 'visible' });
    await mApp.waitFor({ state: 'visible' });
    assert.equal(await mpage.locator('.titlebar').isVisible(), false, 'Desktop titlebar must stay hidden on mobile');

    // Ensure mobile bar pills stay within 390px viewport
    const mAppBox = await mApp.boundingBox();
    assert.ok(mAppBox.x + mAppBox.width <= 390, `Mobile app pill overflows viewport: ${JSON.stringify(mAppBox)}`);

    // Open popover and verify Android back closes it
    await mpage.locator('.mobile-bar .tb-pill-main').click();
    await mpage.locator('.tb-app-pop').waitFor({ state: 'visible' });
    await saveShot(mpage, 'e2e-05-mobile-popover.png');
    const handled = await mpage.evaluate(() => window.__UPGRADE_TEST__.back());
    assert.equal(handled, true, 'Android back must close open status popover');
    assert.equal(await mpage.locator('.tb-status-pop').count(), 0);

    // Mobile Android back backgrounds an active upgrade modal cleanly without overflowing 390px bar
    await mpage.evaluate(() => {
      window.__UPGRADE_TEST__.setUpgrades({
        'gpu-01': { phase: 'uploading', message: '正在上传新版 yi-agentd（1.5 / 3.0 MB）', progress: 0.5 },
      });
    });
    const mModal = mpage.locator('.upgrade-modal');
    await mModal.waitFor({ state: 'visible' });
    const bgHandled = await mpage.evaluate(() => window.__UPGRADE_TEST__.back());
    assert.equal(bgHandled, true, 'Android back must collapse active upgrade modal to background');
    assert.equal(await mModal.count(), 0);
    const mActivePill = mpage.locator('.mobile-bar .tb-status button.tb-pill');
    await mActivePill.waitFor({ state: 'visible' });
    const mActiveBox = await mActivePill.boundingBox();
    assert.ok(mActiveBox.x + mActiveBox.width <= 390, `Mobile active upgrade pill overflows viewport: ${JSON.stringify(mActiveBox)}`);
    await saveShot(mpage, 'e2e-10-mobile-background-pill.png');
    await mpage.evaluate(() => window.__UPGRADE_TEST__.setUpgrades({}));

    assert.deepEqual(merrors, [], `Mobile page errors: ${merrors.join('; ')}`);
    await mctx.close();

    console.log('PASS upgrade-pills E2E');
    console.log(JSON.stringify(manifest, null, 2));
  } finally {
    await browser.close();
  }
} finally {
  try {
    execFileSync('taskkill', ['/T', '/F', '/PID', String(vite.pid)], { stdio: 'ignore' });
  } catch {
    /* already exited */
  }
}
