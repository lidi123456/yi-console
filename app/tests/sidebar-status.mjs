// Playwright regression verification for Scheme A sidebar session status indicators (Light/Dark, unread toggle, terminal live, folded rollup).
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

const PORT = 4193;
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
async function saveShot(locatorOrPage, name) {
  const outPath = path.join(OUT_DIR, name);
  await locatorOrPage.screenshot({ path: outPath });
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
  await waitServer(`${BASE}/tests/sidebar-status.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 960, height: 780 },
      deviceScaleFactor: 2,
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => {
      errors.push(e.message);
      console.error('[pageerror]', e.message);
    });
    page.on('console', (m) => {
      if (m.type() === 'error') console.error('[console.error]', m.text());
    });

    await page.goto(`${BASE}/tests/sidebar-status.html?theme=light`);
    const sidebar = page.locator('aside.sidebar');
    await sidebar.waitFor();

    const rowByTitle = (t) => sidebar.locator('.session-row', { hasText: t });

    // 1. Running + queued row: renders rotating arc spinner and "+1" queued chip inside .row-end, NOT pulsing blue dot
    const busyQ = rowByTitle('调研工具运行中继续输入');
    assert.equal(await busyQ.locator('.row-end .status-spin svg').count(), 1, 'running+queued shows SVG spinner inside .row-end');
    assert.equal(await busyQ.locator('.sdot-busy, .sdot-unread').count(), 0, 'running+queued does not show blue dot');
    assert.equal((await busyQ.locator('.row-end .row-queued').innerText()).trim(), '+1');

    // Hovering queued row hides .row-queued along with .row-end so .row-actions never overlaps +1
    await busyQ.hover();
    await page.waitForTimeout(40);
    const queuedVis = await busyQ.locator('.row-queued').evaluate((el) => getComputedStyle(el).visibility);
    assert.equal(queuedVis, 'hidden', 'hovering queued row hides .row-queued cleanly behind .row-actions');
    await page.mouse.move(600, 100);
    await page.waitForTimeout(40);

    // 2. Running row: renders rotating arc spinner
    const busy = rowByTitle('前端设计审查与优化方案');
    assert.equal(await busy.locator('.status-spin svg').count(), 1);

    // 3. Unread completed row: renders solid blue dot + brightened title (.is-unread)
    const unread = rowByTitle('用量统计增加今天快捷筛选');
    assert.equal(await unread.evaluate((el) => el.classList.contains('is-unread')), true, 'unread row has .is-unread');
    assert.equal(await unread.locator('.sdot-unread').count(), 1, 'unread row shows solid blue dot');
    assert.equal(await unread.locator('.status-spin').count(), 0, 'unread row does not spin');

    // 3b. Old exited-but-unread row stays visible outside "Show more" and survives 400+ ov-seen evictions
    const oldExited = rowByTitle('旧会话退出后未读不折叠');
    assert.equal(await oldExited.count(), 1, 'exited unread session is not folded behind Show more');
    assert.equal(await oldExited.evaluate((el) => el.classList.contains('is-unread')), true);
    await page.evaluate(() => window.fixtureFloodSeen(410));
    await page.waitForTimeout(40);
    assert.equal(await oldExited.evaluate((el) => el.classList.contains('is-unread')), true, 'manual unread survives SEEN_MAX eviction');
    assert.equal(await oldExited.locator('.sdot-unread').count(), 1);

    // 4. Waiting approval row: amber count pill
    const attn = rowByTitle('重构权限审批弹窗逻辑');
    assert.equal((await attn.locator('.pill-attn').innerText()).trim(), '1');

    // 5. Side chat running parent: haloed mini spinner
    const sideParent = rowByTitle('优化配额面板折叠样式');
    assert.equal(await sideParent.locator('.side-spin-halo .status-spin svg').count(), 1, 'side chat shows haloed mini spinner');

    // 6. Live terminal & live shell rows: NO spinner, green live corner badge, timestamp preserved
    const termLive = rowByTitle('前端 dev server 日志监控');
    assert.equal(await termLive.locator('.status-spin').count(), 0, 'live terminal must not spin');
    assert.equal(await termLive.locator('.row-badge-term.is-live').count(), 1, 'live terminal badge is green');
    assert.equal(await termLive.locator('.row-time').count(), 1, 'live terminal keeps timestamp');

    const shellLive = rowByTitle('构建脚本终端');
    assert.equal(await shellLive.locator('.status-spin').count(), 0, 'live shell must not spin');
    assert.equal(await shellLive.locator('.row-badge-live').count(), 1, 'live shell shows corner green dot');

    // 7. Folded directory summary shows mini spinner
    const folded = sidebar.locator('.project-toggle', { hasText: 'video-call-v2' });
    assert.equal(await folded.locator('.project-count .status-spin svg').count(), 1, 'folded directory shows mini spinner');

    // Capture full Light Mode screenshot (app frame showing real sidebar + main canvas)
    await saveShot(page, 'e2e-sidebar-status-light.png');

    // Capture Dark Mode screenshot
    await page.evaluate(() => window.fixtureSetTheme('dark'));
    await page.waitForTimeout(80);
    await saveShot(page, 'e2e-sidebar-status-dark.png');

    // Switch back to light for interaction checks
    await page.evaluate(() => window.fixtureSetTheme('light'));
    await page.waitForTimeout(50);

    // 8. Clicking unread row opens it and clears unread dot & .is-unread
    await unread.click();
    await page.waitForFunction(() => {
      const btn = [...document.querySelectorAll('.session-row')].find((el) => el.textContent?.includes('用量统计增加今天快捷筛选'));
      return btn && !btn.classList.contains('is-unread') && btn.querySelectorAll('.sdot-unread').length === 0;
    });
    assert.equal(await unread.locator('.row-time').count(), 1, 'after clicking unread row, timestamp returns');

    // 8b. Right-clicking the currently active session must NOT offer "标为已读" or "标为未读"
    await unread.click({ button: 'right' });
    const activeMenu = page.locator('.ctx-menu');
    await activeMenu.waitFor();
    assert.equal(await activeMenu.locator('button', { hasText: '标为未读' }).count(), 0, 'active session hides Mark as Unread');
    assert.equal(await activeMenu.locator('button', { hasText: '标为已读' }).count(), 0, 'active session hides Mark as Read');
    await page.keyboard.press('Escape');
    await activeMenu.waitFor({ state: 'hidden' });

    // 8c. Marking the old exited-but-unread session read folds it behind "显示更多 (1)"
    await oldExited.click({ button: 'right' });
    await page.locator('.ctx-menu button', { hasText: '标为已读' }).click();
    await page.waitForFunction(() => {
      const btn = [...document.querySelectorAll('.session-row')].find((el) => el.textContent?.includes('旧会话退出后未读不折叠'));
      return !btn;
    });
    assert.equal(await sidebar.locator('.old-toggle', { hasText: '显示更多 (1)' }).count(), 1, 'read old exited session folds into Show more');

    // 9. Context menu on read finished row offers "标为未读", clicking marks it unread; right-clicking again offers "标为已读"
    const idleRead = rowByTitle('帮我在 windows 上打包测试');
    await idleRead.click({ button: 'right' });
    const markUnreadItem = page.locator('.ctx-menu button', { hasText: '标为未读' });
    await markUnreadItem.waitFor();
    await saveShot(page, 'e2e-sidebar-status-ctx-menu.png');
    await markUnreadItem.click();
    await page.waitForFunction(() => {
      const btn = [...document.querySelectorAll('.session-row')].find((el) => el.textContent?.includes('帮我在 windows 上打包测试'));
      return btn && btn.classList.contains('is-unread') && btn.querySelectorAll('.sdot-unread').length === 1;
    });

    await idleRead.click({ button: 'right' });
    const markReadItem = page.locator('.ctx-menu button', { hasText: '标为已读' });
    await markReadItem.waitFor();
    await markReadItem.click();
    await page.waitForFunction(() => {
      const btn = [...document.querySelectorAll('.session-row')].find((el) => el.textContent?.includes('帮我在 windows 上打包测试'));
      return btn && !btn.classList.contains('is-unread') && btn.querySelectorAll('.sdot-unread').length === 0;
    });

    // 10. Reduced-motion check: spinner still renders crisp open-arc SVG path (distinct from solid unread dot)
    await page.emulateMedia({ reducedMotion: 'reduce' });
    const spinSvgPath = await busy.locator('.status-spin svg path').getAttribute('d');
    assert.ok(spinSvgPath && spinSvgPath.includes('A '), 'reduced-motion keeps open-arc SVG geometry');

    assert.deepEqual(errors, [], `Unexpected page errors: ${errors.join('; ')}`);
    await ctx.close();
  } finally {
    await browser.close();
  }
} finally {
  try {
    execFileSync('taskkill', ['/pid', String(vite.pid), '/t', '/f'], { stdio: 'ignore' });
  } catch {
    vite.kill();
  }
}

await fs.writeFile(path.join(OUT_DIR, 'report.json'), JSON.stringify({ ok: true, manifest }, null, 2));
console.error('[sidebar-status] ALL PASSED:', JSON.stringify(manifest));
