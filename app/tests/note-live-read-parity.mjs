// End-to-end Playwright verification for Notes Live <-> Read 0px visual parity and calm read-only ergonomics.
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import os from 'node:os';

await fs.mkdir('out', { recursive: true });
const downloadsDir = path.join(os.homedir(), 'Downloads');

const PORT = 4198;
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
  await waitServer(`${BASE}/tests/note-live-read-parity.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 1120, height: 860 },
      deviceScaleFactor: 2,
      locale: 'zh-CN',
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/tests/note-live-read-parity.html`);
    await page.locator('.nw-prosemirror h2').waitFor({ state: 'visible' });
    await page.locator('.cm-lp-diagram-img').waitFor({ state: 'visible', timeout: 15000 });
    await page.waitForTimeout(250);

    await saveShot(page, 'notes-parity-live-light.png');

    // Mark the live ProseMirror DOM node to assert zero unmount across Live <-> Read
    const liveSnap = await page.evaluate(() => {
      const pm = document.querySelector('.nw-prosemirror');
      pm.__yiSameInstance = true;
      const scroller = document.querySelector('.ne-doc-scroll');
      scroller.scrollTop = 140;
      const pick = (sel) => {
        const el = document.querySelector(sel);
        if (!el) return null;
        const r = el.getBoundingClientRect();
        const cs = getComputedStyle(el);
        return {
          top: Math.round(r.top * 10) / 10,
          left: Math.round(r.left * 10) / 10,
          width: Math.round(r.width * 10) / 10,
          height: Math.round(r.height * 10) / 10,
          fontSize: cs.fontSize,
          fontWeight: cs.fontWeight,
          lineHeight: cs.lineHeight,
          color: cs.color,
          bg: cs.backgroundColor,
          borderLeftColor: cs.borderLeftColor,
        };
      };
      return {
        scrollTop: scroller.scrollTop,
        title: pick('textarea.ne-title-input'),
        props: pick('.notes-props'),
        h2: pick('.nw-prosemirror h2'),
        h3: pick('.nw-prosemirror h3'),
        inlineCode: pick('.nw-prosemirror p code'),
        quote: pick('.nw-prosemirror blockquote'),
        callout: pick('.nw-callout'),
        table: pick('.nw-prosemirror table'),
        codeWrap: pick('.nw-code-wrap'),
        mermaid: pick('.nw-mermaid-card'),
      };
    });

    // Switch to Read mode in-place
    await page.evaluate(() => window.setFixtureMode('read'));
    await page.locator('.nw-editor-root.is-readonly').waitFor({ state: 'visible' });
    await page.waitForTimeout(120);

    const readSnap = await page.evaluate(() => {
      const pm = document.querySelector('.nw-prosemirror');
      const scroller = document.querySelector('.ne-doc-scroll');
      const pick = (sel) => {
        const el = document.querySelector(sel);
        if (!el) return null;
        const r = el.getBoundingClientRect();
        const cs = getComputedStyle(el);
        return {
          top: Math.round(r.top * 10) / 10,
          left: Math.round(r.left * 10) / 10,
          width: Math.round(r.width * 10) / 10,
          height: Math.round(r.height * 10) / 10,
          fontSize: cs.fontSize,
          fontWeight: cs.fontWeight,
          lineHeight: cs.lineHeight,
          color: cs.color,
          bg: cs.backgroundColor,
          borderLeftColor: cs.borderLeftColor,
        };
      };
      return {
        sameInstance: Boolean(pm?.__yiSameInstance),
        contentEditable: pm?.getAttribute('contenteditable'),
        scrollTop: scroller.scrollTop,
        titleReadOnly: Boolean(document.querySelector('textarea.ne-title-input')?.readOnly),
        hasPropsExpand: Boolean(document.querySelector('.np-expand-btn')),
        hasCodeSelect: Boolean(document.querySelector('select.nw-code-lang')),
        hasCodePill: Boolean(document.querySelector('.nw-code-lang-pill')),
        hasCodeCopy: Boolean(document.querySelector('button.nw-code-copy')),
        hasCalloutInput: Boolean(document.querySelector('input.nw-callout-title-in')),
        hasCalloutRoTitle: Boolean(document.querySelector('.nw-callout-title-ro')),
        hasCalloutDel: Boolean(document.querySelector('.nw-callout-del')),
        hasCardActs: Boolean(document.querySelector('.nw-card-acts')),
        title: pick('textarea.ne-title-input'),
        props: pick('.notes-props'),
        h2: pick('.nw-prosemirror h2'),
        h3: pick('.nw-prosemirror h3'),
        inlineCode: pick('.nw-prosemirror p code'),
        quote: pick('.nw-prosemirror blockquote'),
        callout: pick('.nw-callout'),
        table: pick('.nw-prosemirror table'),
        codeWrap: pick('.nw-code-wrap'),
        mermaid: pick('.nw-mermaid-card'),
      };
    });

    assert.equal(readSnap.sameInstance, true, 'Switching Live -> Read must keep the same ProseMirror DOM instance (no unmount/reload)');
    assert.equal(readSnap.contentEditable, 'false', 'Read mode ProseMirror must have contenteditable="false"');
    assert.equal(readSnap.scrollTop, liveSnap.scrollTop, `scrollTop must not jump on Live -> Read (${liveSnap.scrollTop} vs ${readSnap.scrollTop})`);
    assert.equal(readSnap.titleReadOnly, true, 'Inline title must be readOnly in Read mode');
    assert.equal(readSnap.hasPropsExpand, false, 'PropertiesPanel must hide + Properties trigger in Read mode');
    assert.equal(readSnap.hasCodeSelect, false, 'Code block must hide language <select> in Read mode');
    assert.equal(readSnap.hasCodePill, true, 'Code block must display static language pill in Read mode');
    assert.equal(readSnap.hasCodeCopy, true, 'Code block must keep 1-click Copy button in Read mode');
    assert.equal(readSnap.hasCalloutInput, false, 'Callout must hide title <input> in Read mode');
    assert.equal(readSnap.hasCalloutRoTitle, true, 'Callout must display static title in Read mode');
    assert.equal(readSnap.hasCalloutDel, false, 'Callout must hide delete button in Read mode');
    assert.equal(readSnap.hasCardActs, false, 'Mermaid/Image/Whiteboard cards must hide edit/delete overlays in Read mode');

    for (const key of ['title', 'props', 'h2', 'h3', 'inlineCode', 'quote', 'callout', 'table', 'codeWrap', 'mermaid']) {
      const a = liveSnap[key];
      const b = readSnap[key];
      assert.ok(a && b, `missing geometry for ${key}`);
      assert.ok(Math.abs(a.top - b.top) <= 1, `${key}.top shifted: Live=${a.top} vs Read=${b.top}`);
      assert.ok(Math.abs(a.height - b.height) <= 1, `${key}.height shifted: Live=${a.height} vs Read=${b.height}`);
      assert.ok(Math.abs(a.width - b.width) <= 1, `${key}.width shifted: Live=${a.width} vs Read=${b.width}`);
      assert.equal(a.fontSize, b.fontSize, `${key}.fontSize mismatch`);
      assert.equal(a.fontWeight, b.fontWeight, `${key}.fontWeight mismatch`);
      assert.equal(a.bg, b.bg, `${key}.bg mismatch`);
      assert.equal(a.borderLeftColor, b.borderLeftColor, `${key}.borderLeftColor mismatch`);
    }

    // Reset scrollTop to 0 and capture clean Light Read screenshot for side-by-side comparison with Live Light
    await page.evaluate(() => { document.querySelector('.ne-doc-scroll').scrollTop = 0; });
    await page.waitForTimeout(80);
    await saveShot(page, 'notes-parity-read-light.png');

    // Hover table & paragraph in Read mode: zero block gutter or table controls may appear
    const cellBox = await page.locator('.nw-prosemirror td').first().boundingBox();
    await page.mouse.move(cellBox.x + 20, cellBox.y + 10);
    await page.waitForTimeout(100);
    assert.equal(await page.locator('.nw-block-gutter').count(), 0, 'Read mode must not show block gutter handles');
    assert.equal(await page.locator('.nw-tbl-ctrl').count(), 0, 'Read mode must not show table hover controls');

    // Drag-select text in Read mode: zero floating selection bar may pop up
    const quoteBox = await page.locator('.nw-prosemirror blockquote').boundingBox();
    await page.mouse.move(quoteBox.x + 20, quoteBox.y + 12);
    await page.mouse.down();
    await page.mouse.move(quoteBox.x + 180, quoteBox.y + 12, { steps: 6 });
    await page.mouse.up();
    await page.waitForTimeout(420);
    assert.equal(await page.locator('.note-selection-bar').count(), 0, 'Read mode must not show floating selection toolbar');

    // Clicking a task checkbox in Read mode triggers onToggleReadCheck on the exact right line even in a mixed list
    const boxes = page.locator("ul[data-type='taskList'] li > label input[type='checkbox']");
    assert.equal(await boxes.count(), 2, 'mixed list must only render 2 checkboxes (plain bullet must not become taskItem)');
    const firstBox = boxes.first();
    assert.equal(await firstBox.isChecked(), false);
    await firstBox.click();
    await page.waitForTimeout(100);
    assert.equal(await firstBox.isChecked(), true, 'Read mode checkbox click should toggle checked state');
    const log1 = await page.evaluate(() => window.getFixtureLog());
    assert.equal(log1.toggledChecks.length, 1, 'onToggleReadCheck should fire once');
    assert.equal(log1.toggledChecks[0].checked, true);

    // When onToggleReadCheck returns false (e.g. pendingCreate preview), checkbox must revert instead of desyncing
    await page.evaluate(() => window.setFixtureRejectChecks(true));
    await firstBox.click();
    await page.waitForTimeout(80);
    assert.equal(await firstBox.isChecked(), true, 'declined Read checkbox toggle must not desync DOM state');
    await page.evaluate(() => window.setFixtureRejectChecks(false));

    // Clicking relative .md link in Read mode navigates via onOpenWikilink
    await page.locator('.nw-prosemirror a[href="上线手册/API.md"]').click();
    await page.waitForTimeout(60);
    const log2 = await page.evaluate(() => window.getFixtureLog());
    assert.deepEqual(log2.openedLinks, ['上线手册/API.md'], 'relative .md link click in Read mode must open target note');

    // Mermaid stage in Read mode must show cursor: zoom-in and open Lightbox on click (not inline source editor)
    const mermaidCursor = await page.evaluate(() => getComputedStyle(document.querySelector('.nw-mermaid-stage')).cursor);
    assert.equal(mermaidCursor, 'zoom-in', `Read mode Mermaid stage must have cursor: zoom-in, got ${mermaidCursor}`);
    await page.locator('.nw-mermaid-stage').click();
    await page.locator('.lightbox').waitFor({ state: 'visible' });
    assert.equal(await page.locator('.nw-inline-textarea').count(), 0, 'Read mode Mermaid click must not open source editor');
    await page.keyboard.press('Escape');
    await page.locator('.lightbox').waitFor({ state: 'hidden' });

    // Long Callout title in narrow Read viewport must wrap cleanly without overflowing into Callout body
    await page.setViewportSize({ width: 460, height: 860 });
    await page.waitForTimeout(80);
    const longCalloutCheck = await page.evaluate(() => {
      const callouts = Array.from(document.querySelectorAll('.nw-callout'));
      const last = callouts[callouts.length - 1];
      const title = last?.querySelector('.nw-callout-title-ro');
      const body = last?.querySelector('.nw-callout-body');
      const tr = title.getBoundingClientRect();
      const br = body.getBoundingClientRect();
      return {
        scrollH: title.scrollHeight,
        clientH: title.clientHeight,
        titleBottom: Math.round(tr.bottom),
        bodyTop: Math.round(br.top),
      };
    });
    assert.ok(longCalloutCheck.scrollH <= longCalloutCheck.clientH + 2, `long Callout title overflowed vertically: ${JSON.stringify(longCalloutCheck)}`);
    assert.ok(longCalloutCheck.titleBottom <= longCalloutCheck.bodyTop + 2, `long Callout title overlapped body: ${JSON.stringify(longCalloutCheck)}`);
    await page.setViewportSize({ width: 1120, height: 860 });
    await page.waitForTimeout(80);

    // In-note Find in Read mode finds matches with replaceable === 0
    const findRes = await page.evaluate(() => window.setFixtureFind('mp-as'));
    assert.ok(findRes.total >= 2, `expected >= 2 matches for mp-as in Read mode, got ${findRes.total}`);
    assert.equal(findRes.replaceable, 0, 'Read mode Find must report replaceable=0');
    await page.evaluate(() => window.setFixtureFind(''));

    // Dark theme Read mode screenshot
    await page.evaluate(() => {
      document.querySelector('.ne-doc-scroll').scrollTop = 0;
      window.setFixtureTheme('dark');
    });
    await page.waitForTimeout(150);
    await saveShot(page, 'notes-parity-read-dark.png');

    // Regression for ri-0: mounting initially in Read mode, then switching in-place to Live mode must still reveal NoteSelectionBar
    await page.goto(`${BASE}/tests/note-live-read-parity.html?mode=read`);
    await page.locator('.nw-editor-root.is-readonly').waitFor({ state: 'visible' });
    await page.evaluate(() => window.setFixtureMode('live'));
    await page.locator('.nw-editor-root:not(.is-readonly)').waitFor({ state: 'visible' });
    await page.waitForTimeout(80);
    const liveQuoteBox = await page.locator('.nw-prosemirror blockquote').boundingBox();
    await page.mouse.move(liveQuoteBox.x + 24, liveQuoteBox.y + 12);
    await page.mouse.down();
    await page.mouse.move(liveQuoteBox.x + 210, liveQuoteBox.y + 12, { steps: 6 });
    await page.mouse.up();
    await page.locator('.note-selection-bar').waitFor({ state: 'visible', timeout: 2000 });

    // Regression for lazy+Suspense mount with non-canonical blank lines (reproduces Welcome.md Tiptap 1ms destroy race)
    for (const initMode of ['live', 'read']) {
      await page.goto(`${BASE}/tests/note-live-read-parity.html?mode=${initMode}&nonCanonical=1`);
      await page.locator('.nw-prosemirror h2').waitFor({ state: 'visible', timeout: 5000 });
      await page.waitForTimeout(120);
      assert.equal(await page.locator('.nw-prosemirror').count(), 1, `lazy Suspense mount in ${initMode} mode must render ProseMirror`);
    }

    // Regression for pendingFindRef: switching Source -> Live and issuing setFindQuery in a single rAF
    // (before immediatelyRender: false finishes mounting ProseMirror) must replay highlights and onFindStateChange.
    await page.goto(`${BASE}/tests/note-live-read-parity.html?mode=source`);
    await page.locator('.cm-editor').waitFor({ state: 'visible', timeout: 5000 });
    await page.evaluate(() => {
      window.setFixtureMode('live');
      window.requestAnimationFrame(() => {
        window.setFixtureFind('mp-as');
      });
    });
    await page.locator('.nw-prosemirror .nw-find-hit, .nw-prosemirror .nw-find-active').first().waitFor({ state: 'visible', timeout: 5000 });
    const delayedFindState = await page.evaluate(() => window.getFixtureFindState());
    assert.ok(delayedFindState.total >= 2, `delayed setFindQuery after Source -> Live must report >= 2 hits, got ${JSON.stringify(delayedFindState)}`);

    assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
    console.log('NOTE_LIVE_READ_PARITY_PASS');
  } finally {
    await browser.close();
  }
} finally {
  try {
    if (process.platform === 'win32' && vite.pid) {
      execFileSync('taskkill', ['/PID', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
    } else {
      vite.kill('SIGTERM');
    }
  } catch {
    /* ignore */
  }
}
