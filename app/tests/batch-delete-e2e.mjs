// Full-stack Playwright + yi-agentd + yi-web E2E verification for workspace batch session deletion
// (Stage 1 directory quick-clean + unified confirmation checklist, Stage 2 inline sidebar multi-select
// with Worktree tri-state checkboxes and mobile sessionMenu entry + Android back unwinding,
// Stage 3 single-RPC session.batchDelete over WebSocket + real Git worktree disk reclamation).
// Run on Windows after `cargo build -p yi-agentd -p yi-web` and `(cd app && npm run build)`.
// Isolated: YI_CONSOLE_HOME, yi-web --data, and Git test repo live under RUN_DIR; ~/.yi-console is untouched.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import net from 'node:net';
import { createRequire } from 'node:module';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';

const PW_ROOT = process.env.PW_ROOT ?? 'C:\\Users\\di3.li\\agent-pw';
const require = createRequire(path.join(PW_ROOT, 'package.json'));
const { chromium } = require('playwright');

const SRC = process.env.SRC_DIR ?? 'D:\\agent-build\\tmp-bd-e2e';
const BIN = process.env.BIN_DIR ?? 'D:\\agent-build\\target-yc-test\\debug';
const RUN_DIR = process.env.RUN_DIR ?? 'D:\\agent-build\\tmp-bd-e2e-run';
const DOWNLOAD_DIR = process.env.YI_DOWNLOAD_DIR ?? 'C:\\Users\\di3.li\\Downloads\\batch-delete-e2e';
const OUT_DIR = path.join(RUN_DIR, 'shots');
const YI_HOME = path.join(RUN_DIR, 'yi');
const WORK_DIR = path.join(RUN_DIR, 'work');
const REPO_DIR = path.join(WORK_DIR, 'demo-repo');
const OTHER_DIR = path.join(WORK_DIR, 'other-repo');
const WT_ROOT = path.join(YI_HOME, 'worktrees', 'demo-repo');
const WT_MERGED = path.join(WT_ROOT, 'feat-merged');
const WT_DIRTY = path.join(WT_ROOT, 'feat-dirty');

const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function freePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      srv.close(() => resolve(addr.port));
    });
  });
}

function git(cwd, args) {
  return execFileSync('git', args, {
    cwd,
    env: { ...process.env, GIT_OPTIONAL_LOCKS: '0' },
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  }).trim();
}

async function exists(p) {
  try {
    await fs.access(p);
    return true;
  } catch {
    return false;
  }
}

await fs.rm(RUN_DIR, { recursive: true, force: true });
await fs.mkdir(OUT_DIR, { recursive: true });
await fs.mkdir(YI_HOME, { recursive: true });
await fs.mkdir(REPO_DIR, { recursive: true });
await fs.mkdir(OTHER_DIR, { recursive: true });
await fs.mkdir(WT_ROOT, { recursive: true });
await fs.mkdir(DOWNLOAD_DIR, { recursive: true });
for (const entry of await fs.readdir(DOWNLOAD_DIR)) {
  if (entry.endsWith('.png')) await fs.rm(path.join(DOWNLOAD_DIR, entry), { force: true });
}

// 1) Create a real Git repo + two real managed worktrees (1 clean+merged, 1 dirty/unmerged)
git(REPO_DIR, ['init', '-b', 'main']);
git(REPO_DIR, ['config', 'user.email', 'e2e@example.com']);
git(REPO_DIR, ['config', 'user.name', 'E2E Bot']);
await fs.writeFile(path.join(REPO_DIR, 'README.md'), '# Demo Repo\n', 'utf8');
git(REPO_DIR, ['add', '.']);
git(REPO_DIR, ['commit', '-m', 'init']);
const baseCommit = git(REPO_DIR, ['rev-parse', 'HEAD']);

git(REPO_DIR, ['worktree', 'add', '-b', 'yi/feat-merged', WT_MERGED, 'main']);
git(REPO_DIR, ['worktree', 'add', '-b', 'yi/feat-dirty', WT_DIRTY, 'main']);
await fs.writeFile(path.join(WT_DIRTY, 'wip.txt'), 'uncommitted change\n', 'utf8');
log('created real git repo & worktrees', { baseCommit: baseCommit.slice(0, 8) });

