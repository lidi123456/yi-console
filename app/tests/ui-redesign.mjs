// Playwright E2E regression & real-rendered screenshot capture for the UI redesign.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import { chromium } from 'playwright';

await fs.mkdir('out', { recursive: true });
const PORT = 4192;
const APP_DIR = process.env.APP_DIR ?? 'D:\\agent-build\\yi-console-ui-redesign\\app';
const BASE = `http://127.0.0.1:${PORT}/tests/ui-redesign.html`;
const DL_DIR = process.env.USERPROFILE ? path.join(process.env.USERPROFILE, 'Downloads') : null;

const vite = spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], {
  cwd: APP_DIR,
  stdio: 'ignore',
});

async function waitServer(url, timeoutMs = 45000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      if ((await fetch(url)).ok) return;
    } catch {
      /* wait */
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  throw new Error(`Vite did not start on ${url}`);
}

async function shot(page, name) {
  await page.waitForTimeout(350);
  const f = `out/${name}.png`;
  await page.screenshot({ path: f });
  if (DL_DIR) await fs.copyFile(f, path.join(DL_DIR, `${name}.png`));
  console.log('SHOT:', name);
}

const errors = [];
try {
  await waitServer(BASE);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    // 1. Desktop Light: New Session Opening Workspace
    const deskCtx = await browser.newContext({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 2, locale: 'zh-CN' });
    const page = await deskCtx.newPage();
    page.on('pageerror', (e) => errors.push(`pageerror: ${e}`));
    page.on('console', (m) => {
      if (m.type() === 'error') errors.push(`console.error: ${m.text()}`);
    });

    await page.goto(`${BASE}?view=new&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ns-stats-card');
    await page.waitForSelector('.hm-grid');
    await page.waitForSelector('.ns-chips');
    await page.waitForSelector('.ns-composer textarea');
    // Assert heatmap/stats card sits ABOVE composer, sidebar circular badges, and zero horizontal overflow
    const statsBox = await page.locator('.ns-stats-card').boundingBox();
    const compBox = await page.locator('.ns-composer').boundingBox();
    assert.ok(statsBox && compBox && statsBox.y + statsBox.height <= compBox.y + 2, 'New Session stats/heatmap must sit above composer');
    const rowPillBox = await page.locator('.session-row .pill').first().boundingBox();
    assert.ok(rowPillBox && Math.abs(rowPillBox.width - rowPillBox.height) <= 2, `Session row single-digit pill should be circular, got ${rowPillBox?.width}x${rowPillBox?.height}`);
    const ovfNew = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth);
    assert.equal(ovfNew, true, 'no horizontal overflow on desktop new session');
    // Focus composer so Cobalt focus halo renders crisply
    await page.locator('.ns-composer textarea').focus();
    await shot(page, 'REAL-01-new-session-light');

    // 2. Desktop Dark: 4-Column Vertical Overview Board
    await page.goto(`${BASE}?view=home&theme=dark&lang=zh`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ov-board');
    await page.waitForSelector('.ov-col-run');
    await page.waitForSelector('.ov-week');
    await page.waitForTimeout(350);
    // Verify flattened non-attn columns, amber allow CTA, and zero horizontal overflow
    const runColBg = await page.locator('.ov-col-run').evaluate((el) => getComputedStyle(el).backgroundColor);
    assert.equal(runColBg, 'rgba(0, 0, 0, 0)', 'Running column should be flattened without heavy box bg');
    assert.ok((await page.locator('.ov-col-attn .ov-allow-btn').count()) >= 1, 'Approval card should use amber allow CTA');
    const actsWrap = await page.locator('.ov-col-attn .ov-acts').first().evaluate((el) => getComputedStyle(el).flexWrap);
    assert.equal(actsWrap, 'wrap', 'Overview card action rows must wrap on narrow 4-column widths');
    const ovfHome = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth);
    assert.equal(ovfHome, true, 'no horizontal overflow on desktop overview');
    await shot(page, 'REAL-02-overview-dark');

    // 3. Desktop Dark: Active Chat + Split File/Diff Panel
    await page.goto(`${BASE}?view=chat&theme=dark&lang=zh&split=1`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.chat.modern');
    await page.waitForSelector('.file-panel');
    // Open Changes tab ("改动" in zh, "Changes" in en) and click tokens.css to render real unified diff
    const changesTab = page.locator('.file-panel button', { hasText: /改动|变更|Changes/ }).first();
    if (await changesTab.count()) {
      await changesTab.click();
      await page.waitForTimeout(350);
      const tokensRow = page.locator('.file-panel .wp-row', { hasText: 'tokens.css' }).first();
      if (await tokensRow.count()) {
        await tokensRow.click();
        await page.waitForTimeout(500);
      }
    }
    // Expand ActGroup to show tool trace clearly
    const agHead = page.locator('.act-group .ag-head').first();
    if (await agHead.count()) {
      await agHead.click();
      await page.waitForTimeout(200);
    }
    // Focus composer
    await page.locator('.composer textarea').first().focus();
    // Verify prose fills the full chat column width without premature wrapping
    const proseMaxW = await page.locator('.chat.modern .msg-assistant .md > p').first().evaluate((el) => getComputedStyle(el).maxWidth);
    assert.equal(proseMaxW, 'none', `expected unconstrained prose maxWidth, got ${proseMaxW}`);
    await shot(page, 'REAL-03-chat-diff-dark');

    // 4. Desktop Light: Settings Space -> Appearance
    await page.goto(`${BASE}?view=settings&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ss-themes');
    await shot(page, 'REAL-04-settings-appearance-light');
    await deskCtx.close();

    // 5. Mobile Light (390x844): New Session
    const mobCtx = await browser.newContext({
      viewport: { width: 390, height: 844 },
      deviceScaleFactor: 2,
      hasTouch: true,
      isMobile: true,
      locale: 'zh-CN',
    });
    const mpage = await mobCtx.newPage();
    mpage.on('pageerror', (e) => errors.push(`mobile pageerror: ${e}`));
    mpage.on('console', (m) => {
      if (m.type() === 'error') errors.push(`mobile console.error: ${m.text()}`);
    });

    await mpage.goto(`${BASE}?view=new&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await mpage.waitForSelector('.ns-chips');
    await mpage.waitForSelector('.ns-composer textarea');
    const ovfMobNew = await mpage.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth);
    assert.equal(ovfMobNew, true, 'no horizontal overflow on 390x844 mobile new session');
    await shot(mpage, 'REAL-05-mobile-new-session-light');

    // 6. Mobile Dark (390x844): Vertical Overview Board Tabs + Mobile Session Header Safe-Area Check
    await mpage.goto(`${BASE}?view=home&theme=dark&lang=zh`, { waitUntil: 'networkidle' });
    await mpage.waitForSelector('.ov-tabs');
    const ovfMobHome = await mpage.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth);
    assert.equal(ovfMobHome, true, 'no horizontal overflow on 390x844 mobile overview');
    await shot(mpage, 'REAL-06-mobile-overview-dark');

    await mpage.goto(`${BASE}?view=chat&theme=dark&lang=zh`, { waitUntil: 'networkidle' });
    await mpage.waitForSelector('.session-head');
    const mobHeadPadLeft = await mpage.locator('.session-head').evaluate((el) => getComputedStyle(el).paddingLeft);
    assert.equal(mobHeadPadLeft, '10px', 'Mobile .session-head must keep mobile.css 10px side padding & safe-area-inset-top');
    await mobCtx.close();

    assert.deepEqual(errors, [], `Unexpected console/page errors: ${errors.join('\n')}`);
    console.log('PASS: ui-redesign E2E & visual capture complete.');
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
