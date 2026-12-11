// End-to-end Playwright verification for the Feishu-style floating Notes selection toolbar.
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import os from 'node:os';

await fs.mkdir('out', { recursive: true });
const downloadsDir = path.join(os.homedir(), 'Downloads');

const PORT = 4191;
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
    /* ignore if Downloads inaccessible */
  }
}

async function dragTextInLocator(page, locator, { startFrac = 0.08, endFrac = 0.85, holdBeforeUp } = {}) {
  const box = await locator.boundingBox();
  assert.ok(box, 'target locator must have a bounding box');
  const y = box.y + Math.min(box.height / 2, 12);
  const x1 = box.x + box.width * startFrac;
  const x2 = box.x + box.width * endFrac;
  await page.mouse.move(x1, y);
  await page.mouse.down();
  await page.mouse.move(x2, y, { steps: 8 });
  if (holdBeforeUp) {
    await holdBeforeUp();
  }
  await page.mouse.up();
}

try {
  await waitServer(`${BASE}/tests/note-selection-bar.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    // Use 1080x820 viewport (narrow right edge just like the user's screenshot!)
    const ctx = await browser.newContext({
      viewport: { width: 1080, height: 820 },
      deviceScaleFactor: 2,
      permissions: ['clipboard-read', 'clipboard-write'],
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/tests/note-selection-bar.html`);
    await page.locator('.nw-prosemirror table').waitFor();

    // 1. Select text in the FAR-RIGHT column of the table (exact user screenshot scenario!)
    const rightCellStrong = page.locator('.nw-prosemirror table tr').nth(3).locator('td').nth(2).locator('strong');
    await rightCellStrong.waitFor();

    // Verify toolbar stays HIDDEN while mouse is held down mid-drag AND immediately after mouseup (300ms calm delay!)
    let countMidDrag = -1;
    await dragTextInLocator(page, rightCellStrong, {
      startFrac: 0.05,
      endFrac: 0.9,
      holdBeforeUp: async () => {
        await page.waitForTimeout(100);
        countMidDrag = await page.locator('.note-selection-bar').count();
      },
    });
    assert.equal(countMidDrag, 0, 'selection bar must NOT appear while mouse button is held down mid-drag');

    // Immediately after mouseup (~100ms), toolbar must STILL stay hidden (Feishu calm reveal delay)
    const bar = page.locator('.note-selection-bar');
    await page.waitForTimeout(100);
    assert.equal(await bar.count(), 0, 'selection bar must NOT flash immediately at 100ms after mouseup');

    // Quick Ctrl+C during the 300ms delay must cancel reveal completely (zero flash!)
    await page.keyboard.press('Control+c');
    await page.waitForTimeout(350);
    assert.equal(await bar.count(), 0, 'quick Ctrl+C during calm delay must prevent bar from ever appearing');

    // Clear selection, then select and pause -> after ~300ms calm delay, toolbar fades in cleanly
    await page.locator('.nw-prosemirror table tr').nth(2).locator('td').nth(0).click();
    await page.waitForTimeout(50);
    await dragTextInLocator(page, rightCellStrong, { startFrac: 0.05, endFrac: 0.9 });
    await page.waitForTimeout(100);
    assert.equal(await bar.count(), 0, 'bar should remain hidden during first 100ms of settle window');
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(180);

    // Verify SINGLE-ROW crisp layout (ZERO vertical wrap, ZERO right-edge clipping, ZERO block-picker inside tables)
    const barBox = await bar.boundingBox();
    assert.ok(barBox, 'selection bar must have bounding box');
    assert.ok(barBox.height <= 42, `expected single-row height <= 42px, got ${barBox.height}`);
    assert.ok(barBox.x + barBox.width <= 1080 - 8, `bar overflowed right edge: right=${barBox.x + barBox.width}`);
    assert.ok(barBox.x >= 335, `bar overflowed left of note pane: x=${barBox.x}`);

    // Verify EVERY button inside the bar is single-line and stays strictly inside the bar bounds
    const btnCheck = await bar.evaluate((el) => {
      const br = el.getBoundingClientRect();
      const buttons = Array.from(el.querySelectorAll('button'));
      return buttons.map((b) => {
        const r = b.getBoundingClientRect();
        return {
          text: b.textContent?.trim() ?? '',
          height: Math.round(r.height),
          overflowsVertically: r.top < br.top - 1 || r.bottom > br.bottom + 1,
          scrollHeightExceeds: b.scrollHeight > b.clientHeight + 2,
        };
      });
    });
    for (const b of btnCheck) {
      assert.ok(!b.overflowsVertically, `button "${b.text}" overflowed vertically`);
      assert.ok(!b.scrollHeightExceeds, `button "${b.text}" wrapped internally`);
      assert.ok(b.height <= 32, `button "${b.text}" too tall: ${b.height}px`);
    }

    // Verify block type picker is auto-hidden inside table cells, keeping the bar ultra-compact
    assert.equal(await bar.locator('.nsb-block-trigger').count(), 0, 'block picker should be hidden inside tables');
    // Verify table hover pills are suppressed while selection bar is open
    assert.equal(await page.locator('.nw-tbl-ctrl').count(), 0, 'table hover pills should step aside while selection bar is visible');

    // Screenshot 1: Right-column table cell selection (Light theme) — directly compares against user screenshot!
    await saveShot(page, 'notes-selbar-01-table-light.png');

    // 2. Escape dismisses the bar cleanly WITHOUT collapsing the text selection
    await page.keyboard.press('Escape');
    await bar.waitFor({ state: 'hidden', timeout: 1000 });
    const selAfterEsc = await page.evaluate(() => window.getSelection()?.toString() ?? '');
    assert.ok(selAfterEsc.length >= 2, `selection should stay intact after Escape, got "${selAfterEsc}"`);

    // 3. Ctrl+A must NOT pop up the floating toolbar
    await page.keyboard.press('Control+a');
    await page.waitForTimeout(150);
    assert.equal(await bar.count(), 0, 'Ctrl+A must NOT reveal the floating selection bar');

    // 4. Keyboard Shift+Arrow selection must NOT pop up the floating toolbar
    const firstPara = page.locator('.nw-prosemirror > p').first();
    const pBox = await firstPara.boundingBox();
    assert.ok(pBox);
    await page.mouse.click(pBox.x + 12, pBox.y + 10);
    await page.waitForTimeout(100);
    for (let i = 0; i < 6; i++) {
      await page.keyboard.press('Shift+ArrowRight');
    }
    await page.waitForTimeout(150);
    assert.equal(await bar.count(), 0, 'Shift+Arrow keyboard selection must NOT pop up the floating bar');

    // 5. Select text in prose paragraph via mouse drag -> block-type switcher IS shown
    const secondPara = page.locator('.nw-prosemirror > p').nth(1);
    await dragTextInLocator(page, secondPara, { startFrac: 0.05, endFrac: 0.45 });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(120);
    assert.equal(await bar.locator('.nsb-block-trigger').count(), 1, 'block picker should appear in normal prose');

    // Test opening block-type dropdown
    await bar.locator('.nsb-block-trigger').click();
    await page.locator('.nsb-popover').waitFor({ state: 'visible' });
    await saveShot(page, 'notes-selbar-02-prose-blockmenu.png');

    // Close block menu and open `···` More overflow menu
    await bar.locator('button[aria-label="更多操作"]').click();
    await page.locator('.nsb-popover').waitFor({ state: 'visible' });
    const moreText = await page.locator('.nsb-popover').innerText();
    assert.match(moreText, /拆分为独立笔记/);
    assert.match(moreText, /双链/);
    assert.match(moreText, /复制/);
    assert.match(moreText, /清除格式/);
    await saveShot(page, 'notes-selbar-03-more-menu.png');

    // Test inline link editor (NO modal popup!)
    await bar.locator('button[aria-label="插入链接"]').click();
    const linkIn = bar.locator('.nsb-link-input');
    await linkIn.waitFor({ state: 'visible' });
    assert.equal(await page.locator('.modal.dlg').count(), 0, 'link editor must be inline, not a modal dialog');
    await linkIn.fill('docs.feishu.cn/wiki/demo');
    await saveShot(page, 'notes-selbar-04-inline-link.png');
    await linkIn.press('Enter');
    await page.waitForTimeout(120);
    const hasLink = await page.locator('.nw-prosemirror a[href="https://docs.feishu.cn/wiki/demo"]').count();
    assert.ok(hasLink >= 1, 'inline link editor should normalize bare domain and apply link mark');

    // 6. Ctrl+C immediately dismisses the floating selection bar
    await page.keyboard.press('Control+c');
    await bar.waitFor({ state: 'hidden', timeout: 1000 });

    // 6b. Multi-line direction-aware positioning: drag top-to-bottom -> bar below last line; drag bottom-to-top -> bar above first line
    const p1Box = await firstPara.boundingBox();
    const p2Box = await secondPara.boundingBox();
    assert.ok(p1Box && p2Box);
    // Clear selection first
    await page.locator('.nw-prosemirror table tr').nth(2).locator('td').nth(0).click();
    await page.waitForTimeout(50);

    // Drag DOWN across paragraph 1 -> paragraph 2
    await page.mouse.move(p1Box.x + 18, p1Box.y + 10);
    await page.mouse.down();
    await page.mouse.move(p2Box.x + p2Box.width * 0.65, p2Box.y + 10, { steps: 10 });
    await page.mouse.up();
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(160);
    assert.ok(await bar.evaluate((el) => el.classList.contains('is-below')), 'multi-line downward drag should place bar below last line');
    await saveShot(page, 'notes-selbar-07-multiline-down.png');

    // Clear selection, then drag UP from paragraph 2 -> paragraph 1
    await page.locator('.nw-prosemirror table tr').nth(2).locator('td').nth(0).click();
    await page.waitForTimeout(50);
    await page.mouse.move(p2Box.x + p2Box.width * 0.55, p2Box.y + 10);
    await page.mouse.down();
    await page.mouse.move(p1Box.x + 18, p1Box.y + 10, { steps: 10 });
    await page.mouse.up();
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(160);
    assert.ok(await bar.evaluate((el) => el.classList.contains('is-above')), 'multi-line upward drag should place bar above first line');
    await saveShot(page, 'notes-selbar-08-multiline-up.png');
    await page.keyboard.press('Escape');
    await bar.waitFor({ state: 'hidden', timeout: 1000 });

    // 7. Dark theme verification on right-column table cell
    await page.evaluate(() => window.setFixtureTheme('dark'));
    await page.waitForTimeout(120);
    await dragTextInLocator(page, rightCellStrong, { startFrac: 0.08, endFrac: 0.88 });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(120);
    await saveShot(page, 'notes-selbar-05-table-dark.png');

    // 8. Source mode (CodeMirror 6) verification + parentheses URL + note switch reset (ri-6, ri-8)
    await page.evaluate(() => {
      window.setFixtureTheme('light');
      window.setFixtureMode('source');
    });
    const cmLine = page.locator('.cm-line').filter({ hasText: '上线前需逐项核查' }).first();
    await cmLine.waitFor({ state: 'visible' });
    await dragTextInLocator(page, cmLine, { startFrac: 0.06, endFrac: 0.48 });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.waitForTimeout(120);
    const srcBox = await bar.boundingBox();
    assert.ok(srcBox && srcBox.height <= 42, `Source mode bar height should be <= 42px, got ${srcBox?.height}`);
    await saveShot(page, 'notes-selbar-06-source-mode.png');

    // Source mode inline link with parentheses wraps destination in <...>
    await bar.locator('button[aria-label="插入链接"]').click();
    const srcLinkIn = bar.locator('.nsb-link-input');
    await srcLinkIn.waitFor({ state: 'visible' });
    await srcLinkIn.fill('https://en.wikipedia.org/wiki/Rust_(lang)');
    await srcLinkIn.press('Enter');
    await page.waitForTimeout(120);
    const logAfterSrcLink = await page.evaluate(() => window.getFixtureLog?.());
    assert.ok(
      logAfterSrcLink?.raw.includes('(<https://en.wikipedia.org/wiki/Rust_(lang)>)'),
      'Source mode link with parentheses must wrap destination in angle brackets',
    );

    // Switching note in Source mode while toolbar is open must dismiss stale bar cleanly
    await page.evaluate(() => window.switchFixtureNote?.(1));
    await bar.waitFor({ state: 'hidden', timeout: 1000 });
    await page.evaluate(() => {
      window.switchFixtureNote?.(0);
      window.setFixtureMode?.('live');
    });
    await page.locator('.nw-prosemirror table').waitFor({ state: 'visible' });

    // 9. Review regression checks:
    // 9a. Two-layer Android back (ri-2): first closes sub-panel, second closes toolbar
    await dragTextInLocator(page, rightCellStrong, { startFrac: 0.08, endFrac: 0.85 });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await bar.locator('button[aria-label="更多操作"]').click();
    await page.locator('.nsb-popover').waitFor({ state: 'visible' });
    const handled1 = await page.evaluate(() => window.__yiConsoleBack?.());
    assert.equal(handled1, true);
    await page.locator('.nsb-popover').waitFor({ state: 'hidden', timeout: 1000 });
    assert.equal(await bar.count(), 1, 'toolbar should stay open after first back closes sub-panel');
    const handled2 = await page.evaluate(() => window.__yiConsoleBack?.());
    assert.equal(handled2, true);
    await bar.waitFor({ state: 'hidden', timeout: 1000 });

    // 9b. Table Tab key synchronous selection update must NOT resurrect dismissed toolbar (ri-4)
    await page.locator('.nw-prosemirror table tr').nth(2).locator('td').nth(0).click();
    await page.waitForTimeout(50);
    await dragTextInLocator(page, rightCellStrong, { startFrac: 0.08, endFrac: 0.85 });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.keyboard.press('Tab');
    await page.waitForTimeout(420);
    assert.equal(await bar.count(), 0, 'pressing Tab in a table cell must keep toolbar dismissed');

    // 9c. Inline link blur / outside-click dismissal (ri-1)
    await dragTextInLocator(page, rightCellStrong, { startFrac: 0.08, endFrac: 0.85 });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await bar.locator('button[aria-label="插入链接"]').click();
    await bar.locator('.nsb-link-input').waitFor({ state: 'visible' });
    // Click outside into Notes Explorer -> toolbar must dismiss cleanly (not stranded!)
    await page.locator('.fixture-explorer').click({ position: { x: 40, y: 120 } });
    await bar.waitFor({ state: 'hidden', timeout: 1000 });

    // 9d. Double-clicking a single character word ("a") triggers toolbar even though PointerEvent.detail === 0 (ri-3)
    const singleCharPara = page.locator('.nw-prosemirror > p').filter({ hasText: 'Token a end' }).first();
    await singleCharPara.scrollIntoViewIfNeeded();
    const scRect = await singleCharPara.evaluate((el) => {
      const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
      const node = walker.nextNode();
      const idx = node?.textContent?.indexOf(' a ') ?? -1;
      const range = document.createRange();
      range.setStart(node, idx + 1);
      range.setEnd(node, idx + 2);
      const r = range.getBoundingClientRect();
      return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
    });
    await page.mouse.dblclick(scRect.x, scRect.y);
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.keyboard.press('Escape');
    await bar.waitFor({ state: 'hidden', timeout: 1000 });

    // 9e. Turning a bullet list item into H2 from block menu works cleanly (ri-5)
    const listItemPara = page.locator('.nw-prosemirror ul li p').first();
    await listItemPara.scrollIntoViewIfNeeded();
    await dragTextInLocator(page, listItemPara, { startFrac: 0.06, endFrac: 0.45 });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await bar.locator('.nsb-block-trigger').click();
    await page.locator('.nsb-pop-item', { hasText: '二级标题' }).click();
    await page.waitForTimeout(150);
    const convertedH2 = await page.locator('.nw-prosemirror h2', { hasText: '列表项用于测试' }).count();
    assert.equal(convertedH2, 1, 'selecting H2 inside a bullet list item should lift and convert to H2');
    await page.keyboard.press('Escape');
    await bar.waitFor({ state: 'hidden', timeout: 1000 });

    // 9f. Touch long-press handoff (pointerdown[touch] -> selection -> pointercancel) still reveals bar (ri-0)
    await page.evaluate(() => {
      const p = document.querySelector('.nw-prosemirror > p');
      if (!p) return;
      const walker = document.createTreeWalker(p, NodeFilter.SHOW_TEXT);
      let textNode = walker.nextNode();
      while (textNode && (textNode.textContent?.trim().length ?? 0) < 2) {
        textNode = walker.nextNode();
      }
      if (!textNode || !textNode.textContent) return;
      const rect = p.getBoundingClientRect();
      p.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerType: 'touch', clientX: rect.left + 24, clientY: rect.top + 10 }));
      const range = document.createRange();
      range.setStart(textNode, 0);
      range.setEnd(textNode, Math.min(6, textNode.textContent.length));
      const sel = window.getSelection();
      sel?.removeAllRanges();
      sel?.addRange(range);
      window.dispatchEvent(new PointerEvent('pointercancel', { bubbles: true, pointerType: 'touch' }));
    });
    await bar.waitFor({ state: 'visible', timeout: 2000 });
    await page.keyboard.press('Escape');
    await bar.waitFor({ state: 'hidden', timeout: 1000 });

    // 9g. Clicking block/table overlay handle after Esc must NOT re-arm selection bar (ri-9)
    await page.locator('.nw-prosemirror > h2').first().hover();
    const gutterBtn = page.locator('.nw-block-gutter .nw-gutter-btn').first();
    if (await gutterBtn.count()) {
      await gutterBtn.dispatchEvent('pointerdown', { bubbles: true, pointerType: 'mouse', button: 0 });
      await page.evaluate(() => window.dispatchEvent(new PointerEvent('pointerup', { bubbles: true, pointerType: 'mouse', button: 0 })));
      await page.waitForTimeout(420);
      assert.equal(await bar.count(), 0, 'clicking block gutter handle must NOT resurrect selection bar');
    }

    assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
    await ctx.close();

    console.log('PASS: note-selection-bar E2E (all 10 review fixes + zero-wrap right-col table, 300ms delay, multi-line direction, block menu, inline link, more menu, dark theme, source mode).');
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