// 2) Seed deterministic sessions into YI_HOME/yi-agentd.db before yi-web launches yi-agentd
const dbPath = path.join(YI_HOME, 'yi-agentd.db');
{
  const db = new DatabaseSync(dbPath);
  db.exec(`
    CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, info TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, ts INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY (session_id, seq));
    CREATE TABLE IF NOT EXISTS queues (session_id TEXT PRIMARY KEY, items TEXT NOT NULL);
  `);
  const insertSession = db.prepare('INSERT INTO sessions(id, info) VALUES (?, ?)');
  const insertQueue = db.prepare('INSERT INTO queues(session_id, items) VALUES (?, ?)');
  const now = Date.now();
  const DAY = 86_400_000;

  const makeUsage = (inp = 0, out = 0) => ({
    inputTokens: inp,
    outputTokens: out,
    cacheReadTokens: 0,
    cacheWriteTokens: 0,
    costUsd: 0.0,
    credits: 0.0,
  });

  const save = (
    sid,
    title,
    cwd,
    { status = 'exited', daysAgo = 0, tool = 'codex', inp = 0, out = 0, pinned = false, queued = null, interrupted = false, wt = null } = {},
  ) => {
    const ts = now - Math.round(daysAgo * DAY);
    const info = {
      id: sid,
      tool,
      mode: 'structured',
      cwd,
      title,
      status,
      externalId: null,
      createdAt: ts - 60_000,
      updatedAt: ts,
      lastSeq: 2,
      pendingPermissions: 0,
      usage: makeUsage(inp, out),
      pinned,
    };
    if (interrupted) info.restartInterrupted = true;
    if (wt) info.worktree = wt;
    insertSession.run(sid, JSON.stringify(info));
    if (queued) insertQueue.run(sid, JSON.stringify(queued));
  };

  const wtMergedMeta = { repoRoot: REPO_DIR, branch: 'yi/feat-merged', baseBranch: 'main', baseCommit, attached: false };
  const wtDirtyMeta = { repoRoot: REPO_DIR, branch: 'yi/feat-dirty', baseBranch: 'main', baseCommit, attached: false };

  // Protected sessions in demo-repo (3 total)
  save('s-pin', 'Pinned Release Checklist', REPO_DIR, { status: 'exited', daysAgo: 1, tool: 'claude', inp: 3400, out: 1200, pinned: true });
  save('s-queued', 'Queued Follow-up Task', REPO_DIR, {
    status: 'exited',
    daysAgo: 4,
    tool: 'codex',
    inp: 2100,
    out: 800,
    queued: [{ id: 'q1', text: 'continue after review', images: [] }],
  });
  save('s-interrupted', 'Restart Interrupted Run', REPO_DIR, {
    status: 'exited',
    daysAgo: 5,
    tool: 'claude',
    inp: 6000,
    out: 1500,
    interrupted: true,
  });

  // Normal idle Files session (not exited, included only in "All")
  save('s-files', 'Browse Demo Files', REPO_DIR, { status: 'idle', daysAgo: 0.1, tool: 'files' });

  // Recent exited session (1d ago)
  save('s-exited-recent', 'Fix SSH Reconnect Log', REPO_DIR, { status: 'exited', daysAgo: 1, tool: 'codex', inp: 10000, out: 2400 });

  // Two folded old sessions (> 3 days, exited/error) -> Show more (2)
  save('s-error-old', 'Old Build Failure Trace', REPO_DIR, { status: 'error', daysAgo: 5, tool: 'claude', inp: 3200, out: 900 });
  save('s-exited-old', 'Archive Migration Draft', REPO_DIR, { status: 'exited', daysAgo: 8, tool: 'codex', inp: 4000, out: 1200 });

  // Two exited sessions sharing clean+merged worktree (auto-grouped in .wt-group)
  save('wt-m-1', 'Refactor Rail Layout', WT_MERGED, { status: 'exited', daysAgo: 1.2, tool: 'claude', inp: 7000, out: 1800, wt: wtMergedMeta });
  save('wt-m-2', 'Add Rail Unit Tests', WT_MERGED, { status: 'exited', daysAgo: 1.3, tool: 'codex', inp: 5500, out: 1100, wt: wtMergedMeta });

  // One exited session in dirty worktree (directory must stay on disk!)
  save('wt-d-1', 'WIP Uncommitted Experiment', WT_DIRTY, { status: 'exited', daysAgo: 2, tool: 'claude', inp: 4100, out: 900, wt: wtDirtyMeta });

  // Unrelated directory session (recent so it stays visible; must never be touched!)
  save('other-1', 'Other Repo Session', OTHER_DIR, { status: 'exited', daysAgo: 0.5, tool: 'codex', inp: 1000, out: 500 });

  db.close();
}
log('seeded yi-agentd.db with 11 sessions across demo-repo + other-repo');

