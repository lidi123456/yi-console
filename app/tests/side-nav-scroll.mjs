// End-to-end Playwright verification for side-chat FilePanel Back/Forward history + ChatView/ReviewSidePane reading-position restore.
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

const PORT = 4191;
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
  await waitServer(`${BASE}/tests/side-nav-scroll.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 1280, height: 860 },
      deviceScaleFactor: 2,
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/tests/side-nav-scroll.html`);

    // 1. Side chat mounts with header nav buttons; scroll midway up
    const sidePane = page.locator('.wp-side-pane');
    await sidePane.waitFor();
    const sideChatBox = sidePane.locator('.chat');
    await sideChatBox.waitFor();
    await page.waitForFunction(() => {
      const el = document.querySelector('.wp-side-pane .chat');
      return el && el.scrollHeight > el.clientHeight + 200;
    });

    await sideChatBox.evaluate((el) => {
      el.scrollTop = 320;
      el.dispatchEvent(new Event('scroll'));
    });
    await page.waitForTimeout(80);

    const sideNavBtnsX = await page.locator('.wp-side-chat-head .wp-nav-btns').evaluate((el) => el.getBoundingClientRect().left);
    await saveShot(page, '01-side-chat-nav-header.png');

    // 2. Click file link inside side chat -> opens src/a.ts, nav buttons align, Back enabled
    const linkToA = sidePane.locator('a.md-file', { hasText: 'src/a.ts' }).first();
    await linkToA.scrollIntoViewIfNeeded();
    await page.waitForTimeout(60);
    const sideBefore = await sideChatBox.evaluate((el) => ({
      top: el.scrollTop,
      gap: el.scrollHeight - el.scrollTop - el.clientHeight,
    }));
    assert.ok(sideBefore.gap > 100, `expected side chat scrolled away from bottom before click, gap=${sideBefore.gap}`);
    await linkToA.click();

    await page.locator('.wp-ftab.active', { hasText: 'a.ts' }).waitFor();
    const fileNavBtnsX = await page.locator('.wp-head .wp-nav-btns').evaluate((el) => el.getBoundingClientRect().left);
    assert.ok(Math.abs(sideNavBtnsX - fileNavBtnsX) <= 2, `nav button x alignment mismatch: side=${sideNavBtnsX}, file=${fileNavBtnsX}`);

    const backBtn = page.locator('.wp-nav-btns button').nth(0);
    const fwdBtn = page.locator('.wp-nav-btns button').nth(1);
    assert.equal(await backBtn.isDisabled(), false, 'Back should be enabled after side -> file jump');
    assert.equal(await fwdBtn.isDisabled(), true);

    // 3. Click Back button -> returns to side chat and restores reading scrollTop
    await backBtn.click();
    await page.locator('.wp-side-pane .chat').waitFor();
    await page.waitForTimeout(80);
    const restoredSideTop = await page.locator('.wp-side-pane .chat').evaluate((el) => el.scrollTop);
    assert.ok(
      Math.abs(restoredSideTop - sideBefore.top) <= 15,
      `expected side chat scrollTop ~${sideBefore.top}, got ${restoredSideTop}`,
    );
    assert.equal(await fwdBtn.isDisabled(), false, 'Forward should be enabled on side chat');

    // 4. Click Forward -> returns to a.ts
    await fwdBtn.click();
    await page.locator('.wp-ftab.active', { hasText: 'a.ts' }).waitFor();

    // 5. Keyboard shortcut Alt+Shift+ArrowLeft -> back to side chat
    await page.keyboard.press('Alt+Shift+ArrowLeft');
    await page.locator('.wp-side-pane .chat').waitFor();
    await page.waitForTimeout(60);

    // 6. Mouse side button 4 on side chat -> forwards to a.ts without outer nav; button 3 -> back to side chat
    await page.locator('.wp-side-pane').evaluate((el) => {
      el.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true, button: 4 }));
      el.dispatchEvent(new MouseEvent('mouseup', { bubbles: true, cancelable: true, button: 4 }));
    });
    await page.locator('.wp-ftab.active', { hasText: 'a.ts' }).waitFor();
    await page.locator('.wp-main').evaluate((el) => {
      el.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true, button: 3 }));
      el.dispatchEvent(new MouseEvent('mouseup', { bubbles: true, cancelable: true, button: 3 }));
    });
    await page.locator('.wp-side-pane .chat').waitFor();
    assert.deepEqual(await page.evaluate(() => window.fixtureOuterMouseNav), [], 'mouse 3/4 inside panel must not leak to outer page');

    // 7. Click image link inside side chat -> opens pic.png -> Back returns to side chat
    const imgLink = sidePane.locator('a.md-file', { hasText: 'pic.png' }).first();
    await imgLink.click();
    await page.locator('.wp-ftab.active', { hasText: 'pic.png' }).waitFor();
    await backBtn.click();
    await page.locator('.wp-side-pane .chat').waitFor();

    // 8. Open AI Review side chat, filter + scroll Findings, jump to diff, Back restores filter & scrollTop
    await page.evaluate(() => window.fixtureOpenPanelTab('side:sc-rev'));
    await page.locator('.wp-review-pane .wp-review-body').waitFor();
    await page.waitForFunction(() => {
      const el = document.querySelector('.wp-review-pane .wp-review-body');
      return el && el.scrollHeight > el.clientHeight + 100;
    });
    await page.locator('.wp-review-chip', { hasText: '建议' }).click();
    const revLink = page.locator('.wp-review-loc', { hasText: 'src/b.ts:7' });
    await revLink.scrollIntoViewIfNeeded();
    await page.waitForTimeout(60);
    const revBefore = await page.locator('.wp-review-pane .wp-review-body').evaluate((el) => ({
      top: el.scrollTop,
      sh: el.scrollHeight,
      ch: el.clientHeight,
    }));
    assert.ok(revBefore.top > 80, `expected review body scrolled down before click, top=${revBefore.top}`);
    await revLink.click();
    await page.locator('.wp-ftab.active', { hasText: 'b.ts' }).waitFor();

    await backBtn.click();
    await page.locator('.wp-review-pane .wp-review-body').waitFor();
    await page.waitForTimeout(80);
    assert.equal(await page.locator('.wp-review-chip.active', { hasText: '建议' }).count(), 1, 'review severity filter restored');
    const revBodyTop = await page.locator('.wp-review-pane .wp-review-body').evaluate((el) => el.scrollTop);
    assert.ok(
      Math.abs(revBodyTop - revBefore.top) <= 15,
      `expected review body scrollTop ~${revBefore.top}, got ${revBodyTop}`,
    );

    // 9. Switch AI Review to Process tab, scroll midway, jump to a.ts, Back stays on Process tab with scrollTop preserved
    await page.locator('.wp-review-seg-btn', { hasText: '审阅过程' }).click();
    const procChat = page.locator('.wp-review-pane .chat');
    await procChat.waitFor();
    await page.waitForFunction(() => {
      const el = document.querySelector('.wp-review-pane .chat');
      return el && el.scrollHeight > el.clientHeight + 200;
    });
    const procLink = page.locator('.wp-review-pane a.md-file', { hasText: 'src/a.ts' }).first();
    await procLink.scrollIntoViewIfNeeded();
    await page.waitForTimeout(60);
    const procBefore = await procChat.evaluate((el) => ({
      top: el.scrollTop,
      gap: el.scrollHeight - el.scrollTop - el.clientHeight,
    }));
    assert.ok(procBefore.gap > 100, `expected Process chat scrolled away from bottom before click, gap=${procBefore.gap}`);
    await procLink.click();
    await page.locator('.wp-ftab.active', { hasText: 'a.ts' }).waitFor();
    await backBtn.click();
    await page.locator('.wp-review-pane .chat').waitFor();
    await page.waitForTimeout(80);
    assert.equal(await page.locator('.wp-review-seg-btn.active', { hasText: '审阅过程' }).count(), 1, 'Process tab preserved on Back');
    const procTop = await page.locator('.wp-review-pane .chat').evaluate((el) => el.scrollTop);
    assert.ok(
      Math.abs(procTop - procBefore.top) <= 15,
      `expected Process chat scrollTop ~${procBefore.top}, got ${procTop}`,
    );

    // Dark theme screenshot of AI Review with navBtns
    await page.evaluate(() => window.fixtureSetTheme('dark'));
    await page.waitForTimeout(100);
    await saveShot(page, '02-review-dark.png');
    await page.evaluate(() => window.fixtureSetTheme('light'));

    // 10. Delete sc-1 from sessions -> Back/Forward skips sc-1 cleanly without showing "sideChatUnavailable"
    await page.evaluate(() => window.fixtureDeleteSide('sc-1'));
    await page.waitForTimeout(80);
    // Step back repeatedly until disabled; must never show .wp-side-empty-title
    for (let i = 0; i < 6; i++) {
      if (await backBtn.isDisabled()) break;
      await backBtn.click();
      await page.waitForTimeout(60);
      assert.equal(await page.locator('.wp-side-empty').count(), 0, 'deleted side chat must be skipped');
    }

    // 11. Normal sessions: ChatView scroll restoration across session switches
    await page.evaluate(() => window.fixtureSwitchMode('sessions'));
    const normChat = page.locator('.session-chat-col .chat');
    await normChat.waitFor();
    await page.waitForFunction(() => {
      const el = document.querySelector('.session-chat-col .chat');
      return el && el.scrollHeight > el.clientHeight + 300;
    });

    // Scroll norm-a midway up
    await normChat.evaluate((el) => {
      el.scrollTop = 450;
      el.dispatchEvent(new Event('scroll'));
    });
    await page.waitForTimeout(60);

    // Switch to norm-b (stays at bottom) and append background message to norm-a
    await page.locator('button[data-norm-btn="norm-b"]').click();
    await page.waitForFunction(() => {
      const el = document.querySelector('.session-chat-col .chat');
      return el && el.textContent.includes('主会话 B');
    });
    await page.waitForTimeout(60);
    const normBGap = await normChat.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
    assert.ok(normBGap < 10, `expected norm-b pinned at bottom, gap=${normBGap}`);

    await page.evaluate(() => window.fixtureAppendAssistant('norm-b', '新到达的消息保持置底'));
    await page.waitForTimeout(50);
    const normBGapAfter = await normChat.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
    assert.ok(normBGapAfter < 10, `expected norm-b still pinned at bottom after update, gap=${normBGapAfter}`);

    await page.evaluate(() => window.fixtureAppendAssistant('norm-a', '后台新增消息不应破坏阅读锚点'));

    // Switch back to norm-a -> restored near 450 (not snapped to bottom!)
    await page.locator('button[data-norm-btn="norm-a"]').click();
    await page.waitForFunction(() => {
      const el = document.querySelector('.session-chat-col .chat');
      return el && el.textContent.includes('后台新增消息不应破坏阅读锚点');
    });
    await page.waitForTimeout(80);
    const normARestored = await normChat.evaluate((el) => el.scrollTop);
    assert.ok(Math.abs(normARestored - 450) <= 15, `expected norm-a scrollTop restored ~450, got ${normARestored}`);

    await saveShot(page, '03-normal-chat-scroll.png');

    // Sending a user message returns norm-a to bottom (stick=true) and persists across switches
    await page.evaluate(() => window.fixtureAppendUser('norm-a', '发送一条新消息'));
    await page.waitForTimeout(60);
    const normAGapSent = await normChat.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
    assert.ok(normAGapSent < 10, `expected norm-a pinned to bottom after send, gap=${normAGapSent}`);

    await page.locator('button[data-norm-btn="norm-b"]').click();
    await page.waitForTimeout(50);
    await page.locator('button[data-norm-btn="norm-a"]').click();
    await page.waitForTimeout(60);
    const normAGapBack = await normChat.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
    assert.ok(normAGapBack < 10, `expected norm-a to remain pinned at bottom after switch, gap=${normAGapBack}`);

    // focusSeq overrides saved scroll position
    await normChat.evaluate((el) => {
      el.scrollTop = 200;
      el.dispatchEvent(new Event('scroll'));
    });
    await page.waitForTimeout(50);
    await page.evaluate(() => window.fixtureSwitchNorm('norm-b'));
    await page.waitForTimeout(40);
    await page.evaluate(() => window.fixtureSwitchNorm('norm-a', 37));
    await page.locator('.msg-user[data-key="e37"].flash').waitFor();
    const normAFocusTop = await normChat.evaluate((el) => el.scrollTop);
    assert.ok(Math.abs(normAFocusTop - 200) > 100, `expected focusSeq=37 to override saved scrollTop 200, got ${normAFocusTop}`);

    assert.deepEqual(errors, []);
    await ctx.close();

    console.log('PASS: side-nav-scroll E2E verified side-chat Back/Forward, Review restore, dead pruning, and ChatView reading-position restore.');
    console.log('E2E_MANIFEST=' + JSON.stringify(manifest));
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    try {
      execFileSync('taskkill', ['/T', '/F', '/PID', String(vite.pid)], { stdio: 'ignore' });
    } catch {
      /* already exited */
    }
  }
}
