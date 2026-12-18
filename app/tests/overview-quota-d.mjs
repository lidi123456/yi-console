// Playwright E2E regression & visual verification for Overview vertical board & Quota D (New Session + QuotaDialog).
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import { chromium } from 'playwright';

const OUT_DIR = (process.env.OUT_DIR ?? 'out').trim();
await fs.mkdir(OUT_DIR, { recursive: true });
const PORT = Number((process.env.PORT || '').trim() || 4192);
const APP_DIR = (process.env.APP_DIR ?? 'D:\\agent-build\\yi-console-ov-quota-d\\app').trim();
const BASE = `http://127.0.0.1:${PORT}/tests/overview-quota-d.html`;
const DL_DIR =
  process.env.DL_DIR !== undefined
    ? process.env.DL_DIR.trim() || null
    : process.env.USERPROFILE
      ? path.join(process.env.USERPROFILE, 'Downloads', 'yi-ov-quota-d-e2e')
      : null;
if (DL_DIR) await fs.mkdir(DL_DIR, { recursive: true });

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

async function shot(page, name, opts = {}) {
  await page.waitForTimeout(250);
  const f = path.join(OUT_DIR, `${name}.png`);
  await page.screenshot({ path: f, ...opts });
  if (DL_DIR) await fs.copyFile(f, path.join(DL_DIR, `${name}.png`));
  console.error('shot:', name);
}

