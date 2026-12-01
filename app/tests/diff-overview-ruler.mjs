// Run with windows-remote pw-run.sh while Vite serves the app on port 1431 (or passed via TEST_URL).
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';

await fs.mkdir('out', { recursive: true });
const baseUrl = process.env.TEST_URL || 'http://127.0.0.1:1431/tests/diff-overview-ruler.html';
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const errors = [];

async function getScrollTop(page, index = 0) {
  return page.evaluate((idx) => {
    const scrollers = document.querySelectorAll('.cm-scroller');
    return scrollers[idx]?.scrollTop ?? 0;
  }, index);
}

try {
  // 1. Dark unified mode: layout, dimensions, click-to-jump, stepping, review jump, drag scrub, split sash alignment, collapse, edge modes
  const page = await browser.newPage({ viewport: { width: 1120, height: 680 }, deviceScaleFactor: 2 });
  page.on('pageerror', (e) => errors.push(e.message));
  await page.goto(`${baseUrl}?theme=dark&layout=unified`, { waitUntil: 'networkidle' });

  const ruler = page.locator('.wp-diff-ruler');
  await ruler.waitFor();
  await page.locator('.wp-diff-ruler-hit').first().waitFor();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '1 / 5');

  // Verify ruler position, 14px+1px width, and square flat geometry
  const geom = await page.evaluate(() => {
    const r = document.querySelector('.wp-diff-ruler');
    const g = document.querySelector('.cm-gutters');
    const del = document.querySelector('.wp-diff-ruler-del');
    const add = document.querySelector('.wp-diff-ruler-add');
    const vp = document.querySelector('.wp-diff-ruler-viewport');
    const rb = r.getBoundingClientRect();
    const gb = g.getBoundingClientRect();
    return {
      rulerX: rb.x,
      rulerW: rb.width,
      gutterX: gb.x,
      delRadius: getComputedStyle(del).borderRadius,
      delW: del.getBoundingClientRect().width,
      addLeft: parseFloat(getComputedStyle(add).left),
      addW: add.getBoundingClientRect().width,
      vpRadius: getComputedStyle(vp).borderRadius,
      hitCount: document.querySelectorAll('.wp-diff-ruler-hit').length,
      revCount: document.querySelectorAll('.wp-diff-ruler-rev').length,
    };
  });
  assert.equal(Math.round(geom.rulerW), 15, `expected 15px total ruler width (14px track + 1px border), got ${geom.rulerW}`);
  assert.ok(geom.rulerX + geom.rulerW <= geom.gutterX + 1, 'ruler must sit to the left of the gutter');
  assert.equal(geom.delRadius, '0px', 'diff marks must have square VS Code corners');
  assert.equal(geom.vpRadius, '0px', 'viewport slider must have square VS Code corners');
  assert.equal(Math.round(geom.delW), 7, 'deletion lane must be 7px');
  assert.equal(Math.round(geom.addLeft), 7, 'addition lane must start at 7px');
  assert.equal(Math.round(geom.addW), 7, 'addition lane must be 7px');
  assert.equal(geom.hitCount, 5, 'expected 5 diff chunks');
  assert.equal(geom.revCount, 2, 'expected 2 AI review ticks');

  // Click hunk #2 so screenshot shows a modified (red+green) hunk + review marker + viewport slider clearly
  await page.locator('.wp-diff-ruler-hit[data-chunk-index="1"]').click();
  await page.waitForFunction(() => {
    const cnt = document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim();
    const st = document.querySelector('.cm-scroller')?.scrollTop ?? 0;
    return cnt === '2 / 5' && st > 500;
  });
  await page.screenshot({ path: 'out/01-dark-unified.png' });

  // Click hunk #4 -> jumps down and updates counter to 4 / 5
  const topAt2 = await getScrollTop(page);
  await page.locator('.wp-diff-ruler-hit[data-chunk-index="3"]').click();
  await page.waitForFunction((prevTop) => {
    const cnt = document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim();
    const st = document.querySelector('.cm-scroller')?.scrollTop ?? 0;
    return cnt === '4 / 5' && st > prevTop + 1000;
  }, topAt2);
  const topAt4 = await getScrollTop(page);
  assert.ok(topAt4 > topAt2 + 1000, `expected scrollTop jump down at chunk 4 (${topAt2} -> ${topAt4})`);

  // Click hunk #1 -> jumps back up to 1 / 5
  await page.locator('.wp-diff-ruler-hit[data-chunk-index="0"]').click();
  await page.waitForFunction(() => {
    const cnt = document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim();
    const st = document.querySelector('.cm-scroller')?.scrollTop ?? 9999;
    return cnt === '1 / 5' && st < 600;
  });
  const topAt1 = await getScrollTop(page);
  assert.ok(topAt1 < 600, `expected scrollTop near top at chunk 1, got ${topAt1}`);

  // Toolbar Next / Alt+F5 / Prev navigation
  await page.locator('#btn-next').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '2 / 5');
  await page.locator('.cm-content').first().click();
  await page.keyboard.press('Alt+F5');
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '3 / 5');
  await page.locator('#btn-prev').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '2 / 5');

  // Click review tick -> focuses review id and line
  const revBox = await page.locator('.wp-diff-ruler-rev[data-review-id="rev-2"]').boundingBox();
  await page.mouse.click(revBox.x + revBox.width / 2, revBox.y + revBox.height / 2);
  await page.waitForFunction(() => document.querySelector('[data-testid="focused-review"]')?.textContent?.trim() === 'rev-2@300');

  // Drag scrub from near top of ruler down toward bottom
  const rBox = await ruler.boundingBox();
  const scrollBeforeScrub = await getScrollTop(page);
  await page.mouse.move(rBox.x + rBox.width / 2, rBox.y + 40);
  await page.mouse.down();
  await page.mouse.move(rBox.x + rBox.width / 2, rBox.y + rBox.height - 60, { steps: 10 });
  await page.mouse.up();
  await page.waitForTimeout(80);
  const scrollAfterScrub = await getScrollTop(page);
  assert.notEqual(Math.round(scrollAfterScrub), Math.round(scrollBeforeScrub), 'scrubbing ruler must change scrollTop');
  assert.ok(scrollAfterScrub > 1500, `expected scrubbing near bottom to move scrollTop far down, got ${scrollAfterScrub}`);

  // Regression (ri-0 & ri-4): switching to another file with identical chunk count (1 / 5) must preserve counter,
  // and boundary review ticks at line 1 / last line must stay unclipped inside the ruler track.
  await page.locator('#mode-normal-alt').click();
  await page.locator('.wp-diff-ruler-rev[data-review-id="rev-top"]').waitFor();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '1 / 5');
  const boundaryCheck = await page.evaluate(() => {
    const rb = document.querySelector('.wp-diff-ruler').getBoundingClientRect();
    const topRev = document.querySelector('.wp-diff-ruler-rev[data-review-id="rev-top"]').getBoundingClientRect();
    const botRev = document.querySelector('.wp-diff-ruler-rev[data-review-id="rev-bot"]').getBoundingClientRect();
    return {
      rTop: rb.top,
      rBot: rb.bottom,
      topY: topRev.top,
      topBot: topRev.bottom,
      botY: botRev.top,
      botBot: botRev.bottom,
    };
  });
  assert.ok(boundaryCheck.topY >= boundaryCheck.rTop - 0.5, `top review tick must not be clipped above ruler: ${JSON.stringify(boundaryCheck)}`);
  assert.ok(boundaryCheck.botBot <= boundaryCheck.rBot + 0.5, `bottom review tick must not be clipped below ruler: ${JSON.stringify(boundaryCheck)}`);
  await page.locator('#mode-normal').click();
  await page.locator('.wp-diff-ruler-rev[data-review-id="rev-1"]').waitFor();
  await page.waitForTimeout(100);
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '1 / 5');

  // Regression (ri-1): Ctrl+F select.search jumping to a match inside hunk #4 must still sync the ruler & counter.
  await page.locator('.cm-content').first().click();
  await page.keyboard.press('Control+f');
  const searchInput = page.locator('.ed-find input[name="search"]');
  await searchInput.waitFor();
  await searchInput.fill('capped');
  await page.waitForFunction(() => document.querySelector('.ed-count')?.textContent?.trim() === '1 / 2');
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '4 / 5');
  await searchInput.press('Escape');
  await page.locator('.ed-find').waitFor({ state: 'hidden' });

  // Switch to Split view: single ruler on left, sash accurately centered in .wp-merge-stage, synced scroll
  await page.locator('#btn-layout').click();
  await page.locator('.wp-merge-split .wp-merge-sash').waitFor();
  assert.equal(await page.locator('.wp-diff-ruler').count(), 1, 'split view must keep a single left ruler');
  const splitCheck = await page.evaluate(() => {
    const stage = document.querySelector('.wp-merge-stage').getBoundingClientRect();
    const sash = document.querySelector('.wp-merge-sash').getBoundingClientRect();
    const sashCenterRel = sash.x + sash.width / 2 - stage.x;
    return { stageW: stage.width, sashCenterRel, half: stage.width / 2 };
  });
  assert.ok(
    Math.abs(splitCheck.sashCenterRel - splitCheck.half) <= 2,
    `split sash must stay centered in stage without 15px drift: center=${splitCheck.sashCenterRel}, half=${splitCheck.half}`,
  );
  await page.locator('.wp-diff-ruler-hit[data-chunk-index="3"]').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '4 / 5');
  await page.waitForTimeout(80);
  const splitScrollA = await getScrollTop(page, 0);
  const splitScrollB = await getScrollTop(page, 1);
  assert.ok(splitScrollA > 1000 && Math.abs(splitScrollA - splitScrollB) <= 2, `split panes must sync scroll: A=${splitScrollA}, B=${splitScrollB}`);
  await page.screenshot({ path: 'out/03-dark-split.png' });

  // Switch back to unified and enable collapse unchanged regions
  await page.locator('#btn-layout').click();
  await page.locator('#btn-collapse').click();
  await page.locator('.cm-collapsedLines').first().waitFor();
  await page.locator('.wp-diff-ruler-hit[data-chunk-index="4"]').click();
  await page.waitForFunction(() => {
    const cnt = document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim();
    const sc = document.querySelector('.cm-scroller');
    if (!sc) return false;
    const maxScroll = Math.max(0, sc.scrollHeight - sc.clientHeight);
    return cnt === '5 / 5' && (maxScroll <= 10 || sc.scrollTop >= Math.min(200, maxScroll * 0.6));
  });
  await page.screenshot({ path: 'out/04-dark-collapsed.png' });

  // Edge modes: same -> hidden; new-file -> hidden (and prev/next does not flash counter); new-file-review -> ruler shown with reviews only
  await page.locator('#mode-same').click();
  await ruler.waitFor({ state: 'hidden' });
  await page.locator('#mode-new-file').click();
  await ruler.waitFor({ state: 'hidden' });
  await page.locator('#btn-next').click();
  await page.locator('#btn-prev').click();
  await page.waitForTimeout(80);
  assert.equal(await page.locator('[data-testid="diff-counter"]').count(), 0, 'whole-file addition must not display diff counter on prev/next');
  await page.locator('#mode-new-file-review').click();
  await ruler.waitFor({ state: 'visible' });
  assert.equal(await page.locator('.wp-diff-ruler-hit').count(), 0, 'whole-file addition must hide diff bars');
  assert.equal(await page.locator('.wp-diff-ruler-rev').count(), 2, 'whole-file addition with reviews must still show review ticks');

  // Regression (ri1-0): resetting lastEmittedStatsRef to null must still emit (-1, 0) when docKey changes to identical text or enters emptyReadOnly.
  await page.locator('#mode-normal').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '1 / 5');
  await page.evaluate(() => window.__setFixtureRevSame(false));
  await page.waitForFunction(() => !document.querySelector('[data-testid="diff-counter"]'));

  await page.evaluate(() => window.__clearFixtureOverride());
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '1 / 5');
  await page.evaluate(() => window.__setFixtureRevSame(true));
  await page.locator('.pd-empty').waitFor({ state: 'visible' });
  await page.waitForFunction(() => !document.querySelector('[data-testid="diff-counter"]'));

  // Regression (ri1-1): window blur during drag must clear scrubbing lock, and orphaned mouse drag must self-heal on next mousedown.
  await page.evaluate(() => window.__clearFixtureOverride());
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '1 / 5');
  const rBox2 = await ruler.boundingBox();
  await page.mouse.move(rBox2.x + rBox2.width / 2, rBox2.y + 40);
  await page.mouse.down();
  await page.mouse.move(rBox2.x + rBox2.width / 2, rBox2.y + 120, { steps: 4 });
  assert.ok(await ruler.evaluate((el) => el.classList.contains('scrubbing')), 'ruler must enter scrubbing state on drag');
  await page.evaluate(() => window.dispatchEvent(new Event('blur')));
  assert.ok(!(await ruler.evaluate((el) => el.classList.contains('scrubbing'))), 'window blur must cancel active ruler drag');
  await page.mouse.up();
  await page.locator('.wp-diff-ruler-hit[data-chunk-index="2"]').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '3 / 5');

  await ruler.evaluate((el) => {
    const rect = el.getBoundingClientRect();
    el.dispatchEvent(
      new PointerEvent('pointerdown', {
        button: 0,
        pointerType: 'mouse',
        pointerId: 99,
        bubbles: true,
        clientX: rect.x + rect.width / 2,
        clientY: rect.y + 40,
      }),
    );
  });
  await page.locator('.wp-diff-ruler-hit[data-chunk-index="1"]').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim() === '2 / 5');

  // 2. Light mode screenshot
  const lightPage = await browser.newPage({ viewport: { width: 1120, height: 680 }, deviceScaleFactor: 2 });
  lightPage.on('pageerror', (e) => errors.push(e.message));
  await lightPage.goto(`${baseUrl}?theme=light&layout=unified`, { waitUntil: 'networkidle' });
  await lightPage.locator('.wp-diff-ruler-hit[data-chunk-index="1"]').click();
  await lightPage.waitForFunction(() => {
    const cnt = document.querySelector('[data-testid="diff-counter"]')?.textContent?.trim();
    const st = document.querySelector('.cm-scroller')?.scrollTop ?? 0;
    return cnt === '2 / 5' && st > 500;
  });
  await lightPage.screenshot({ path: 'out/02-light-unified.png' });

  assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
  console.log('PASS: all diff overview ruler assertions passed');
} finally {
  await browser.close();
}
