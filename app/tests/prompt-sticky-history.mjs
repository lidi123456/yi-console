// End-to-end Playwright verification for PromptStickyBar minimalist reverse-chronological history dropdown.
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';

const OUT_DIR = path.resolve('out');
const DOWNLOAD_DIR =
  process.env.YI_DOWNLOAD_DIR ||
  (process.env.USERPROFILE ? path.join(process.env.USERPROFILE, 'Downloads') : '');
await fs.mkdir(OUT_DIR, { recursive: true });
if (DOWNLOAD_DIR) await fs.mkdir(DOWNLOAD_DIR, { recursive: true });

const PORT = 4188;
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
  await waitServer(`${BASE}/tests/prompt-sticky-history.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    // 1. Desktop light + interactions across scenarios
    const ctx = await browser.newContext({
      viewport: { width: 1280, height: 860 },
      deviceScaleFactor: 2,
      permissions: ['clipboard-read', 'clipboard-write'],
    });
    const page = await ctx.newPage();
    const errors = [];
    const consoleErrors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    page.on('console', (msg) => {
      if (msg.type() === 'error') consoleErrors.push(msg.text());
    });

    await page.goto(`${BASE}/tests/prompt-sticky-history.html`);
    await page.locator('.prompt-sticky').waitFor();
    await saveShot(page, '01-sticky-collapsed-light.png');

    // Short 5 prompts: clicking .ps-body opens reverse-chronological list with NO redundant .ps-expand
    await page.locator('.ps-body').click();
    await page.locator('.ps-hist-list').waitFor();
    assert.equal(await page.locator('.ps-expand').count(), 0, 'short single-line prompt must not duplicate into .ps-expand');

    const nums = await page.locator('.ps-hist-row .ps-hist-num').allTextContents();
    assert.deepEqual(nums, ['#5', '#4', '#3', '#2', '#1']);
    assert.equal(await page.locator('.ps-hist-row[data-seq="50"].active').count(), 1);
    assert.equal(await page.locator('.ps-hist-row[data-seq="50"]').getAttribute('aria-selected'), 'true');
    assert.equal(await page.locator('.ps-hist-row[data-seq="10"].earlier').count(), 1);

    // Before hover: timestamp is visible and actions are hidden
    const row4 = page.locator('.ps-hist-row[data-seq="40"]');
    const preTimeDisplay = await row4.locator('.ps-hist-time').evaluate((el) => getComputedStyle(el).display);
    const preActsDisplay = await row4.locator('.ps-hist-acts').evaluate((el) => getComputedStyle(el).display);
    assert.notEqual(preTimeDisplay, 'none');
    assert.equal(preActsDisplay, 'none');

    // Hover #4: timestamp hides and Copy/Refill icons appear; capture screenshot with #4 hovered
    await row4.hover();
    await page.waitForTimeout(80);
    const hovTimeDisplay = await row4.locator('.ps-hist-time').evaluate((el) => getComputedStyle(el).display);
    const hovActsDisplay = await row4.locator('.ps-hist-acts').evaluate((el) => getComputedStyle(el).display);
    assert.equal(hovTimeDisplay, 'none');
    assert.ok(hovActsDisplay === 'flex' || hovActsDisplay === 'inline-flex', `unexpected display: ${hovActsDisplay}`);
    await saveShot(page, '02-sticky-expanded-light.png');

    // Click Copy on #4 -> flashes copied check, writes clipboard, keeps dropdown open, no jump
    await row4.locator('.ps-hist-act').first().click();
    await page.locator('.ps-hist-row[data-seq="40"].copied').waitFor();
    const copied = await page.evaluate(() => navigator.clipboard.readText());
    assert.match(copied, /FilePanel\.tsx/);
    assert.equal(await page.locator('.ps-hist-list').count(), 1);
    assert.equal(await page.evaluate(() => window.fixtureCalls.length), 0);

    // Click Refill on #4 -> closes dropdown and records refill(40)
    await row4.locator('.ps-hist-act').nth(1).click();
    assert.equal(await page.locator('.ps-hist-list').count(), 0);
    const refillCall = await page.evaluate(() => window.fixtureCalls.at(-1));
    assert.deepEqual(refillCall, { type: 'refill', seq: 40 });

    // Click .ps-idx ("5 / 5") toggles dropdown open and closed
    await page.locator('.ps-idx').click();
    await page.locator('.ps-hist-list').waitFor();
    await page.locator('.ps-idx').click();
    assert.equal(await page.locator('.ps-hist-list').count(), 0);

    // Re-open and click row #2 -> invokes onJump(20) and closes
    await page.locator('.ps-idx').click();
    await page.locator('.ps-hist-row[data-seq="20"]').click();
    assert.equal(await page.locator('.ps-hist-list').count(), 0);
    const jumpCall = await page.evaluate(() => window.fixtureCalls.at(-1));
    assert.deepEqual(jumpCall, { type: 'jump', seq: 20 });

    // Dismiss via Escape, outside click, and handleBack()
    await page.locator('.ps-body').click();
    await page.locator('.ps-hist-list').waitFor();
    await page.keyboard.press('Escape');
    assert.equal(await page.locator('.ps-hist-list').count(), 0);

    await page.locator('.ps-body').click();
    await page.locator('.ps-hist-list').waitFor();
    await page.locator('.chat').click({ position: { x: 40, y: 420 } });
    assert.equal(await page.locator('.ps-hist-list').count(), 0);

    await page.locator('.ps-body').click();
    await page.locator('.ps-hist-list').waitFor();
    const backHandled = await page.evaluate(() => window.handleBack());
    assert.equal(backHandled, true);
    await page.locator('.ps-hist-list').waitFor({ state: 'detached' });

    // Long multi-line + refs + image prompt (#3): shows .ps-expand (no .ps-expand-foot) AND .ps-hist-list
    await page.evaluate(() => {
      window.clearFixtureCalls();
      window.setScenario('long5');
    });
    await page.locator('.ps-idx:has-text("3 / 5")').waitFor();
    await page.locator('.ps-body').click();
    await page.locator('.ps-expand').waitFor();
    await page.locator('.ps-hist-list').waitFor();
    assert.equal(await page.locator('.ps-expand-foot').count(), 0, 'multi-prompt session omits redundant footer toolbar');
    assert.equal(await page.locator('.ps-expand .cref-chip').count(), 2);
    assert.equal(await page.locator('.ps-expand-imgs').count(), 1);
    assert.equal(await page.locator('.ps-hist-row[data-seq="30"].active').count(), 1);
    await saveShot(page, '03-sticky-long-prompt-light.png');

    // Long single-line truncated prompt (#4 in long5): expanding shows .ps-expand due to truncation
    await page.evaluate(() => window.setActiveSeq(40));
    await page.locator('.ps-idx:has-text("4 / 5")').waitFor();
    await page.locator('.ps-body').click();
    await page.locator('.ps-expand').waitFor();
    await page.locator('.ps-hist-list').waitFor();

    // Single-prompt session: shows .ps-expand AND .ps-expand-foot, and NO .ps-hist-list
    await page.evaluate(() => window.setScenario('single1'));
    await page.locator('.ps-idx:has-text("1 / 1")').waitFor();
    await page.locator('.ps-body').click();
    await page.locator('.ps-expand').waitFor();
    await page.locator('.ps-expand-foot').waitFor();
    assert.equal(await page.locator('.ps-hist-list').count(), 0);
    assert.equal(await page.locator('.ps-hist-more-wrap').count(), 0);

    // Single-prompt + older-history fallback: shows .ps-hist-more-wrap .ps-hist-more even with 1 loaded prompt
    await page.evaluate(() => {
      window.clearFixtureCalls();
      window.setScenario('single1Fallback');
    });
    await page.locator('.ps-idx:has-text("1 / 1")').waitFor();
    assert.equal(await page.locator('.ps-body').getAttribute('title'), '展开历史提问');
    await page.locator('.ps-body').click();
    await page.locator('.ps-expand').waitFor();
    await page.locator('.ps-expand-foot').waitFor();
    await page.locator('.ps-hist-more-wrap .ps-hist-more').waitFor();
    assert.equal(await page.locator('.ps-hist-list').count(), 0);
    await page.locator('.ps-hist-more-wrap .ps-hist-more').click();
    assert.deepEqual(await page.evaluate(() => window.fixtureCalls.at(-1)), { type: 'loadOlder' });

    // Short .chat-stage containment (e.g. bottom terminal / permission card open): expanded card stays within .chat-stage and scrolls
    await page.evaluate(() => {
      window.setStageHeight(220);
      window.setScenario('long5');
    });
    await page.locator('.ps-idx:has-text("3 / 5")').waitFor();
    await page.locator('.ps-body').click();
    await page.locator('.ps-expand').waitFor();
    await page.locator('.ps-hist-list').waitFor();
    const stageBox = await page.locator('.chat-stage').boundingBox();
    const stickyBox = await page.locator('.prompt-sticky').boundingBox();
    assert.ok(
      stageBox && stickyBox && stickyBox.y + stickyBox.height <= stageBox.y + stageBox.height + 1,
      `expanded card overflowed short stage: sticky=${JSON.stringify(stickyBox)}, stage=${JSON.stringify(stageBox)}`,
    );
    assert.equal(
      await page.locator('.ps-hist-list').evaluate((el) => el.scrollHeight > el.clientHeight),
      true,
    );

    await page.evaluate(() => {
      window.clearFixtureCalls();
      window.setStageHeight(170);
      window.setScenario('fallbackOldDaemon');
    });
    await page.locator('.ps-idx:has-text("3 / 3")').waitFor();
    await page.locator('.ps-body').click();
    const shortMore = page.locator('.ps-hist-more');
    await shortMore.waitFor();
    await shortMore.scrollIntoViewIfNeeded();
    await shortMore.click();
    assert.deepEqual(await page.evaluate(() => window.fixtureCalls.at(-1)), { type: 'loadOlder' });
    await page.evaluate(() => window.setStageHeight(null));
    await page.keyboard.press('Escape');
    await page.locator('.ps-hist-list').waitFor({ state: 'detached' });

    // Old-daemon fallback (hasMore && !fullIndexed): shows .ps-hist-more and calls onLoadOlder
    await page.evaluate(() => {
      window.clearFixtureCalls();
      window.setScenario('fallbackOldDaemon');
    });
    await page.locator('.ps-idx:has-text("3 / 3")').waitFor();
    await page.locator('.ps-body').click();
    await page.locator('.ps-hist-more').waitFor();
    await page.locator('.ps-hist-more').click();
    const loadOlderCall = await page.evaluate(() => window.fixtureCalls.at(-1));
    assert.deepEqual(loadOlderCall, { type: 'loadOlder' });

    // English UI check
    await page.evaluate(() => window.setLangPref('en'));
    await page.locator('.ps-hist-list[aria-label="Prompt history"]').waitFor();
    assert.equal(await page.locator('.ps-hist-more').textContent(), 'Load earlier');

    // Dark theme contrast, keyboard focus ring, and screenshot on short5
    await page.evaluate(() => {
      window.setLangPref('zh');
      window.setTheme('dark');
      window.setScenario('short5');
    });
    await page.locator('html[data-theme="dark"]').waitFor();
    await page.locator('.ps-idx:has-text("5 / 5")').waitFor();
    await page.locator('.ps-body').click();
    await page.locator('.ps-hist-list[aria-label="历史提问"]').waitFor();

    const expandedBg = await page.locator('.prompt-sticky.expanded').evaluate((el) => getComputedStyle(el).backgroundColor);
    const darkRow4 = page.locator('.ps-hist-row[data-seq="40"]');
    await darkRow4.hover();
    await page.waitForTimeout(80);
    const darkRow4HoverBg = await darkRow4.evaluate((el) => getComputedStyle(el).backgroundColor);
    assert.notEqual(darkRow4HoverBg, expandedBg, 'dark hover row background must contrast with expanded panel');

    await page.locator('.ps-idx').hover();
    await page.waitForTimeout(60);
    const darkIdxHoverBg = await page.locator('.ps-idx').evaluate((el) => getComputedStyle(el).backgroundColor);
    assert.notEqual(darkIdxHoverBg, expandedBg, 'dark hover counter background must contrast with expanded panel');

    await page.locator('.ps-actions .ps-btn:not(:disabled)').last().focus();
    await page.keyboard.press('Tab');
    const activeFocused = await page.locator('.ps-hist-row[data-seq="50"].active').evaluate((el) => {
      const cs = getComputedStyle(el);
      return {
        isFocused: document.activeElement === el,
        outlineStyle: cs.outlineStyle,
        outlineWidth: cs.outlineWidth,
      };
    });
    assert.equal(activeFocused.isFocused, true);
    assert.notEqual(activeFocused.outlineStyle, 'none');
    assert.equal(activeFocused.outlineWidth, '2px');

    await darkRow4.hover();
    await page.waitForTimeout(100);
    await saveShot(page, '04-sticky-expanded-dark.png');

    assert.deepEqual(errors, []);
    assert.deepEqual(consoleErrors, []);
    await ctx.close();

    // 2. Mobile viewport verification (touch device, timestamps + 28x28 action buttons both visible)
    const mobCtx = await browser.newContext({
      viewport: { width: 390, height: 844 },
      deviceScaleFactor: 2,
      hasTouch: true,
    });
    const mobPage = await mobCtx.newPage();
    const mobErrors = [];
    const mobConsoleErrors = [];
    mobPage.on('pageerror', (e) => mobErrors.push(e.message));
    mobPage.on('console', (msg) => {
      if (msg.type() === 'error') mobConsoleErrors.push(msg.text());
    });

    await mobPage.goto(`${BASE}/tests/prompt-sticky-history.html`);
    await mobPage.locator('.ps-body').click();
    await mobPage.locator('.ps-hist-list').waitFor();

    const mobRow = mobPage.locator('.ps-hist-row[data-seq="40"]');
    const mobTimeDisplay = await mobRow.locator('.ps-hist-time').evaluate((el) => getComputedStyle(el).display);
    const mobActsDisplay = await mobRow.locator('.ps-hist-acts').evaluate((el) => getComputedStyle(el).display);
    assert.notEqual(mobTimeDisplay, 'none');
    assert.ok(mobActsDisplay === 'flex' || mobActsDisplay === 'inline-flex', `unexpected display: ${mobActsDisplay}`);

    const actBox = await mobRow.locator('.ps-hist-act').first().boundingBox();
    assert.ok(actBox && actBox.width >= 28 && actBox.height >= 28, `expected >=28x28 touch target, got ${JSON.stringify(actBox)}`);

    await mobPage.waitForTimeout(100);
    await saveShot(mobPage, '05-sticky-expanded-mobile.png');

    assert.deepEqual(mobErrors, []);
    assert.deepEqual(mobConsoleErrors, []);
    await mobCtx.close();

    console.log('PASS: prompt-sticky-history E2E across desktop (short5/long5/single1/fallback/dark/en) & mobile.');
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