const errors = [];
try {
  await waitServer(BASE);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    // 1. Overview Option A (left Home Inbox + right non-duplicative triage strip & 2-col lower dashboard) Wide (1440x900, Light)
    const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    page.on('pageerror', (e) => errors.push(`pageerror: ${e}`));
    page.on('console', (m) => {
      if (m.type() === 'error') errors.push(`console.error: ${m.text()}`);
    });

    await page.goto(`${BASE}?page=home`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ov-triage-strip');
    await page.waitForSelector('.inbox-sec.is-busy .inbox-row');
    await page.waitForSelector('.ov-lower .ov-proj');
    await page.waitForSelector('.ov-lower .ov-week');
    assert.equal(await page.locator('.ov-board').count(), 0, 'Option A Overview must not duplicate the 4-column board');
    assert.equal(await page.locator('.inbox-quick-bar').count(), 0, 'Inbox quick bar stays hidden on Overview page');
    assert.equal(await page.locator('.inbox-sec.is-attn').count(), 0, 'Needs You inbox section must be absent when empty');
    const wideLowerCols = await page.evaluate(() => {
      const el = document.querySelector('.ov-lower');
      return el ? getComputedStyle(el).gridTemplateColumns.split(' ').length : 0;
    });
    assert.equal(wideLowerCols, 2, 'Wide desktop overview lower dashboard should render 2 columns');
    await shot(page, 'E2E-1-overview-d-wide-light');

    // Verify zero horizontal overflow on wide and narrow desktop resize
    const wideScrollOverflow = await page.evaluate(() => {
      const el = document.querySelector('.ov-page');
      return el ? el.scrollWidth - el.clientWidth : 0;
    });
    assert.ok(wideScrollOverflow <= 1, `Wide overview overflow: ${wideScrollOverflow}`);

    // 2. Shrink window to 1060px (main panel ~760px) — lower dashboard folds cleanly to 1 column without horizontal overflow
    await page.setViewportSize({ width: 1060, height: 900 });
    await page.waitForTimeout(250);
    const narrowOverflow = await page.evaluate(() => {
      const el = document.querySelector('.ov-page');
      return el ? el.scrollWidth - el.clientWidth : 0;
    });
    assert.ok(narrowOverflow <= 1, `Narrow overview overflow: ${narrowOverflow}`);
    const narrowLowerCols = await page.evaluate(() => {
      const el = document.querySelector('.ov-lower');
      return el ? getComputedStyle(el).gridTemplateColumns.split(' ').length : 0;
    });
    assert.equal(narrowLowerCols, 1, 'Overview lower dashboard should fold to 1 column at narrow desktop width');
    await shot(page, 'E2E-2-overview-d-narrow-light');

    // 3. Lower panels render Projects, Activity feed, and Usage stats simultaneously on wide desktop
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.waitForSelector('.ov-lower .ov-feed li');
    await page.waitForSelector('.ov-lower .ov-week');
    await shot(page, 'E2E-3-overview-d-usage-tab');

    // 4. Open QuotaDialog from Overview header -> verify Proposal D accordion, Escape stacking (ri-1), Expand all (ri-3)
    await page.locator('.ov-head button', { hasText: '额度' }).click();
    await page.waitForSelector('.modal.ov-quota .qd-list');
    await page.waitForTimeout(250);
    const agyWins = await page.locator('.modal.ov-quota .qd-tool', { hasText: 'Antigravity' }).locator('.quota-win-g').count();
    assert.equal(agyWins, 4, 'Antigravity should display all 4 windows in grid');
    const codexFirstAcc = await page.locator('.modal.ov-quota .qd-tool', { hasText: 'Codex' }).locator('.qd-acc-nm').first().textContent();
    assert.equal(codexFirstAcc?.trim(), 'bob@example.com', 'Active Codex account must sort first');
    const codexDupEmail = await page.locator('.modal.ov-quota .qd-tool', { hasText: 'Codex' }).locator('.qd-acc-email').count();
    assert.equal(codexDupEmail, 0, 'Duplicate email matching account label must be suppressed');
    // 5A contract: 4 configured tools are probed in the primary list while unconfigured Claude Code stays folded with 0 RPCs
    assert.equal(await page.locator('.modal.ov-quota .qd-tool').count(), 4, 'Primary list should show the 4 configured quota tools');
    const claudeRpcsInitial = await page.evaluate(
      () =>
        window.__RPC_LOG__.filter(
          (x) => (x.method === 'agents.quotas' || x.method === 'tools.quotas') && (x.params?.agent === 'claude' || x.params?.tool === 'claude'),
        ).length,
    );
    assert.equal(claudeRpcsInitial, 0, 'Unconfigured folded secondary tool (claude) must fire 0 RPCs before expansion');
    const otherToggle = page.locator('.modal.ov-quota .qd-other-toggle');
    assert.equal(await otherToggle.count(), 1, 'Secondary tools disclosure toggle should be visible');
    assert.match((await otherToggle.textContent()) ?? '', /1/, 'Secondary tools toggle should display count 1');
    assert.equal(await page.locator('.modal.ov-quota button', { hasText: '检查全部' }).count(), 1, 'Check all button should appear for hostActive multi-account tools');
    await shot(page, 'E2E-4-quota-dialog-d-light');

    // All 4 configured primary tools have quota windows so all 4 start open and toggle button reads "Collapse all"
    assert.equal(await page.locator('.modal.ov-quota .qd-tool.open').count(), 4, 'All 4 primary tools with quota should start open');
    assert.equal(await page.locator('.modal.ov-quota button', { hasText: '全部收起' }).count(), 1, 'Button should reflect all 4 revealed primary tools open');
    // Collapse all then Expand all operates strictly on the 4 revealed primary tools without probing folded claude
    await page.locator('.modal.ov-quota button', { hasText: '全部收起' }).click();
    await page.waitForTimeout(100);
    assert.equal(await page.locator('.modal.ov-quota .qd-tool.open').count(), 0, 'Collapse all should close all 4 revealed primary tools');
    await page.locator('.modal.ov-quota button', { hasText: '全部展开' }).click();
    await page.waitForTimeout(100);
    assert.equal(await page.locator('.modal.ov-quota .qd-tool.open').count(), 4, 'Expand all should open all 4 revealed primary tools');
    assert.equal(await page.locator('.modal.ov-quota button', { hasText: '全部收起' }).count(), 1, 'Button should flip back to Collapse all');
    const claudeRpcsAfterExpandPrimary = await page.evaluate(
      () =>
        window.__RPC_LOG__.filter(
          (x) => (x.method === 'agents.quotas' || x.method === 'tools.quotas') && (x.params?.agent === 'claude' || x.params?.tool === 'claude'),
        ).length,
    );
    assert.equal(claudeRpcsAfterExpandPrimary, 0, 'Expand all must not silently expand or probe folded secondary tools');

    // Expanding secondary disclosure probes claude on demand; API-key-only Claude Code renders collapsed by default
    await otherToggle.click();
    await page.waitForSelector('.modal.ov-quota .qd-tool:has-text("Claude Code")');
    await page.waitForTimeout(250);
    const claudeRpcsAfterReveal = await page.evaluate(
      () =>
        window.__RPC_LOG__.filter(
          (x) => (x.method === 'agents.quotas' || x.method === 'tools.quotas') && (x.params?.agent === 'claude' || x.params?.tool === 'claude'),
        ).length,
    );
    assert.ok(claudeRpcsAfterReveal >= 1, 'Expanding secondary tools must trigger claude quota RPC on demand');
    const claudeOpen = await page.locator('.modal.ov-quota .qd-tool', { hasText: 'Claude Code' }).evaluate((el) => el.classList.contains('open'));
    assert.equal(claudeOpen, false, 'API-key-only tool should start collapsed in QuotaDialog after reveal');

    // Now Expand all covers all 5 revealed tools and Collapse all closes all 5 on first click
    await page.locator('.modal.ov-quota button', { hasText: '全部展开' }).click();
    await page.waitForTimeout(100);
    assert.equal(await page.locator('.modal.ov-quota .qd-tool.open').count(), 5, 'Expand all should open all 5 tools once secondary section is expanded');
    await page.locator('.modal.ov-quota button', { hasText: '全部收起' }).click();
    await page.waitForTimeout(100);
    assert.equal(await page.locator('.modal.ov-quota .qd-tool.open').count(), 0, 'Collapse all should close all 5 tools on first click');

    // ri-1: Open AccountManagerModal from inside QuotaDialog -> Escape must close AccountManagerModal ONLY, keeping QuotaDialog open!
    await page.locator('.modal.ov-quota .qd-mng').first().click();
    await page.waitForSelector('.acc2');
    await page.keyboard.press('Escape');
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.acc2').count(), 0, 'First Escape must close top AccountManagerModal');
    assert.equal(await page.locator('.modal.ov-quota').count(), 1, 'First Escape must NOT close underlying QuotaDialog');

    // ri-2: Mobile viewport (390px) -> QuotaDialog fills full viewport width with zero right gap
    await page.setViewportSize({ width: 390, height: 844 });
    await page.waitForTimeout(150);
    const modalRect = await page.locator('.modal.ov-quota').boundingBox();
    assert.ok(modalRect && Math.abs(modalRect.width - 390) <= 2, `Mobile QuotaDialog should span full width, got ${modalRect?.width}`);
    await page.setViewportSize({ width: 1440, height: 900 });

    // Second Escape closes QuotaDialog itself
    await page.keyboard.press('Escape');
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.modal.ov-quota').count(), 0, 'Escape should close QuotaDialog when AccountManagerModal is closed');

    // ri-1 (reviewNext triage flow): with 0 needsYou and 2 toReview, clicking "查看下一条" enters review-mode triage bar and advances cleanly
    await page.locator('.ov-triage-strip button', { hasText: '查看下一条' }).click();
    await page.waitForSelector('.session-triage-bar.is-review .session-triage-next.is-review');
    await page.locator('.session-triage-next.is-review').click();
    await page.waitForSelector('.session-triage-bar.is-calm .session-triage-done');

    // 5. Overview with Needs-You pending approval -> triage CTA opens waiting session while keeping Home Inbox pinned
    await page.goto(`${BASE}?page=home&attn=1`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ov-triage-strip.has-attn .ov-allow-btn');
    await page.waitForSelector('.inbox-sec.is-attn .inbox-row');
    await shot(page, 'E2E-5-overview-d-attn-pinned');
    await page.locator('.ov-triage-strip .ov-allow-btn').click();
    await page.waitForTimeout(200);
    const subSent = await page.evaluate(() => window.__RPC_LOG__.some((x) => x.method === 'session.subscribe'));
    assert.equal(subSent, true, 'Start triaging CTA should open the waiting session');
    assert.equal(await page.locator('.nav-rail-btn.is-home.active').count(), 1, 'Left rail should stay on Home Inbox while triaging');
    assert.equal(await page.locator('.inbox-quick-bar').count(), 1, 'Contextual quick bar appears in Inbox while viewing a session');
    assert.equal(await page.locator('.session-triage-bar').count(), 1, 'Contextual triage bar appears above SessionView header');

    // 6. New Session -> Quota Tab (lazy load + current tool auto-expanded + ri-0 host switch persists while typing!)
    await page.goto(`${BASE}?page=new`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ns-stats-card');
    const beforeQuotaTab = await page.evaluate(
      () => window.__RPC_LOG__.filter((x) => x.method === 'agents.quotas' || x.method === 'tools.quotas').length,
    );
    assert.equal(beforeQuotaTab, 0, 'agents.quotas must NOT be fetched before opening Quota tab');
    await page.locator('.ns-stats-bar button', { hasText: '配额' }).click();
    await page.waitForSelector('.ns-quota-wrap .qd-list');
    await page.waitForTimeout(250);
    const firstToolName = await page.locator('.ns-quota-wrap .qd-tname').first().textContent();
    assert.equal(firstToolName?.trim(), 'Antigravity', 'Composer selected tool should float to top');
    assert.equal(await page.locator('.ns-quota-wrap .qd-tool.open').count(), 1, 'Only selected tool should auto-expand in compact New Session card');
    await shot(page, 'E2E-6-new-session-quota-d-light');

    // ri-0: Switch quota host to dev-box, then type in composer textarea -> host selector must stay on dev-box!
    await page.locator('.ns-stats-bar .ns-stats-proj').click();
    await page.locator('.ctx-menu button', { hasText: 'dev-box' }).click();
    await page.waitForTimeout(200);
    assert.equal((await page.locator('.ns-stats-bar .ns-stats-proj').textContent())?.trim(), 'dev-box', 'Host dropdown should switch to dev-box');
    const quotaRpcsBeforeType = await page.evaluate(
      () => window.__RPC_LOG__.filter((x) => x.method === 'agents.quotas' || x.method === 'tools.quotas').length,
    );
    await page.locator('.ns-composer textarea').fill('hello world typing triggers parent re-render');
    await page.waitForTimeout(200);
    assert.equal((await page.locator('.ns-stats-bar .ns-stats-proj').textContent())?.trim(), 'dev-box', 'Typing in composer must NOT reset quotaHostId');
    const quotaRpcsAfterType = await page.evaluate(
      () => window.__RPC_LOG__.filter((x) => x.method === 'agents.quotas' || x.method === 'tools.quotas').length,
    );
    assert.equal(quotaRpcsAfterType, quotaRpcsBeforeType, 'Typing in composer must NOT re-trigger agents.quotas RPCs');

    // Click Codex row -> expands in place
    await page.locator('.ns-quota-wrap .qd-head-btn', { hasText: 'Codex' }).click();
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.ns-quota-wrap .qd-tool.open').count(), 2, 'Clicking collapsed tool should expand it');

    // 7. Dark Mode verification: New Session Quota + Overview D
    await page.goto(`${BASE}?page=new&dark=1`, { waitUntil: 'networkidle' });
    await page.locator('.ns-stats-bar button', { hasText: '配额' }).click();
    await page.waitForSelector('.ns-quota-wrap .qd-list');
    await page.waitForTimeout(250);
    await shot(page, 'E2E-7-new-session-quota-d-dark');

    await page.goto(`${BASE}?page=home&dark=1`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ov-triage-strip');
    await page.waitForSelector('.inbox-sec.is-busy .inbox-row');
    await page.waitForSelector('.ov-lower .ov-proj');
    await shot(page, 'E2E-8-overview-d-dark');

    assert.deepEqual(errors, [], `Unexpected console/page errors: ${errors.join('\n')}`);
    console.error('ALL E2E ASSERTIONS PASSED');
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    try {
      execFileSync('taskkill', ['/PID', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
    } catch {
      /* ignore */
    }
  }
}
