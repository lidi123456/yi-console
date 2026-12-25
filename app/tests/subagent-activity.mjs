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

    // Expand BgTasks and verify compact single-line rows, steps+elapsed metrics, rich hover tooltips, and whole-row clicks
    assert.match(await page.locator('.bg-tasks-count').innerText(), /3 个后台任务/);
    await page.locator('.bg-tasks-head').click();
    await page.locator('.bg-task-row').first().waitFor();
    assert.equal(await page.locator('.bg-task-live').count(), 0, 'expanded BgTasks rows must stay single-line');

    const firstRowBox = await page.locator('.bg-task-row').first().boundingBox();
    assert.ok(firstRowBox && firstRowBox.height <= 40, `expected compact single-line row <= 40px, got ${firstRowBox?.height}px`);

    // Verify .btn.xs.bg-inspect-btn and .btn.xs.bg-stop-btn beat .btn.xs specificity on desktop
    const desktopBtnStyles = await page.evaluate(() => {
      const inspect = document.querySelector('.bg-inspect-btn');
      const stop = document.querySelector('.bg-stop-btn');
      if (!inspect || !stop) return null;
      const ic = getComputedStyle(inspect);
      const sc = getComputedStyle(stop);
      return {
        inspectRadius: parseFloat(ic.borderRadius),
        inspectPadL: ic.paddingLeft,
        inspectPadR: ic.paddingRight,
        stopPadL: sc.paddingLeft,
        stopPadR: sc.paddingRight,
      };
    });
    assert.ok(desktopBtnStyles, 'expected inspect and stop button styles');
    assert.ok(desktopBtnStyles.inspectRadius >= 100, `expected pill radius on inspect button, got ${desktopBtnStyles.inspectRadius}px`);
    assert.equal(desktopBtnStyles.inspectPadL, '8px');
    assert.equal(desktopBtnStyles.inspectPadR, '8px');
    assert.equal(desktopBtnStyles.stopPadL, '5px');
    assert.equal(desktopBtnStyles.stopPadR, '5px');

    const firstMeta = await page.locator('.bg-task-meta').first().innerText();
    assert.match(firstMeta, /18 步 · /);
    assert.ok(!firstMeta.includes('42.6k'), `tokens must move to tooltip instead of inline meta: ${firstMeta}`);

    const firstTip = await page.locator('.bg-task-row').first().getAttribute('title');
    assert.match(firstTip ?? '', /pytest tests\/test_3d_exporter\.py/);
    assert.match(firstTip ?? '', /42\.6k tokens/);

    const secondTip = await page.locator('.bg-task-row').nth(1).getAttribute('title');
    assert.match(secondTip ?? '', /src\/gallery\/render_cards\.ts :1–60/);
    assert.ok(!(secondTip ?? '').includes('/repo/hardware-eda/'), `expected cwd-relative path in tooltip, got: ${secondTip}`);

    const bashTip = await page.locator('.bg-task-row').nth(2).getAttribute('title');
    assert.match(bashTip ?? '', /终端命令/);
    assert.match(bashTip ?? '', /后台运行中/);

    // Left icon slot on bash row must align vertically with subagent row icons
    const subIcoBox = await page.locator('.bg-task-ico').first().boundingBox();
    const bashIcoBox = await page.locator('.bg-task-ico').nth(2).boundingBox();
    const bashTitleBox = await page.locator('.bg-task-title').nth(2).boundingBox();
    assert.ok(subIcoBox && bashIcoBox && bashTitleBox, 'expected bg-task icon and title boxes');
    assert.ok(Math.abs(bashIcoBox.x - subIcoBox.x) <= 2, `bash icon misaligned horizontally: ${bashIcoBox.x} vs ${subIcoBox.x}`);
    assert.ok(Math.abs(bashIcoBox.y - bashTitleBox.y) <= 12, `bash icon misaligned vertically: ${bashIcoBox.y} vs ${bashTitleBox.y}`);

    // Verify whole-row click toggles bash Output, and explicit button collapses it cleanly
    await page.locator('.bg-task-title').nth(2).click();
    await page.locator('.bg-output').waitFor();
    assert.match(await page.locator('.bg-output').innerText(), /38 passed/);
    await page.locator('.bg-task').nth(2).getByRole('button', { name: '收起' }).click();
    assert.equal(await page.locator('.bg-output').count(), 0, 'bash output collapses via button');

    // Click subagent row title directly -> opens right-panel Tab coexisting with export.py at full panel width
    await page.locator('.bg-task-title').first().click();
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
    const savedTabs = await page.evaluate(() => localStorage.getItem('wp-open-local::main-sub-1::/repo/hardware-eda'));
    assert.ok(
      savedTabs && savedTabs.includes('/repo/hardware-eda/src/export.py') && !savedTabs.includes('subagent:'),
      `localStorage leaked subagent tab: ${savedTabs}`,
    );

    // Switching to another session in the same cwd (with its own FilePanel open) must NOT leak this session's
    // file tabs or subagent tab, and switching back must restore the open subagent tab as active alongside export.py
    await page.locator('.sidebar').getByText('DRC 规则矩阵梳理').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('DRC 规则矩阵梳理'));
    await page.locator('.wp-ftab').first().waitFor();
    assert.equal(await page.locator('.wp-ftab').count(), 1, 'other session FilePanel must mount only its own tab (drc.py)');
    assert.match(await page.locator('.wp-ftab').first().innerText(), /drc\.py/);
    assert.equal(await page.locator('.wp-ftab-subagent').count(), 0, 'other session in same cwd must not see subagent tab');

    await page.locator('.sidebar').getByText('PCB 符号、封装与 3D 导出验证').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('PCB 符号、封装与 3D 导出验证'));
    await page.locator('.sub-pane').waitFor();
    await page.locator('.wp-ftab-subagent').waitFor();
    assert.equal(await page.locator('.wp-ftab').count(), 2, 'subagent tab and export.py both restored after session switch');
    assert.match(await page.locator('.sub-title').innerText(), /Footprint and 3D features/);
    const savedTabsAfterSwitch = await page.evaluate(() => localStorage.getItem('wp-open-local::main-sub-1::/repo/hardware-eda'));
    assert.ok(savedTabsAfterSwitch && !savedTabsAfterSwitch.includes('subagent:'), 'localStorage still omits subagent tabs after switch');

    // When a non-subagent tab (export.py) is active, switching away and back preserves both tabs with export.py still active
    await page.locator('.wp-ftab').first().click();
    await page.waitForFunction(() => !document.querySelector('.sub-pane'));
    await page.locator('.sidebar').getByText('DRC 规则矩阵梳理').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('DRC 规则矩阵梳理'));
    await page.locator('.sidebar').getByText('PCB 符号、封装与 3D 导出验证').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('PCB 符号、封装与 3D 导出验证'));
    await page.locator('.wp-ftab-subagent').waitFor();
    assert.equal(await page.locator('.wp-ftab').count(), 2, 'background subagent tab stays open when code tab was active');
    assert.equal(await page.locator('.sub-pane').count(), 0, 'code tab stays active after switching back');

    // Switch back to the subagent tab for the settling transition check
    await page.locator('.wp-ftab-subagent').first().click();
    await page.locator('.sub-pane').waitFor();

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

    // Explicitly closing the last subagent tab must keep it closed across session switches (no resurrection)
    await page.locator('.wp-ftab-subagent .wp-ftab-x').first().click({ force: true });
    await page.waitForFunction(() => document.querySelectorAll('.wp-ftab-subagent').length === 0);
    await page.locator('.sidebar').getByText('DRC 规则矩阵梳理').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('DRC 规则矩阵梳理'));
    await page.locator('.sidebar').getByText('PCB 符号、封装与 3D 导出验证').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('PCB 符号、封装与 3D 导出验证'));
    await page.waitForTimeout(120);
    assert.equal(await page.locator('.wp-ftab-subagent').count(), 0, 'closed subagent tab must not resurrect after session switch');

    // Re-expand BgTasks (resets to collapsed on remount) before narrow desktop split & PlanDock assertions
    await page.locator('.bg-tasks-head').click();
    await page.locator('.bg-task-row').first().waitFor();

    // Narrow desktop split (viewport > 460px, but .bg-tasks container <= 420px): container query collapses steps & button labels without clipping Stop
    await page.setViewportSize({ width: 1080, height: 880 });
    await page.waitForTimeout(80);
    const narrowContainer = await page.locator('.bg-tasks:not(.plan-dock)').first().boundingBox();
    assert.ok(narrowContainer && narrowContainer.width <= 420, `expected narrow desktop .bg-tasks <= 420px, got ${narrowContainer?.width}px`);
    assert.equal(await page.locator('.bg-task-steps').first().isVisible(), false, 'narrow desktop split must hide step count via @container');
    assert.equal(await page.locator('.bg-inspect-btn .bg-btn-label').first().isVisible(), false, 'narrow desktop split must collapse inspect label via @container');
    const sheetsBox = await page.locator('.composer-sheets').boundingBox();
    const stopBox = await page.locator('.bg-stop-btn').first().boundingBox();
    assert.ok(sheetsBox && stopBox, 'expected sheets and stop button boxes in narrow split');
    assert.ok(stopBox.x + stopBox.width <= sheetsBox.x + sheetsBox.width + 1, 'stop button must not overflow .composer-sheets in narrow split');
    await page.setViewportSize({ width: 1440, height: 880 });
    await page.waitForTimeout(80);

    // Expanded PlanDock as last child in .composer-sheets keeps its scrollable list cleanly above .composer (no -8px overlap)
    await page.evaluate(() => window.fixtureShowPlan());
    await page.locator('.plan-dock .bg-tasks-head').waitFor();
    await page.locator('.plan-dock .bg-tasks-head').click();
    await page.locator('.plan-dock-list').waitFor();
    const planListBox = await page.locator('.plan-dock-list').boundingBox();
    const composerBox = await page.locator('.composer').boundingBox();
    assert.ok(planListBox && composerBox, 'expected plan-dock-list and composer boxes');
    assert.ok(
      planListBox.y + planListBox.height <= composerBox.y + 1,
      `expanded PlanDock list (${planListBox.y + planListBox.height}) must sit above composer (${composerBox.y})`,
    );

    // 1c. Side chat subagent BgTasks strip + desktop FilePanel inspection (back to light theme for clear review shot)
    await page.evaluate(() => window.fixtureSetTheme('light'));
    await page.evaluate(() => window.fixtureOpenSideChat('side-review-1'));
    await page.locator('.wp-side-pane').waitFor();
    const sideBgHead = page.locator('.wp-side-pane .bg-tasks-head');
    await sideBgHead.waitFor();
    assert.match(await page.locator('.wp-side-pane .bg-tasks-count').innerText(), /3 个运行中的子代理/);
    await sideBgHead.click();
    await page.locator('.wp-side-pane .bg-task-row').first().waitFor();
    assert.equal(await page.locator('.wp-side-pane .bg-task-row').count(), 3, 'side chat BgTasks lists all 3 running subagents');
    const sideRowBox = await page.locator('.wp-side-pane .bg-task-row').first().boundingBox();
    assert.ok(sideRowBox && sideRowBox.height <= 40, `side chat BgTasks row must stay single-line <= 40px, got ${sideRowBox?.height}px`);
    await saveShot(page, '05-sidechat-subagents-bgtasks-light.png');

    // Clicking a side-chat subagent in BgTasks opens a child-owned subagent tab querying side-review-1 (NOT main-sub-1)
    await page.locator('.wp-side-pane .bg-task-title').first().click();
    await page.locator('.sub-pane').waitFor();
    await page.locator('.wp-ftab-subagent').waitFor();
    assert.match(await page.locator('.sub-title').innerText(), /Java\/Rust 业务等价性审查/);
    assert.match(await page.locator('.sub-status-pill').innerText(), /运行中 · 每 2s 同步/);
    assert.equal(await page.locator('.sub-stop-btn').count(), 1, 'live side-chat subagent shows Stop button');
    assert.equal(await page.locator('.sub-empty').count(), 0, 'side-chat subagent must load real events, not missing');
    const sideTaskCalls = await page.evaluate(() =>
      window.fixtureCalls.filter((c) => c.method === 'session.taskEvents' && c.params.taskId === 'side-sub-1'),
    );
    assert.ok(sideTaskCalls.length >= 1, 'expected session.taskEvents RPC for side-sub-1');
    assert.ok(
      sideTaskCalls.every((c) => c.params.sessionId === 'side-review-1'),
      `side-chat subagent taskEvents must target side-review-1, got ${JSON.stringify(sideTaskCalls)}`,
    );
    await saveShot(page, '06-sidechat-subagent-inspector-light.png');

    // Back button returns directly to the side chat tab
    await page.locator('.sub-head .wp-nav-btns button').first().click();
    await page.locator('.wp-side-pane').waitFor();

    // Clicking a subagent row directly inside the side chat timeline opens the 2nd side-chat subagent tab
    const sideActHead = page.locator('.wp-side-pane .ag-head').first();
    if (await sideActHead.isVisible()) await sideActHead.click();
    await page.locator('.wp-side-pane .mt-head-inspect').nth(1).waitFor();
    await page.locator('.wp-side-pane .mt-head-inspect').nth(1).click();
    await page.waitForFunction(() => document.querySelector('.sub-title')?.textContent?.includes('Rust 稳定性与故障模式审查'));
    const side2Calls = await page.evaluate(() =>
      window.fixtureCalls.filter((c) => c.method === 'session.taskEvents' && c.params.taskId === 'side-sub-2'),
    );
    assert.ok(side2Calls.length >= 1 && side2Calls.every((c) => c.params.sessionId === 'side-review-1'));

    // Switching to another session in the same cwd must not leak side-chat subagent tabs; switching back restores them
    await page.locator('.sidebar').getByText('DRC 规则矩阵梳理').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('DRC 规则矩阵梳理'));
    assert.equal(await page.locator('.wp-ftab-subagent').count(), 0, 'other session must not see side-chat subagent tabs');
    await page.locator('.sidebar').getByText('PCB 符号、封装与 3D 导出验证').click();
    await page.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('PCB 符号、封装与 3D 导出验证'));
    await page.locator('.sub-pane').waitFor();
    assert.equal(await page.locator('.wp-ftab-subagent').count(), 2, 'both side-chat subagent tabs restored on parent session');
    assert.match(await page.locator('.sub-title').innerText(), /Rust 稳定性与故障模式审查/);

    // Finishing a side-chat subagent settles the tab cleanly
    await page.evaluate(() => window.fixtureFinishLiveSubagent('side-sub-2', 'side-review-1'));
    await page.waitForFunction(() => document.querySelector('.sub-status-pill')?.textContent?.includes('已完成'));
    assert.equal(await page.locator('.sub-stop-btn').count(), 0);

    // Deleting the side chat automatically closes both the side chat tab and its subagent tabs
    await page.evaluate(() => window.fixtureDeleteSession('side-review-1'));
    await page.waitForFunction(() => document.querySelectorAll('.wp-ftab-subagent').length === 0);
    assert.equal(await page.locator('.wp-side-pane').count(), 0, 'deleted side chat pane closes');
    assert.equal(await page.locator('.sub-pane').count(), 0, 'deleted side chat subagent tab closes');

    assert.deepEqual(errors, [], `desktop page errors: ${errors.join('; ')}`);
    await ctx.close();

    // 1b. Cold-start slow-root race: closing a virtual subagent tab BEFORE fs.list returns root must forget it immediately (no resurrection)
    const rCtx = await browser.newContext({ viewport: { width: 1440, height: 880 }, deviceScaleFactor: 2 });
    const rPage = await rCtx.newPage();
    const rErrors = [];
    rPage.on('pageerror', (e) => rErrors.push(e.message));
    await rPage.goto(`${BASE}/tests/subagent-activity.html?panel=closed&delayFsList=250`);
    await rPage.locator('.bg-tasks-head').waitFor();
    await rPage.locator('.bg-tasks-head').click();
    await rPage.locator('.bg-task-title').first().click();
    await rPage.locator('.wp-ftab-subagent').waitFor();
    await rPage.locator('.wp-ftab-subagent .wp-ftab-x').first().click({ force: true });
    await rPage.waitForFunction(() => document.querySelectorAll('.wp-ftab-subagent').length === 0);
    // Wait past delayed fs.list resolution + restore effect
    await rPage.waitForTimeout(450);
    assert.equal(await rPage.locator('.wp-ftab-subagent').count(), 0, 'closed subagent tab must not resurrect when slow root resolves');
    await rPage.locator('.sidebar').getByText('DRC 规则矩阵梳理').click();
    await rPage.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('DRC 规则矩阵梳理'));
    await rPage.locator('.sidebar').getByText('PCB 符号、封装与 3D 导出验证').click();
    await rPage.waitForFunction(() => document.querySelector('.session-name')?.textContent?.includes('PCB 符号、封装与 3D 导出验证'));
    await rPage.waitForTimeout(450);
    assert.equal(await rPage.locator('.wp-ftab-subagent').count(), 0, 'pre-root closed subagent tab must stay closed across session switches');
    assert.deepEqual(rErrors, [], `slow-root race page errors: ${rErrors.join('; ')}`);
    await rCtx.close();

    // 2. Mobile viewport (390x844): dedicated bottom drawer with pill switcher + Android back close
    const mCtx = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2 });
    const mPage = await mCtx.newPage();
    const mErrors = [];
    mPage.on('pageerror', (e) => mErrors.push(e.message));

    await mPage.goto(`${BASE}/tests/subagent-activity.html`);
    await mPage.locator('.bg-tasks-head').waitFor();
    await mPage.locator('.bg-tasks-head').click();
    await mPage.locator('.bg-task-row').first().waitFor();
    const mRowBox = await mPage.locator('.bg-task-row').first().boundingBox();
    assert.ok(mRowBox && mRowBox.height <= 42, `mobile BgTasks row must stay single-line <= 42px, got ${mRowBox?.height}px`);
    assert.equal(await mPage.locator('.bg-task-steps').first().isVisible(), false, 'mobile hides step count in single-line row');
    assert.equal(await mPage.locator('.bg-inspect-btn .bg-btn-label').first().isVisible(), false, 'mobile collapses inspect button to icon');
    assert.equal(await mPage.locator('.bg-task-elapsed').first().isVisible(), true, 'mobile keeps elapsed time visible');
    const mobileBtnStyles = await mPage.evaluate(() => {
      const inspect = document.querySelector('.bg-inspect-btn');
      if (!inspect) return null;
      const ic = getComputedStyle(inspect);
      return { width: ic.width, height: ic.height, padL: ic.paddingLeft, padR: ic.paddingRight };
    });
    assert.deepEqual(mobileBtnStyles, { width: '22px', height: '22px', padL: '0px', padR: '0px' }, 'mobile icon-only inspect button must have zero padding and 22x22 circle geometry');
    await saveShot(mPage, '04a-subagent-mobile-bgtasks.png');

    await mPage.locator('.bg-task-title').first().click();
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

    // 2b. Mobile side chat: BgTasks renders above side chat composer, and tapping a subagent opens portaled MobileSubagentDrawer above FilePanel
    await mPage.evaluate(() => window.fixtureOpenSideChat('side-review-1'));
    await mPage.locator('.wp-side-pane').waitFor();
    const mSideBgHead = mPage.locator('.wp-side-pane .bg-tasks-head');
    await mSideBgHead.waitFor();
    assert.match(await mPage.locator('.wp-side-pane .bg-tasks-count').innerText(), /3 个运行中的子代理/);
    await mSideBgHead.click();
    await mPage.locator('.wp-side-pane .bg-task-title').first().waitFor();
    await mPage.locator('.wp-side-pane .bg-task-title').first().click();
    await mPage.locator('.sub-drawer').waitFor();
    assert.equal(await mPage.locator('.sub-drawer-pill').count(), 3, 'mobile side-chat drawer pill switcher lists all 3 side-chat subagents');
    assert.match(await mPage.locator('.sub-drawer .sub-title').innerText(), /Java\/Rust 业务等价性审查/);
    await saveShot(mPage, '07-sidechat-subagent-mobile-drawer.png');

    // Escape must yield when a higher-layer overlay (e.g. TableViewer / Lightbox / ContextMenu) sits above the drawer
    await mPage.evaluate(() => {
      const overlay = document.createElement('div');
      overlay.className = 'table-viewer-bg';
      overlay.dataset.testOverlay = '1';
      document.body.appendChild(overlay);
    });
    await mPage.keyboard.press('Escape');
    await mPage.waitForTimeout(80);
    assert.equal(await mPage.locator('.sub-drawer').count(), 1, 'Escape must not close subagent drawer while a higher overlay is open');
    await mPage.evaluate(() => document.querySelector('[data-test-overlay="1"]')?.remove());

    const mSideHandled = await mPage.evaluate(() => window.fixtureBack());
    assert.equal(mSideHandled, true, 'Android back closes mobile side-chat subagent drawer first');
    await mPage.waitForFunction(() => !document.querySelector('.sub-drawer'));
    assert.equal(await mPage.locator('.wp-side-pane').count(), 1, 'side chat stays open after closing subagent drawer');

    // Reopen drawer and verify plain Escape closes it when no higher overlay exists
    await mPage.locator('.wp-side-pane .bg-task-title').first().click();
    await mPage.locator('.sub-drawer').waitFor();
    await mPage.keyboard.press('Escape');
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
