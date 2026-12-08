// Full-app Playwright E2E verification for live & historical subagent activity inspection (desktop light/dark + mobile drawer).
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
const APP_DIR = process.env.YI_APP_DIR || 'D:\\agent-build\\yi-console-subagent\\app';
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
  await waitServer(`${BASE}/tests/subagent-activity.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    // 1. Desktop light flow (1440x880) inside real full <App />
    const ctx = await browser.newContext({ viewport: { width: 1440, height: 880 }, deviceScaleFactor: 2 });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/tests/subagent-activity.html?panel=open`);
    await page.locator('.bg-tasks-head').waitFor();
    await page.locator('.wp-ftab').first().waitFor();

    // Verify subagents never pollute the global left sidebar
    const sidebarText = await page.locator('.sidebar').innerText();
    assert.ok(!sidebarText.includes('Footprint and 3D features'), 'subagent must not appear in global sidebar');

    // Expand BgTasks and verify mixed header, shortened live activity, unified right metrics, and bash Output button
    assert.match(await page.locator('.bg-tasks-count').innerText(), /3 个后台任务/);
    await page.locator('.bg-tasks-head').click();
    await page.locator('.bg-task-live').first().waitFor();
    const firstLive = await page.locator('.bg-task-live').first().innerText();
    assert.match(firstLive, /pytest tests\/test_3d_exporter\.py/);
    const firstMeta = await page.locator('.bg-task-meta').first().innerText();
    assert.match(firstMeta, /18 步 · 42\.6k/);
    const secondLive = await page.locator('.bg-task-live').nth(1).innerText();
    assert.match(secondLive, /src\/gallery\/render_cards\.ts :1–60/);
    assert.ok(!secondLive.includes('/repo/hardware-eda/'), `expected cwd-relative path, got: ${secondLive}`);
    const bashLive = await page.locator('.bg-task-live').nth(2).innerText();
    assert.match(bashLive, /终端命令/);
    assert.match(bashLive, /后台运行中/);
    // Left icon slot on bash row must align vertically with subagent row icons (no global .badge position hijack)
    const subIcoBox = await page.locator('.bg-task-ico').first().boundingBox();
    const bashIcoBox = await page.locator('.bg-task-ico').nth(2).boundingBox();
    const bashTitleBox = await page.locator('.bg-task-title').nth(2).boundingBox();
    assert.ok(subIcoBox && bashIcoBox && bashTitleBox, 'expected bg-task icon and title boxes');
    assert.ok(Math.abs(bashIcoBox.x - subIcoBox.x) <= 2, `bash icon misaligned horizontally: ${bashIcoBox.x} vs ${subIcoBox.x}`);
    assert.ok(Math.abs(bashIcoBox.y - bashTitleBox.y) <= 24, `bash icon misaligned vertically: ${bashIcoBox.y} vs ${bashTitleBox.y}`);

    // Verify subagent-spawned bash task has working Output button
    const bashOutBtn = page.locator('.bg-task').nth(2).getByRole('button', { name: '输出' });
    await bashOutBtn.click();
    await page.locator('.bg-output').waitFor();
    assert.match(await page.locator('.bg-output').innerText(), /38 passed/);
    await page.locator('.bg-task').nth(2).getByRole('button', { name: '收起' }).click();

    // Click Inspect on subagent 1 -> opens right-panel Tab coexisting with export.py at full panel width
    await page.locator('.bg-inspect-btn').first().click();
    await page.locator('.sub-pane').waitFor();
    await page.locator('.wp-ftab-subagent').waitFor();
    assert.equal(await page.locator('.wp-ftab').count(), 2, 'subagent tab coexists with code file tab');
    const lastTabBox = await page.locator('.wp-ftab').last().boundingBox();
    const plusBtnBox = await page.locator('.wp-tab-new').boundingBox();
    assert.ok(lastTabBox && plusBtnBox, 'expected tab and plus button bounding boxes');
    const plusGap = plusBtnBox.x - (lastTabBox.x + lastTabBox.width);
    assert.ok(plusGap >= 0 && plusGap <= 12, `expected '+' right next to last tab, got gap=${plusGap}px`);
    const panelBox = await page.locator('.file-panel').boundingBox();
    assert.ok(panelBox && panelBox.width >= 480, `expected FilePanel width >= 480px, got ${panelBox?.width}`);
    assert.match(await page.locator('.bg-inspect-btn').first().innerText(), /查看中/);
    assert.match(await page.locator('.sub-status-pill').innerText(), /运行中 · 每 2s 同步/);

    // Prompt card is collapsible & expandable
    await page.locator('.sub-prompt-head').click();
    await page.waitForFunction(() => document.querySelector('.sub-prompt')?.classList.contains('open'));
    await saveShot(page, '01-subagent-desktop-live-light.png');

    // Subagent tabs must NOT be persisted in localStorage
    const savedTabs = await page.evaluate(() => localStorage.getItem('wp-open-local//repo/hardware-eda'));
    assert.ok(
      savedTabs && savedTabs.includes('/repo/hardware-eda/src/export.py') && !savedTabs.includes('subagent:'),
      `localStorage leaked subagent tab: ${savedTabs}`,
    );

    // Finish live subagent -> tab stays open, performs ONE settling fetch (no duplicate RPC), settles to Completed / Static replay, stops polling
    const callsBeforeFinish = await page.evaluate(
      () => window.fixtureCalls.filter((c) => c.method === 'session.taskEvents' && c.params.taskId === 'a90b1234').length,
    );
    await page.evaluate(() => window.fixtureFinishLiveSubagent('a90b1234'));
    await page.waitForFunction(() => document.querySelector('.sub-status-pill')?.textContent?.includes('已完成'));
    assert.match(await page.locator('.sub-foot').innerText(), /静态回放/);
    assert.equal(await page.locator('.sub-stop-btn').count(), 0);
    await saveShot(page, '02-subagent-desktop-settled-light.png');

    const callsAfterSettle = await page.evaluate(
      () => window.fixtureCalls.filter((c) => c.method === 'session.taskEvents' && c.params.taskId === 'a90b1234').length,
    );
    assert.equal(callsAfterSettle, callsBeforeFinish + 1, 'settling transition must issue exactly one final taskEvents RPC');
    await page.waitForTimeout(2300);
    const callsLater = await page.evaluate(
      () => window.fixtureCalls.filter((c) => c.method === 'session.taskEvents' && c.params.taskId === 'a90b1234').length,
    );
    assert.equal(callsLater, callsAfterSettle, '2s polling must stop once subagent finishes');

    // 3A historical row (inside ActGroup -> ModernTool): no separate button; clicking the row directly opens the subagent tab
    assert.equal(await page.locator('.mt-sub-inspect').count(), 0, 'legacy inline inspect button must be removed');
    assert.equal(await page.locator('.bgdone-inspect').count(), 0, 'legacy completion inspect button must be removed');
    const actHead = page.locator('.ag-head').first();
    if (await actHead.isVisible()) await actHead.click();
    await page.locator('.mt-head-inspect').first().waitFor();

    // Right-click menu on bound subagent row preserves inline access to raw parent input/output
    await page.locator('.mt-head-inspect').first().click({ button: 'right' });
    await page.locator('.ctx-menu').getByText('查看原始输入/输出').click();
    await page.locator('.mt-row .mt-detail').first().waitFor();
    assert.match(await page.locator('.mt-row .mt-detail').first().innerText(), /DRC matrix verified across 42 rules/);
    await page.locator('.mt-head-inspect').first().click({ button: 'right' });
    await page.locator('.ctx-menu').getByText('收起原始输入/输出').click();
    assert.equal(await page.locator('.mt-row .mt-detail').count(), 0, 'inline raw input/output collapses cleanly');

    await page.locator('.mt-head-inspect').first().click();
    await page.waitForFunction(() => document.querySelector('.sub-title')?.textContent?.includes('Verify DRC rule matrix'));
    assert.equal(await page.locator('.sub-prompt').count(), 0, 'encrypted Codex subagent omits Prompt card');
    assert.match(await page.locator('.sub-tool-badge').innerText(), /Codex/);

    // Inside SubagentView: all 3 tools use legacy agy-sub: IDs -> verifies ActGroup !inSubagentView guard + flat read-only mode
    const subAgHead = page.locator('.sub-pane .ag-head').first();
    await subAgHead.waitFor();
    const subAgText = await subAgHead.innerText();
    assert.ok(!subAgText.includes('子 agent'), `SubagentView group header must omit redundant subagent prefix: ${subAgText}`);
    await subAgHead.click();
    assert.equal(await page.locator('.sub-pane .mt-tag').count(), 0, 'SubagentView rows must omit redundant subagent badges');
    assert.equal(await page.locator('.sub-pane .mt-head-inspect').count(), 0, 'SubagentView must disable nested subagent jump');
    const tabCountBeforeInnerClick = await page.locator('.wp-ftab').count();
    // Clicking send_message or nested invoke_subagent inside SubagentView expands inline detail instead of opening a nested tab
    await page.locator('.sub-pane .mt-head').nth(1).click();
    await page.locator('.sub-pane .mt-detail').first().waitFor();
    await page.locator('.sub-pane .mt-head').nth(2).click();
    assert.equal(await page.locator('.sub-pane .mt-detail').count(), 2, 'inner nested/send_message rows expand inline');
    assert.equal(await page.locator('.wp-ftab').count(), tabCountBeforeInnerClick, 'inner clicks must not open nested subagent tabs');
    assert.match(await page.locator('.sub-title').innerText(), /Verify DRC rule matrix/);

    // Failed / missing-log parent subagent row falls back to showing parent Input & error Output in SubagentView
    await page.locator('.mt-head-inspect').nth(1).click();
    await page.locator('.sub-fallback-box').waitFor();
    assert.match(await page.locator('.sub-fallback-notice').innerText(), /子代理日志已不存在/);
    const fallbackText = await page.locator('.sub-fallback-box').innerText();
    assert.match(fallbackText, /Run failing sandbox check/);
    assert.match(fallbackText, /permission denied in sandbox/);
    assert.equal(await page.locator('.sub-fallback-box pre.err').count(), 1, 'failed parent output renders with error styling');

    // 3B historical row (BgTaskNote without parent fallback): missing log renders friendly notice
    await page.locator('.bgdone-clickable').first().waitFor();
    await page.locator('.bgdone-clickable').first().click();
    await page.waitForFunction(() => document.querySelector('.sub-empty')?.textContent?.includes('子代理日志已不存在'));

    // Dark mode check on settled live subagent tab
    await page.locator('.wp-ftab-subagent').first().click();
    await page.waitForFunction(() => document.querySelector('.sub-title')?.textContent?.includes('Footprint and 3D features'));
    await page.evaluate(() => window.fixtureSetTheme('dark'));
    await page.waitForTimeout(100);
    await saveShot(page, '03-subagent-desktop-dark.png');

    // Single long active subagent tab: '+' must still sit right next to the tab (no ghost gap from % max-width)
    while ((await page.locator('.wp-ftab').count()) > 1) {
      await page.locator('.wp-ftab:not(.active) .wp-ftab-x').first().click({ force: true });
    }
    assert.equal(await page.locator('.wp-ftab').count(), 1);
    const soloTabBox = await page.locator('.wp-ftab').first().boundingBox();
    const soloPlusBox = await page.locator('.wp-tab-new').boundingBox();
    assert.ok(soloTabBox && soloPlusBox, 'expected solo tab and plus button bounding boxes');
    const soloGap = soloPlusBox.x - (soloTabBox.x + soloTabBox.width);
    assert.ok(soloGap >= 0 && soloGap <= 12, `expected '+' right next to solo long tab, got gap=${soloGap}px`);

    assert.deepEqual(errors, [], `desktop page errors: ${errors.join('; ')}`);
    await ctx.close();

    // 2. Mobile viewport (390x844): dedicated bottom drawer with pill switcher + Android back close
    const mCtx = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2 });
    const mPage = await mCtx.newPage();
    const mErrors = [];
    mPage.on('pageerror', (e) => mErrors.push(e.message));

    await mPage.goto(`${BASE}/tests/subagent-activity.html`);
    await mPage.locator('.bg-tasks-head').waitFor();
    await mPage.locator('.bg-tasks-head').click();
    await mPage.locator('.bg-inspect-btn').first().click();
    await mPage.locator('.sub-drawer').waitFor();
    assert.equal(await mPage.locator('.wp-ftab').count(), 0, 'mobile must use dedicated drawer, not FilePanel');
    assert.equal(await mPage.locator('.sub-drawer-pill').count(), 2, 'mobile pill switcher lists both running subagents');
    await saveShot(mPage, '04-subagent-mobile-drawer.png');

    // Switch pill to second subagent
    await mPage.locator('.sub-drawer-pill').nth(1).click();
    await mPage.waitForFunction(() => document.querySelector('.sub-drawer .sub-title')?.textContent?.includes('Exemplar gallery'));

    // Android back closes drawer
    const handled = await mPage.evaluate(() => window.fixtureBack());
    assert.equal(handled, true);
    await mPage.waitForFunction(() => !document.querySelector('.sub-drawer'));

    assert.deepEqual(mErrors, [], `mobile page errors: ${mErrors.join('; ')}`);
    await mCtx.close();

    console.log('E2E_SUBAGENT_ALL_PASSED', JSON.stringify(manifest, null, 2));
  } finally {
    await browser.close();
  }
} finally {
  try {
    execFileSync('taskkill', ['/pid', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
  } catch {
    vite.kill();
  }
}
