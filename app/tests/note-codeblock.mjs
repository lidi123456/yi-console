// End-to-end Playwright verification for Notes code block no-wrap + horizontal scrolling (Live & Read modes).
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import os from 'node:os';

await fs.mkdir('out', { recursive: true });
const downloadsDir = path.join(os.homedir(), 'Downloads');

const PORT = 4195;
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
  await waitServer(`${BASE}/tests/note-codeblock.html`);
  // Pass ignoreDefaultArgs: ['--hide-scrollbars'] so real Chromium scrollbars render in headless screenshots.
  const browser = await chromium.launch({
    channel: 'chrome',
    headless: true,
    ignoreDefaultArgs: ['--hide-scrollbars'],
  });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 1080, height: 820 },
      deviceScaleFactor: 2,
      permissions: ['clipboard-read', 'clipboard-write'],
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/tests/note-codeblock.html`);
    const wraps = page.locator('.nw-code-wrap');
    await wraps.first().waitFor({ state: 'visible' });

    // 1. Live mode: verify 3-line properties block does NOT wrap and has horizontal overflow
    const liveMetrics = await page.evaluate(() => {
      const canvas = document.querySelector('.ne-doc-canvas');
      const canvasRect = canvas.getBoundingClientRect();
      const blocks = Array.from(document.querySelectorAll('.nw-code-wrap'));
      return {
        canvasWidth: canvasRect.width,
        docOverflowX: document.documentElement.scrollWidth - document.documentElement.clientWidth,
        blocks: blocks.map((wrap) => {
          const pre = wrap.querySelector('.nw-code-pre');
          const content = wrap.querySelector('[data-node-view-content]');
          const reactEl = wrap.querySelector('[data-node-view-content-react]');
          const bar = wrap.querySelector('.nw-code-bar');
          const ps = getComputedStyle(pre);
          const cs = getComputedStyle(content);
          const rs = getComputedStyle(reactEl);
          const lineHeight = parseFloat(ps.lineHeight);
          const wrapRect = wrap.getBoundingClientRect();
          const barRect = bar.getBoundingClientRect();
          // Measure visual line count via Range client rects on text nodes inside reactEl
          const range = document.createRange();
          range.selectNodeContents(reactEl);
          const rects = Array.from(range.getClientRects()).filter((r) => r.width > 0 && r.height > 0);
          const distinctTops = new Set(rects.map((r) => Math.round(r.top / 4)));
          return {
            textLines: (reactEl.textContent || '').split('\n').length,
            visualLines: distinctTops.size,
            lineHeight,
            wrapWidth: wrapRect.width,
            preClientWidth: pre.clientWidth,
            preScrollWidth: pre.scrollWidth,
            preClientHeight: pre.clientHeight,
            preOffsetHeight: pre.offsetHeight,
            scrollbarHeight: pre.offsetHeight - pre.clientHeight,
            preWhiteSpace: ps.whiteSpace,
            contentWhiteSpace: cs.whiteSpace,
            reactWhiteSpace: rs.whiteSpace,
            wordBreak: cs.wordBreak,
            overflowWrap: cs.overflowWrap,
            barRightOffset: Math.round(wrapRect.right - barRect.right),
          };
        }),
      };
    });

    assert.equal(liveMetrics.docOverflowX, 0, `document must not horizontally overflow, got ${liveMetrics.docOverflowX}`);
    assert.equal(liveMetrics.blocks.length, 4, `expected 4 code blocks, got ${liveMetrics.blocks.length}`);

    const propBlock = liveMetrics.blocks[0];
    assert.equal(propBlock.textLines, 3);
    assert.equal(propBlock.visualLines, 3, `properties code block must stay 3 visual lines (no wrap), got ${propBlock.visualLines}`);
    assert.equal(propBlock.preWhiteSpace, 'pre');
    assert.equal(propBlock.contentWhiteSpace, 'pre');
    assert.equal(propBlock.reactWhiteSpace, 'pre');
    assert.equal(propBlock.wordBreak, 'normal');
    assert.equal(propBlock.overflowWrap, 'normal');
    assert.ok(propBlock.preScrollWidth > propBlock.preClientWidth + 40, `expected horizontal overflow, got scroll=${propBlock.preScrollWidth}, client=${propBlock.preClientWidth}`);
    assert.ok(propBlock.wrapWidth <= liveMetrics.canvasWidth + 1, `code wrap must fit canvas (${liveMetrics.canvasWidth}), got ${propBlock.wrapWidth}`);
    assert.ok(propBlock.scrollbarHeight >= 8, `expected desktop horizontal scrollbar height >= 8px, got ${propBlock.scrollbarHeight}`);

    // Short code block must NOT show horizontal scrollbar
    const shortBlock = liveMetrics.blocks[1];
    assert.equal(shortBlock.textLines, 2);
    assert.equal(shortBlock.visualLines, 2);
    assert.ok(shortBlock.preScrollWidth <= shortBlock.preClientWidth + 1, `short code block should not overflow: scroll=${shortBlock.preScrollWidth}, client=${shortBlock.preClientWidth}`);
    assert.equal(shortBlock.scrollbarHeight, 0, `short code block should have 0 scrollbar height, got ${shortBlock.scrollbarHeight}`);

    // Callout & Task List nested long code blocks must scroll internally without breaking canvas width
    for (const idx of [2, 3]) {
      const b = liveMetrics.blocks[idx];
      assert.equal(b.visualLines, 1, `nested code block #${idx} must stay 1 visual line, got ${b.visualLines}`);
      assert.ok(b.preScrollWidth > b.preClientWidth + 100, `nested code block #${idx} must overflow horizontally`);
      assert.ok(b.wrapWidth <= liveMetrics.canvasWidth + 1, `nested code block #${idx} must stay inside canvas`);
    }

    // Save Light mode screenshot (unscrolled, showing resting scrollbar!)
    await saveShot(page, 'notes-codeblock-live-light.png');

    // 2. Scroll to far right: verify right padding (~14px) is preserved and toolbar stays pinned
    const scrollCheck = await page.evaluate(() => {
      const wrap = document.querySelectorAll('.nw-code-wrap')[0];
      const pre = wrap.querySelector('.nw-code-pre');
      const reactEl = wrap.querySelector('[data-node-view-content-react]');
      const bar = wrap.querySelector('.nw-code-bar');
      const barBefore = bar.getBoundingClientRect().right;
      pre.scrollLeft = pre.scrollWidth;
      const barAfter = bar.getBoundingClientRect().right;
      const preRect = pre.getBoundingClientRect();
      const range = document.createRange();
      range.selectNodeContents(reactEl);
      const maxTextRight = Math.max(...Array.from(range.getClientRects()).map((r) => r.right));
      return {
        scrollLeft: pre.scrollLeft,
        barDrift: Math.abs(barAfter - barBefore),
        rightGap: Math.round(preRect.right - maxTextRight),
      };
    });
    assert.ok(scrollCheck.scrollLeft > 40, `expected scrollLeft > 40, got ${scrollCheck.scrollLeft}`);
    assert.ok(scrollCheck.barDrift <= 1, `toolbar should stay pinned when scrolling horizontally, drifted ${scrollCheck.barDrift}px`);
    assert.ok(scrollCheck.rightGap >= 10, `expected preserved right padding >= 10px at max scroll, got ${scrollCheck.rightGap}px`);

    // Hover the code block to verify hover scrollbar highlight + screenshot
    const firstPre = page.locator('.nw-code-pre').first();
    const firstBox = await firstPre.boundingBox();
    await page.mouse.move(firstBox.x + firstBox.width / 2, firstBox.y + firstBox.height / 2);
    await page.waitForTimeout(120);
    await saveShot(page, 'notes-codeblock-live-scrolled-light.png');

    // 3. Test Find-in-Note horizontal auto-scroll to far-right token
    await page.evaluate(() => {
      document.querySelectorAll('.nw-code-pre')[0].scrollLeft = 0;
      window.setFixtureFind('tail01');
    });
    await page.waitForTimeout(450);
    const findScroll = await page.evaluate(() => {
      const pre = document.querySelectorAll('.nw-code-pre')[0];
      const hit = pre.querySelector('[data-find-active="1"]');
      const pr = pre.getBoundingClientRect();
      const hr = hit ? hit.getBoundingClientRect() : null;
      return {
        scrollLeft: pre.scrollLeft,
        hitFound: Boolean(hit),
        hitVisible: Boolean(hr && hr.left >= pr.left && hr.right <= pr.right),
      };
    });
    assert.ok(findScroll.hitFound, 'active find match must exist inside first code block');
    assert.ok(findScroll.scrollLeft > 40, `find should horizontally scroll code block, got scrollLeft=${findScroll.scrollLeft}`);
    assert.ok(findScroll.hitVisible, 'active find match must be scrolled into visible horizontal range');
    await page.evaluate(() => window.setFixtureFind(''));

    // 4. Test Copy button copies exact unwrapped 3-line text
    await page.locator('.nw-code-copy').first().click();
    await page.waitForTimeout(80);
    const copied = await page.evaluate(() => navigator.clipboard.readText());
    assert.equal(copied.split('\n').length, 3);
    assert.ok(copied.includes('demo-review-assistant-api'));
    assert.ok(copied.includes('tail01'));

    // 5. Dark mode screenshot (Live)
    await page.evaluate(() => {
      document.querySelectorAll('.nw-code-pre')[0].scrollLeft = 0;
      window.setFixtureTheme('dark');
    });
    await page.waitForTimeout(150);
    await saveShot(page, 'notes-codeblock-live-dark.png');

    // 6. Read mode checks (shares RichNoteEditor in readOnly mode: zero layout shift, lang pill instead of <select>, copy button preserved)
    await page.evaluate(() => {
      window.setFixtureTheme('light');
      window.setFixtureMode('read');
    });
    await page.locator('.nw-editor-root.is-readonly .nw-code-pre').first().waitFor({ state: 'visible' });
    await page.waitForTimeout(120);

    const readMetrics = await page.evaluate(() => {
      const wraps = Array.from(document.querySelectorAll('.nw-editor-root.is-readonly .nw-code-wrap'));
      return wraps.map((wrap) => {
        const pre = wrap.querySelector('.nw-code-pre');
        const content = wrap.querySelector('[data-node-view-content-react]') || wrap.querySelector('[data-node-view-content]');
        const ps = getComputedStyle(pre);
        const cs = getComputedStyle(content);
        const range = document.createRange();
        range.selectNodeContents(content);
        const rects = Array.from(range.getClientRects()).filter((r) => r.width > 0 && r.height > 0);
        const distinctTops = new Set(rects.map((r) => Math.round(r.top / 4)));
        pre.scrollLeft = pre.scrollWidth;
        const maxTextRight = Math.max(...Array.from(range.getClientRects()).map((r) => r.right));
        const rightGap = Math.round(pre.getBoundingClientRect().right - maxTextRight);
        pre.scrollLeft = 0;
        const borderY = parseFloat(ps.borderTopWidth) + parseFloat(ps.borderBottomWidth);
        return {
          visualLines: distinctTops.size,
          whiteSpace: ps.whiteSpace,
          codeWhiteSpace: cs.whiteSpace,
          scrollWidth: pre.scrollWidth,
          clientWidth: pre.clientWidth,
          scrollbarHeight: Math.round(pre.offsetHeight - pre.clientHeight - borderY),
          rightGap,
          hasSelect: Boolean(wrap.querySelector('select.nw-code-lang')),
          hasLangPill: Boolean(wrap.querySelector('.nw-code-lang-pill')),
          hasCopyBtn: Boolean(wrap.querySelector('button.nw-code-copy')),
        };
      });
    });

    assert.ok(readMetrics.length >= 2, 'expected >= 2 code blocks in Read mode');
    assert.equal(readMetrics[0].visualLines, 3, `Read mode properties block must stay 3 visual lines, got ${readMetrics[0].visualLines}`);
    assert.equal(readMetrics[0].whiteSpace, 'pre');
    assert.equal(readMetrics[0].codeWhiteSpace, 'pre');
    assert.equal(readMetrics[0].hasSelect, false, 'Read mode code block must replace <select> with static language pill');
    assert.equal(readMetrics[0].hasLangPill, true, 'Read mode code block must render language pill');
    assert.equal(readMetrics[0].hasCopyBtn, true, 'Read mode code block must preserve 1-click Copy button');
    assert.ok(readMetrics[0].scrollWidth > readMetrics[0].clientWidth + 40, `Read mode properties block must overflow horizontally: ${JSON.stringify(readMetrics[0])}`);
    assert.ok(readMetrics[0].scrollbarHeight >= 8);
    assert.ok(readMetrics[0].rightGap >= 10, `Read mode right padding must be preserved on max scroll, got ${readMetrics[0].rightGap}px`);
    assert.ok(readMetrics[1].scrollWidth <= readMetrics[1].clientWidth + 1, 'Read mode short code block must not overflow');
    assert.equal(readMetrics[1].scrollbarHeight, 0, 'Read mode short code block must not show scrollbar');

    // Also test dragging the horizontal scrollbar thumb directly in Live mode
    await page.evaluate(() => window.setFixtureMode('live'));
    await page.locator('.nw-code-pre').first().waitFor({ state: 'visible' });
    await page.evaluate(() => { document.querySelectorAll('.nw-code-pre')[0].scrollLeft = 0; });
    const preBox = await page.locator('.nw-code-pre').first().boundingBox();
    const trackY = preBox.y + preBox.height - 5;
    await page.mouse.move(preBox.x + 80, trackY);
    await page.mouse.down();
    await page.mouse.move(preBox.x + preBox.width - 30, trackY, { steps: 8 });
    await page.mouse.up();
    await page.waitForTimeout(80);
    const draggedScrollLeft = await page.evaluate(() => document.querySelectorAll('.nw-code-pre')[0].scrollLeft);
    assert.ok(draggedScrollLeft > 20, `dragging horizontal scrollbar thumb in Live mode must scroll code block, got scrollLeft=${draggedScrollLeft}`);

    // Switch back to Read mode for Read Find + screenshot
    await page.evaluate(() => window.setFixtureMode('read'));
    await page.locator('.nw-editor-root.is-readonly .nw-code-pre').first().waitFor({ state: 'visible' });

    // Read mode Find-in-Note horizontal auto-scroll
    await page.evaluate(() => window.setFixtureFind('tail01'));
    await page.waitForTimeout(450);
    const readFind = await page.evaluate(() => {
      const pre = document.querySelectorAll('.nw-editor-root.is-readonly .nw-code-pre')[0];
      const hit = pre.querySelector('[data-find-active="1"]');
      const pr = pre.getBoundingClientRect();
      const hr = hit ? hit.getBoundingClientRect() : null;
      return {
        scrollLeft: pre.scrollLeft,
        hitFound: Boolean(hit),
        hitVisible: Boolean(hr && hr.left >= pr.left && hr.right <= pr.right),
      };
    });
    assert.ok(readFind.hitFound && readFind.scrollLeft > 40 && readFind.hitVisible, `Read mode find should scroll horizontally: ${JSON.stringify(readFind)}`);
    await page.evaluate(() => {
      window.setFixtureFind('');
      document.querySelectorAll('.nw-editor-root.is-readonly .nw-code-pre')[0].scrollLeft = 0;
    });
    await page.waitForTimeout(100);
    await saveShot(page, 'notes-codeblock-read-light.png');

    // 7. Mobile viewport check (Live mode)
    await page.setViewportSize({ width: 390, height: 844 });
    await page.evaluate(() => window.setFixtureMode('live'));
    await page.locator('.nw-code-wrap').first().waitFor({ state: 'visible' });
    await page.waitForTimeout(150);
    const mobileCheck = await page.evaluate(() => {
      const pre = document.querySelectorAll('.nw-code-pre')[0];
      const ps = getComputedStyle(pre);
      return {
        docOverflowX: document.documentElement.scrollWidth - document.documentElement.clientWidth,
        scrollWidth: pre.scrollWidth,
        clientWidth: pre.clientWidth,
        paddingTop: parseFloat(ps.paddingTop),
      };
    });
    assert.equal(mobileCheck.docOverflowX, 0, `mobile viewport must not overflow horizontally, got ${mobileCheck.docOverflowX}`);
    assert.ok(mobileCheck.scrollWidth > mobileCheck.clientWidth + 200);
    assert.ok(mobileCheck.paddingTop >= 34, `mobile code block padding-top must be >= 34px, got ${mobileCheck.paddingTop}`);
    await saveShot(page, 'notes-codeblock-live-mobile.png');

    assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
    console.log('ALL NOTES CODEBLOCK E2E CHECKS PASSED:', JSON.stringify({
      liveProp: { visualLines: propBlock.visualLines, scrollW: propBlock.preScrollWidth, clientW: propBlock.preClientWidth, sbH: propBlock.scrollbarHeight },
      scrollCheck,
      findScroll,
      readProp: { visualLines: readMetrics[0].visualLines, scrollW: readMetrics[0].scrollWidth, clientW: readMetrics[0].clientWidth, sbH: readMetrics[0].scrollbarHeight, rightGap: readMetrics[0].rightGap },
      mobileCheck,
    }));
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    try {
      if (process.platform === 'win32') {
        execFileSync('taskkill', ['/PID', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
      } else {
        vite.kill('SIGKILL');
      }
    } catch {
      /* ignore */
    }
  }
}