// 3) Launch real yi-web.exe + yi-agentd.exe in isolated YI_CONSOLE_HOME
const PORT = await freePort();
const BASE = `http://127.0.0.1:${PORT}`;
const webLog = [];

const web = spawn(
  path.join(BIN, 'yi-web.exe'),
  ['--listen', `127.0.0.1:${PORT}`, '--dist', path.join(SRC, 'app', 'dist'), '--data', path.join(RUN_DIR, 'web'), '--token', 'dev', '--yi-agentd-dir', BIN],
  {
    env: { ...process.env, YI_CONSOLE_HOME: YI_HOME },
    stdio: ['ignore', 'pipe', 'pipe'],
  },
);
web.stdout?.on('data', (d) => webLog.push(d.toString()));
web.stderr?.on('data', (d) => webLog.push(d.toString()));

async function waitWeb() {
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`${BASE}/`);
      if (r.ok) return;
    } catch {}
    await sleep(250);
  }
  throw new Error(`yi-web did not start on ${PORT}:\n${webLog.join('')}`);
}

const manifest = [];
async function saveShot(page, name) {
  await page.waitForTimeout(200);
  const outPath = path.join(OUT_DIR, name);
  const dlPath = path.join(DOWNLOAD_DIR, name);
  await page.screenshot({ path: outPath, animations: 'disabled' });
  const buf = await fs.readFile(outPath);
  const sha256 = crypto.createHash('sha256').update(buf).digest('hex');
  await fs.copyFile(outPath, dlPath);
  manifest.push({ name, bytes: buf.length, sha256: sha256.slice(0, 12), dlPath });
  log('shot:', name, buf.length);
}

let browser;
const pageErrors = [];
const wsRpcSent = [];

