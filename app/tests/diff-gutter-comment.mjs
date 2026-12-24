// Run with windows-remote pw-run.sh while Vite serves the app on port 1431 (or passed via TEST_URL).
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';

await fs.mkdir('out', { recursive: true });
const baseUrl = process.env.TEST_URL || 'http://127.0.0.1:1431/tests/diff-gutter-comment.html';
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const errors = [];

try {
  // 1. Light unified mode (narrow 520px viewport matching real split diff panel width)
  const page = await browser.newPage({ viewport: { width: 520, height: 660 }, deviceScaleFactor: 2 });
  page.on('pageerror', (e) => errors.push(e.message));
  await page.goto(`${baseUrl}?theme=light&layout=unified&lang=en`, { waitUntil: 'networkidle' });

  await page.locator('.cm-comment-gutter').first().waitFor();
  await page.locator('.cm-changedLine').first().waitFor();

  // Hover directly on an added diff line: assert ZERO floating .wp-hunk-bar and "+" stays strictly inside left gutter
  const addedLine = page.locator('.cm-changedLine').first();
  const addedBox = await addedLine.boundingBox();
  assert.ok(addedBox, 'expected added diff line bounding box');
  await page.mouse.move(addedBox.x + 80, addedBox.y + addedBox.height / 2);

  const plusBtn = page.locator('.wp-gutter-plus');
  await plusBtn.waitFor();

  const geom = await page.evaluate(() => {
    const hunkBars = document.querySelectorAll('.wp-hunk-bar').length;
    const plus = document.querySelector('.wp-gutter-plus').getBoundingClientRect();
    const gutter = document.querySelector('.cm-comment-gutter').getBoundingClientRect();
    const content = document.querySelector('.cm-content').getBoundingClientRect();
    return { hunkBars, plus, gutter, content };
  });
  assert.equal(geom.hunkBars, 0, 'must never render floating .wp-hunk-bar inside diff area');
  assert.ok(geom.plus.x >= geom.gutter.x - 1, `gutter + x=${geom.plus.x} must sit inside gutter x=${geom.gutter.x}`);
  assert.ok(
    geom.plus.x + geom.plus.width <= geom.gutter.x + geom.gutter.width + 1,
    `gutter + right edge (${geom.plus.x + geom.plus.width}) must stay inside gutter (${geom.gutter.x + geom.gutter.width})`,
  );
  assert.ok(
    geom.plus.x + geom.plus.width <= geom.content.x,
    `gutter + right edge (${geom.plus.x + geom.plus.width}) must never overlap code content (${geom.content.x})`,
  );
  await page.screenshot({ path: 'out/01-light-unified-gutter-hover.png' });

  // Verify drag-selecting text on the diff line works cleanly with zero obstruction
  await page.mouse.move(addedBox.x + 24, addedBox.y + addedBox.height / 2);
  await page.mouse.down();
  await page.mouse.move(addedBox.x + 170, addedBox.y + addedBox.height / 2, { steps: 6 });
  await page.mouse.up();
  const selectedText = await page.evaluate(() => window.getSelection()?.toString() ?? '');
  assert.ok(selectedText.length > 0, `expected unobstructed text selection on diff line, got "${selectedText}"`);

  // Clear selection, hover line 9 again, click gutter "+" -> opens in-flow inline composer below line 9
  await page.mouse.click(addedBox.x + 10, addedBox.y + addedBox.height / 2);
  await page.mouse.move(addedBox.x + 80, addedBox.y + addedBox.height / 2);
  await plusBtn.waitFor();
  await plusBtn.click();

  const composer = page.locator('.wp-inline-composer');
  await composer.waitFor();
  const composerGeom = await page.evaluate(() => {
    const line = document.querySelector('.cm-changedLine').getBoundingClientRect();
    const comp = document.querySelector('.wp-inline-composer').getBoundingClientRect();
    const inSlot = !!document.querySelector('.cm-comment-composer-slot .wp-inline-composer');
    const rangeCount = document.querySelectorAll('.cm-gutter-range-line').length;
    return { lineBottom: line.bottom, compTop: comp.top, inSlot, rangeCount };
  });
  assert.equal(composerGeom.inSlot, true, 'inline composer must mount inside CM6 block widget slot');
  assert.ok(
    composerGeom.compTop >= composerGeom.lineBottom - 2,
    `in-flow composer (top=${composerGeom.compTop}) must sit below commented line (bottom=${composerGeom.lineBottom})`,
  );
  assert.equal(composerGeom.rangeCount, 1, 'target line should have range highlight');
  await page.screenshot({ path: 'out/02-light-unified-inline-composer.png' });

  // Submit review comment via Ctrl+Enter -> renders persistent inline review card and closes composer
  await page.locator('.wp-comment-input').fill('Use pointer capture cleanly here');
  await page.keyboard.press('Control+Enter');
  await page.locator('[data-testid="saved-c-1"]').waitFor();
  assert.equal(await composer.count(), 0, 'composer must close after submitting');
  assert.equal(await page.locator('[data-testid="comment-count"]').textContent(), '1');

  // Multi-line drag from gutter "+" across lines 18..20 -> opens composer anchored to L18-20 and tests "Add to chat"
  const lines = page.locator('.cm-line');
  const line18Box = await lines.nth(17).boundingBox();
  const line20Box = await lines.nth(19).boundingBox();
  assert.ok(line18Box && line20Box, 'expected lines 18 and 20');
  await page.mouse.move(line18Box.x + 60, line18Box.y + line18Box.height / 2);
  await plusBtn.waitFor();
  const plus18Box = await plusBtn.boundingBox();
  assert.ok(plus18Box);
  await page.mouse.move(plus18Box.x + plus18Box.width / 2, plus18Box.y + plus18Box.height / 2);
  await page.mouse.down();
  await page.mouse.move(plus18Box.x + plus18Box.width / 2, line20Box.y + line20Box.height / 2, { steps: 6 });
  await page.mouse.up();
  await composer.waitFor();
  const locText = await page.locator('.wp-comment-loc').textContent();
  assert.ok(locText?.includes('18-20'), `expected multi-line range 18-20 in composer header, got "${locText}"`);
  await page.locator('.wp-comment-foot-left button').click();
  assert.equal(await composer.count(), 0, 'composer must close after Add to chat');
  assert.equal(await page.locator('[data-testid="context-count"]').textContent(), '1');

  // Regression (ri-0): EOF deleted chunk (ch.fromB === docB.length + 1) must match both gutter "+" and right-click hunk menu!
  const eofDelLine = page.locator('.cm-deletedChunk .cm-deletedLine', { hasText: 'deleted-at-eof' });
  await eofDelLine.scrollIntoViewIfNeeded();
  await eofDelLine.waitFor();
  const eofDelBox = await eofDelLine.boundingBox();
  assert.ok(eofDelBox, 'expected EOF deleted chunk line box');
  await page.mouse.move(eofDelBox.x + 60, eofDelBox.y + eofDelBox.height / 2);
  await plusBtn.waitFor();
  const eofPlusGeom = await page.evaluate(() => {
    const plus = document.querySelector('.wp-gutter-plus').getBoundingClientRect();
    const content = document.querySelector('.cm-content').getBoundingClientRect();
    return { plusRight: plus.x + plus.width, contentX: content.x };
  });
  assert.ok(eofPlusGeom.plusRight <= eofPlusGeom.contentX, 'EOF deleted-chunk gutter + must not overlap code');

  // Right-click EOF deleted chunk -> verify full hunk menu appears and copies the EOF deleted hunk!
  await page.mouse.click(eofDelBox.x + 60, eofDelBox.y + eofDelBox.height / 2, { button: 'right' });
  const copyHunkItem = page.locator('.ctx-menu button', { hasText: 'Copy this diff hunk' });
  await copyHunkItem.waitFor();
  await page.locator('.ctx-menu button', { hasText: 'Comment on this diff hunk' }).waitFor();
  await page.locator('.ctx-menu button', { hasText: 'Add this diff hunk to chat' }).waitFor();
  await page.waitForTimeout(160);
  await page.screenshot({ path: 'out/03-light-hunk-context-menu.png' });
  await copyHunkItem.click();
  assert.equal(await page.locator('[data-testid="copied-count"]').textContent(), '1');
  const lastCopied = await page.locator('[data-testid="last-copied"]').textContent();
  assert.ok(lastCopied?.includes('deleted-at-eof'), `expected copied EOF hunk to include deleted-at-eof, got "${lastCopied}"`);

  // 2. Dark split mode: verify left-gutter "+" on BOTH panes, sideAFilename on left pane (ri-3),
  //    and clearing left-pane draft when switching split -> unified (ri-2)
  const darkPage = await browser.newPage({ viewport: { width: 1080, height: 640 }, deviceScaleFactor: 2 });
  darkPage.on('pageerror', (e) => errors.push(e.message));
  await darkPage.goto(`${baseUrl}?theme=dark&layout=split&lang=en`, { waitUntil: 'networkidle' });
  await darkPage.locator('.cm-merge-a .cm-comment-gutter').waitFor();
  await darkPage.locator('.cm-merge-b .cm-comment-gutter').waitFor();

  const paneBLine = darkPage.locator('.cm-merge-b .cm-changedLine').first();
  const paneBBox = await paneBLine.boundingBox();
  assert.ok(paneBBox);
  await darkPage.mouse.move(paneBBox.x + 60, paneBBox.y + paneBBox.height / 2);
  await darkPage.locator('.wp-gutter-plus[data-side="b"]').waitFor();
  const splitGeom = await darkPage.evaluate(() => {
    const plus = document.querySelector('.wp-gutter-plus').getBoundingClientRect();
    const contentB = document.querySelector('.cm-merge-b .cm-content').getBoundingClientRect();
    return { plusRight: plus.x + plus.width, contentBX: contentB.x };
  });
  assert.ok(
    splitGeom.plusRight <= splitGeom.contentBX,
    `split pane B gutter + (${splitGeom.plusRight}) must not overlap pane B code (${splitGeom.contentBX})`,
  );
  await darkPage.screenshot({ path: 'out/04-dark-split-gutter-hover.png' });

  // Open inline composer on split LEFT pane ('a') -> header must display sideAFilename ("OldNotesView.tsx")
  const paneALine = darkPage.locator('.cm-merge-a .cm-changedLine').first();
  const paneABox = await paneALine.boundingBox();
  assert.ok(paneABox);
  await darkPage.mouse.move(paneABox.x + 60, paneABox.y + paneABox.height / 2);
  const plusA = darkPage.locator('.wp-gutter-plus[data-side="a"]');
  await plusA.waitFor();
  await plusA.click();
  await darkPage.locator('.cm-merge-a .wp-inline-composer').waitFor();
  const leftLoc = await darkPage.locator('.cm-merge-a .wp-comment-loc').textContent();
  assert.ok(leftLoc?.startsWith('OldNotesView.tsx:'), `expected sideAFilename in left composer, got "${leftLoc}"`);

  // Switch split -> unified while side === 'a' draft is open -> draft must clear cleanly instead of mis-anchoring onto docB
  await darkPage.locator('#btn-layout').click();
  await darkPage.waitForTimeout(80);
  assert.equal(await darkPage.locator('.wp-inline-composer').count(), 0, 'side=a draft must clear when switching to unified');
  assert.equal(await darkPage.locator('.cm-gutter-range-line').count(), 0, 'side=a range highlight must clear in unified');

  // 3. Long-file regression (ri-1 & ri-2):
  //    (a) Scrolling an open composer out of CM6's viewport buffer and scrolling back must NOT jump scrollTop or steal focus
  //    (b) Toggling collapse when composer is anchored on an unchanged line must clear the collapsed draft cleanly
  const longPage = await browser.newPage({ viewport: { width: 760, height: 520 }, deviceScaleFactor: 2 });
  longPage.on('pageerror', (e) => errors.push(e.message));
  await longPage.goto(`${baseUrl}?theme=light&layout=unified&lang=en&mode=long`, { waitUntil: 'networkidle' });
  await longPage.locator('.cm-changedLine').first().waitFor();

  const firstChanged = longPage.locator('.cm-changedLine').first();
  const fcBox = await firstChanged.boundingBox();
  assert.ok(fcBox);
  await longPage.mouse.move(fcBox.x + 60, fcBox.y + fcBox.height / 2);
  await longPage.locator('.wp-gutter-plus').waitFor();
  await longPage.locator('.wp-gutter-plus').click();
  await longPage.locator('.wp-inline-composer').waitFor();

  // Scroll far down until CM6 virtualizes the composer widget out of DOM
  await longPage.evaluate(() => {
    const sc = document.querySelector('.cm-scroller');
    sc.scrollTop = sc.scrollHeight;
  });
  await longPage.waitForFunction(() => document.querySelectorAll('.wp-inline-composer').length === 0);

  // Focus a code line near the bottom
  const bottomLine = longPage.locator('.cm-line', { hasText: 'unchangedPad_150' });
  await bottomLine.waitFor();
  const blBox = await bottomLine.boundingBox();
  assert.ok(blBox);
  await longPage.mouse.click(blBox.x + 40, blBox.y + blBox.height / 2);

  // Slowly scroll upward until the composer remounts in CM6's offscreen buffer, and verify NO scroll jump or focus steal!
  let remounted = false;
  let scrollBeforeRemount = 0;
  for (let step = 0; step < 30; step++) {
    scrollBeforeRemount = await longPage.evaluate(() => {
      const sc = document.querySelector('.cm-scroller');
      sc.scrollTop = Math.max(0, sc.scrollTop - 140);
      return sc.scrollTop;
    });
    await longPage.waitForTimeout(40);
    if ((await longPage.locator('.wp-inline-composer').count()) > 0) {
      remounted = true;
      break;
    }
  }
  assert.equal(remounted, true, 'expected composer to remount as user scrolled back toward top');
  await longPage.waitForTimeout(80);
  const afterRemount = await longPage.evaluate(() => ({
    scrollTop: document.querySelector('.cm-scroller').scrollTop,
    activeIsTextarea: document.activeElement?.classList?.contains('wp-comment-input') ?? false,
  }));
  assert.equal(afterRemount.activeIsTextarea, false, 'CM6 virtualization remount must NOT steal focus into composer textarea');
  assert.ok(
    Math.abs(afterRemount.scrollTop - scrollBeforeRemount) < 40,
    `CM6 virtualization remount must NOT yank scrollTop (${scrollBeforeRemount} -> ${afterRemount.scrollTop})`,
  );

  // Close composer, scroll to unchanged line (unchangedPad_60), open composer there, then enable collapse -> must clear cleanly!
  await longPage.evaluate(() => {
    const sc = document.querySelector('.cm-scroller');
    sc.scrollTop = 1400;
  });
  const pad60 = longPage.locator('.cm-line', { hasText: 'unchangedPad_60' });
  await pad60.scrollIntoViewIfNeeded();
  await pad60.waitFor();
  const pad60Box = await pad60.boundingBox();
  assert.ok(pad60Box);
  await longPage.mouse.move(pad60Box.x + 40, pad60Box.y + pad60Box.height / 2);
  await longPage.locator('.wp-gutter-plus').waitFor();
  await longPage.locator('.wp-gutter-plus').click();
  await longPage.locator('.wp-inline-composer').waitFor();
  await longPage.locator('#btn-collapse').click();
  await longPage.locator('.cm-collapsedLines').first().waitFor();
  assert.equal(
    await longPage.locator('.wp-inline-composer').count(),
    0,
    'composer anchored on a now-collapsed unchanged line must clear cleanly',
  );

  await longPage.close();
  await darkPage.close();
  await page.close();
  assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
  console.log('diff-gutter-comment E2E passed (including ri-0..ri-3 regressions)!');
} finally {
  await browser.close();
}