try {
  await waitWeb();
  log('yi-web ready at', BASE);

  browser = await chromium.launch({ channel: 'chrome', headless: true });
  const context = await browser.newContext({ viewport: { width: 1360, height: 860 }, deviceScaleFactor: 1.5 });
  await context.addInitScript(() => {
    localStorage.setItem('ui-lang', JSON.stringify('zh'));
    localStorage.setItem('ui-theme', JSON.stringify('light'));
    localStorage.setItem('side-prefs', JSON.stringify({ layout: 'project', staleDays: 3 }));
    // Clear any stale restore-last-view so local host opens cleanly
    localStorage.removeItem('last-view');
  });

  const page = await context.newPage();
  page.on('pageerror', (e) => pageErrors.push(String(e)));
  page.on('websocket', (ws) => {
    ws.on('framesent', (f) => {
      if (typeof f.payload !== 'string') return;
      try {
        const msg = JSON.parse(f.payload);
        if (msg.cmd === 'rpc' && msg.args?.method) {
          wsRpcSent.push({ method: msg.args.method, params: msg.args.params });
        }
      } catch {}
    });
  });

  await page.goto(`${BASE}/?token=dev`, { waitUntil: 'domcontentloaded' });
  // Click local host tile on the left rail if we landed on Home Inbox
  await page.waitForSelector('.nav-rail');
  const localRailBtn = page.locator('.nav-rail-scopes button.nav-rail-btn.is-host').first();
  await localRailBtn.waitFor({ state: 'visible', timeout: 20000 });
  await localRailBtn.click();
  await page.waitForSelector('.project.dir-group .project-toggle', { timeout: 20000 });

  // Locate demo-repo directory row
  const demoDirGroup = page.locator('.project.dir-group', { has: page.locator('.project-toggle', { hasText: 'demo-repo' }) });
  const demoDirToggle = demoDirGroup.locator('.project-toggle');
  await demoDirToggle.waitFor({ state: 'visible' });

  // --- Scenario 1: Verify Show more (2) parity & dirMenu counts ---
  const showMoreText = (await demoDirGroup.locator('.old-toggle').innerText()).trim();
  log('Scenario 1 showMoreText:', showMoreText);
  assert.equal(showMoreText, '显示更多 (2)', 'OldList must fold exactly 2 unprotected old sessions');

  await demoDirToggle.click({ button: 'right' });
  await page.waitForSelector('.ctx-menu');

  const menuRows = await page.locator('.ctx-menu button').evaluateAll((els) =>
    els.map((el) => ({
      label: el.querySelector('.grow')?.textContent?.trim() ?? '',
      hint: el.querySelector('.ctx-hint')?.textContent?.trim() ?? '',
      disabled: el.hasAttribute('disabled'),
    })),
  );
  log('Scenario 1 dirMenu items:', JSON.stringify(menuRows));
  const findMenu = (lbl) => menuRows.find((r) => r.label === lbl);
  assert.ok(findMenu('批量选择会话…'), 'dirMenu must have Select Sessions entry');
  assert.equal(findMenu('清理已退出的会话…')?.hint, '6', 'exited rule must match 6 unprotected exited/error sessions');
  assert.equal(findMenu('清理已折叠的旧会话…')?.hint, '2', 'foldedOld rule count must match Show more (2) 1:1');
  assert.equal(findMenu('全部会话…')?.hint, '10', 'all rule count must include all 10 demo-repo sessions');
  await saveShot(page, 'e2e-1-dir-menu-light.png');

  // --- Scenario 2: Stage 1 Entry A (Clean Folded Old Sessions) + Uncheck 1 + Confirm ---
  const wtProbeBeforeOld = wsRpcSent.filter((x) => x.method === 'git.worktreeDiskUsage').length;
  await page.locator('.ctx-menu button', { hasText: '清理已折叠的旧会话…' }).click();
  await page.waitForSelector('.bd-modal');

  const oldModalRows = await page.locator('.bd-modal .bd-row').count();
  assert.equal(oldModalRows, 2, 'foldedOld confirmation modal must list 2 old sessions');
  const oldModalText = await page.locator('.bd-modal').innerText();
  assert.ok(oldModalText.includes('5.2k tokens'), 'row must display real token usage badge');
  assert.ok(!oldModalText.includes('轮'), 'row must NOT display unreliable turn count');

  // Guard against global `input { width: 100% }` stretching checkboxes and pushing row text off-screen
  const layoutCheck = await page.locator('.bd-modal').evaluate((modal) => {
    const mr = modal.getBoundingClientRect();
    const selAllCb = modal.querySelector('.bd-select-all input[type="checkbox"]')?.getBoundingClientRect();
    const rowCb = modal.querySelector('.bd-row input[type="checkbox"]')?.getBoundingClientRect();
    const rowTitle = modal.querySelector('.bd-row-title')?.getBoundingClientRect();
    return {
      selAllCbW: selAllCb?.width ?? 999,
      rowCbW: rowCb?.width ?? 999,
      titleInsideModal: !!rowTitle && rowTitle.width > 40 && rowTitle.left >= mr.left && rowTitle.right <= mr.right,
    };
  });
  assert.ok(layoutCheck.selAllCbW <= 24, `select-all checkbox stretched: ${layoutCheck.selAllCbW}px`);
  assert.ok(layoutCheck.rowCbW <= 24, `row checkbox stretched: ${layoutCheck.rowCbW}px`);
  assert.ok(layoutCheck.titleInsideModal, 'modal row title must be visible inside modal bounds');

  // Verify lazy worktree probe did NOT fire for non-worktree candidates
  await sleep(300);
  const wtProbeAfterOld = wsRpcSent.filter((x) => x.method === 'git.worktreeDiskUsage').length;
  assert.equal(wtProbeAfterOld, wtProbeBeforeOld, 'must NOT call git.worktreeDiskUsage when no candidate has a managed worktree');

  // Uncheck Old Build Failure Trace so only Archive Migration Draft gets deleted
  await page.locator('.bd-modal .bd-row', { hasText: 'Old Build Failure Trace' }).click();
  assert.ok((await page.locator('.bd-modal .bd-foot .btn.danger').innerText()).includes('(1)'));
  await saveShot(page, 'e2e-2-confirm-modal-old-light.png');

  await page.locator('.bd-modal .bd-foot .btn.danger').click();
  await page.waitForSelector('.bd-modal', { state: 'detached' });
  await page.waitForFunction(() => {
    const btn = [...document.querySelectorAll('.old-toggle')].find((el) => el.textContent?.includes('显示更多'));
    return btn && btn.textContent?.includes('(1)');
  });
  log('Scenario 2 passed: deleted 1 old session, kept 1 unchecked old session');

  // --- Scenario 3: Stage 2 Inline Multi-Select + Worktree Tri-State + Live Worktree Reclaim + Stage 3 session.batchDelete ---
  await demoDirGroup.locator('.project-head').hover();
  const selectDirBtn = demoDirGroup.locator('.project-head-acts .project-act').first();
  await selectDirBtn.click();
  await page.waitForSelector('.batch-head');

  // Auto-expanded folded old section should reveal Old Build Failure Trace
  assert.equal(await page.locator('.batch-old-sep').count(), 1, 'batch mode must auto-expand folded old sessions');
  assert.equal(await page.locator('.batch-row', { hasText: 'Old Build Failure Trace' }).count(), 1);
  await saveShot(page, 'e2e-3a-inline-batch-empty-light.png');

  // Test tri-state checkbox on yi/feat-merged worktree group
  const wtGroup = page.locator('.wt-group', { hasText: 'yi/feat-merged' });
  const wtGroupCb = wtGroup.locator('.batch-wt-head input[type="checkbox"]');
  await wtGroup.locator('.batch-row', { hasText: 'Refactor Rail Layout' }).click();
  assert.equal(await wtGroupCb.evaluate((el) => el.indeterminate), true, 'checking 1 of 2 branch sessions must set indeterminate');
  assert.equal(await wtGroupCb.evaluate((el) => el.checked), false);

  // Click group header checkbox -> selects both branch sessions
  await wtGroup.locator('.batch-wt-head').click();
  assert.equal(await wtGroupCb.evaluate((el) => el.indeterminate), false);
  assert.equal(await wtGroupCb.evaluate((el) => el.checked), true, 'clicking group header selects all branch sessions');

  // Also check dirty worktree session & remaining old session -> total 4 selected
  await page.locator('.batch-row', { hasText: 'WIP Uncommitted Experiment' }).click();
  await page.locator('.batch-row', { hasText: 'Old Build Failure Trace' }).click();
  assert.ok((await page.locator('.batch-foot-bar .btn.danger').innerText()).includes('(4)'));
  await saveShot(page, 'e2e-3-inline-batch-select-light.png');

  // Switch to Dark theme to verify dark-mode styling on BatchDeleteModal + Worktree live tags!
  await page.evaluate(() => {
    localStorage.setItem('ui-theme', JSON.stringify('dark'));
    document.documentElement.setAttribute('data-theme', 'dark');
  });
  await page.locator('.batch-foot-bar .btn.danger').click();
  await page.waitForSelector('.bd-modal');

  // Wait for async git.worktreeDiskUsage probe to populate live reclaim/keep tags
  await page.waitForFunction(() => document.querySelector('.bd-modal')?.textContent?.includes('已合并，将回收'), null, {
    timeout: 15000,
  });
  const wtModalText = await page.locator('.bd-modal').innerText();
  assert.ok(wtModalText.includes('已合并，将回收'), 'clean+merged worktree with all bound sessions checked must show will-reclaim');
  assert.ok(wtModalText.includes('有未合并改动，保留目录'), 'dirty worktree must show unmerged-kept');
  assert.ok(wtModalText.includes('将自动回收 1 个已合并 Worktree'), 'footer must deduplicate shared worktree to count=1');
  await saveShot(page, 'e2e-4-confirm-modal-worktrees-dark.png');

  // Live reactivity test: uncheck 1 of 2 merged worktree sessions -> badge flips to shared-kept; re-check -> flips back!
  await page.locator('.bd-modal .bd-row', { hasText: 'Add Rail Unit Tests' }).click();
  assert.ok((await page.locator('.bd-modal').innerText()).includes('仍有 1 个会话保留'), 'unchecking 1 bound session must flip worktree badge to shared-kept');
  await page.locator('.bd-modal .bd-row', { hasText: 'Add Rail Unit Tests' }).click();
  assert.ok((await page.locator('.bd-modal').innerText()).includes('已合并，将回收'), 're-checking must restore will-reclaim badge');

  // Confirm batch delete of 4 sessions -> verify single session.batchDelete RPC over WebSocket + real disk reclamation!
  const batchRpcBefore = wsRpcSent.filter((x) => x.method === 'session.batchDelete').length;
  await page.locator('.bd-modal .bd-foot .btn.danger').click();
  await page.waitForSelector('.bd-modal', { state: 'detached' });
  await page.waitForSelector('.batch-head', { state: 'detached' });

  const batchRpcs = wsRpcSent.filter((x) => x.method === 'session.batchDelete');
  assert.equal(batchRpcs.length, batchRpcBefore + 1, 'deleting 4 sessions must use a single session.batchDelete RPC');
  assert.equal(batchRpcs.at(-1).params.sessionIds.length, 4, 'session.batchDelete must carry all 4 session IDs');
  log('Scenario 3 passed: single session.batchDelete RPC dispatched for 4 sessions');

  // Wait briefly for daemon worktree removal thread and assert real filesystem outcome
  for (let i = 0; i < 20 && (await exists(WT_MERGED)); i++) await sleep(150);
  assert.equal(await exists(WT_MERGED), false, 'clean+merged worktree directory must be reclaimed from disk');
  assert.equal(await exists(WT_DIRTY), true, 'dirty worktree directory must be preserved on disk');
  log('Verified real filesystem: wt-merged reclaimed, wt-dirty preserved');

  // --- Scenario 4: "All Sessions in Directory…" keeps protected sessions unchecked by default & warns if checked ---
  await demoDirToggle.click({ button: 'right' });
  await page.waitForSelector('.ctx-menu');
  await page.locator('.ctx-menu button', { hasText: '全部会话…' }).click();
  await page.waitForSelector('.bd-modal');

  const pinChecked = await page.locator('.bd-modal .bd-row', { hasText: 'Pinned Release Checklist' }).locator('input').isChecked();
  const qChecked = await page.locator('.bd-modal .bd-row', { hasText: 'Queued Follow-up Task' }).locator('input').isChecked();
  const intChecked = await page.locator('.bd-modal .bd-row', { hasText: 'Restart Interrupted Run' }).locator('input').isChecked();
  const recChecked = await page.locator('.bd-modal .bd-row', { hasText: 'Fix SSH Reconnect Log' }).locator('input').isChecked();
  assert.equal(pinChecked, false, 'pinned session must be unchecked by default in All rule');
  assert.equal(qChecked, false, 'queued session must be unchecked by default in All rule');
  assert.equal(intChecked, false, 'restartInterrupted session must be unchecked by default in All rule');
  assert.equal(recChecked, true, 'unprotected session must be checked by default in All rule');

  // Manually check pinned -> amber warning banner appears
  await page.locator('.bd-modal .bd-row', { hasText: 'Pinned Release Checklist' }).click();
  assert.equal(await page.locator('.bd-modal .bd-banner.warn').count(), 1, 'checking pinned session must show amber risk banner');
  await page.keyboard.press('Escape');
  await page.waitForSelector('.bd-modal', { state: 'detached' });
  log('Scenario 4 passed: All rule protects pinned/queued/interrupted by default and warns on manual opt-in');

  // Verify unrelated other-repo session is completely untouched
  assert.equal(await page.locator('.session-row', { hasText: 'Other Repo Session' }).count(), 1, 'other-repo session must stay intact');

  // --- Scenario 5: Mobile viewport (390x844) + sessionMenu "选择多个" + Android useBack LIFO unwinding ---
  await page.evaluate(() => {
    localStorage.setItem('ui-theme', JSON.stringify('light'));
    document.documentElement.setAttribute('data-theme', 'light');
  });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.waitForTimeout(200);
  await page.locator('.mobile-bar .icon-btn').first().click();
  await page.waitForSelector('.sidebar.open');

  // Open context menu on Fix SSH Reconnect Log (simulating mobile touch long-press)
  const targetRow = page.locator('.session-row', { hasText: 'Fix SSH Reconnect Log' });
  await targetRow.dispatchEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 160, clientY: 260 });
  await page.waitForSelector('.ctx-menu');
  const selectMultiBtn = page.locator('.ctx-menu button', { hasText: '选择多个' });
  assert.equal(await selectMultiBtn.count(), 1, 'mobile sessionMenu must expose Select Multiple');
  await selectMultiBtn.click();

  await page.waitForSelector('.batch-head');
  assert.ok((await page.locator('.batch-cnt-pill').innerText()).includes('1'), 'Select Multiple must pre-check the originating session');
  // Wait briefly if previous delete toast is still fading so the mobile sticky action bar is unobstructed in the screenshot
  await page.locator('.toast').waitFor({ state: 'detached', timeout: 5000 }).catch(() => {});
  await saveShot(page, 'e2e-5-mobile-batch-select.png');

  await page.locator('.batch-foot-bar .btn.danger').click();
  await page.waitForSelector('.bd-modal');
  await saveShot(page, 'e2e-6-mobile-confirm-modal.png');

  // Android back LIFO stack: 1) close modal -> 2) exit batch mode -> 3) close mobile sidebar drawer
  const back1 = await page.evaluate(() => window.__yiConsoleBack?.());
  assert.equal(back1, true);
  await page.waitForSelector('.bd-modal', { state: 'detached' });
  assert.equal(await page.locator('.batch-head').count(), 1, '1st Android back must close modal while keeping inline batch mode');

  const back2 = await page.evaluate(() => window.__yiConsoleBack?.());
  assert.equal(back2, true);
  await page.waitForSelector('.batch-head', { state: 'detached' });
  assert.equal(await page.locator('.sidebar.open').count(), 1, '2nd Android back must exit batch mode while keeping sidebar drawer open');

  const back3 = await page.evaluate(() => window.__yiConsoleBack?.());
  assert.equal(back3, true);
  await page.waitForSelector('.sidebar.open', { state: 'detached' });
  log('Scenario 5 passed: mobile Select Multiple + 3-step Android back LIFO unwinding verified');

  assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);
  await fs.writeFile(path.join(OUT_DIR, 'manifest.json'), JSON.stringify(manifest, null, 2));
  log('ALL E2E ASSERTIONS PASSED!', { screenshots: manifest.length, downloadsDir: DOWNLOAD_DIR });
} finally {
  if (browser) await browser.close().catch(() => {});
  try {
    web.kill();
  } catch {}
  // Shut down isolated yi-agentd spawned under YI_HOME so temp dir can be removed cleanly
  try {
    execFileSync(path.join(BIN, 'yi-agentd.exe'), ['stop'], {
      env: { ...process.env, YI_CONSOLE_HOME: YI_HOME },
      stdio: 'ignore',
      timeout: 5000,
    });
  } catch {}
}
