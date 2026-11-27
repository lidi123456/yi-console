// Full-stack Playwright + yi-agentd E2E verification for Phase 0 & Phase 1 audit fixes.
// Run on Windows after `cargo build -p yi-agentd -p yi-web` and `(cd app && npm run build)`.
// Isolated: YI_CONSOLE_HOME, yi-web --data, and test git repos live under RUN_DIR; ~/.yi-console is untouched.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import net from 'node:net';
import { createRequire } from 'node:module';
import path from 'node:path';

const PW_ROOT = process.env.PW_ROOT ?? 'D:\\agent-build\\tmp\\yce2e';
const require = createRequire(path.join(PW_ROOT, 'package.json'));
const { chromium } = require('playwright');

const SRC = process.env.SRC_DIR ?? 'D:\\agent-build\\yi-console-audit-fixes';
const BIN = process.env.BIN_DIR ?? 'D:\\agent-build\\target-yc-test\\debug';
const RUN_DIR = process.env.RUN_DIR ?? 'D:\\agent-build\\tmp\\phase1-e2e-run';
const DOWNLOAD_DIR = process.env.YI_DOWNLOAD_DIR ?? 'C:\\Users\\di3.li\\Downloads\\phase1-audit-fixes-e2e';
const OUT_DIR = path.join(RUN_DIR, 'shots');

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
  return execFileSync('git', ['-c', 'core.autocrlf=false', ...args], {
    cwd,
    encoding: 'utf8',
    env: { ...process.env, GIT_OPTIONAL_LOCKS: '0' },
  });
}

await fs.rm(RUN_DIR, { recursive: true, force: true });
await fs.mkdir(OUT_DIR, { recursive: true });
await fs.mkdir(DOWNLOAD_DIR, { recursive: true });

// Clear stale screenshots in DOWNLOAD_DIR from prior runs so manifest reflects only this run.
for (const entry of await fs.readdir(DOWNLOAD_DIR)) {
  if (entry.endsWith('.png')) await fs.rm(path.join(DOWNLOAD_DIR, entry), { force: true });
}

const repoDir = path.join(RUN_DIR, 'repo');
const wt2Dir = path.join(RUN_DIR, 'repo-wt2');
await fs.mkdir(repoDir, { recursive: true });

git(repoDir, ['init', '-b', 'main']);
git(repoDir, ['config', 'user.name', 'Audit Test']);
git(repoDir, ['config', 'user.email', 'audit@example.com']);

await fs.writeFile(path.join(repoDir, 'emoji.txt'), '😀🎉 alpha_target middle alpha_target\nsecond line\n', 'utf8');
await fs.writeFile(path.join(repoDir, 'bad-utf8.txt'), Buffer.from([0x63, 0x61, 0x66, 0xe9]));
await fs.writeFile(path.join(repoDir, 'conflict.txt'), 'initial content\n', 'utf8');
await fs.writeFile(path.join(repoDir, 'partial.txt'), 'line1\nline2\nline3\n', 'utf8');
await fs.writeFile(path.join(repoDir, 'hook-test.txt'), 'hook-v1\n', 'utf8');

git(repoDir, ['add', '.']);
git(repoDir, ['commit', '-m', 'initial fixtures']);
git(repoDir, ['worktree', 'add', '-b', 'wt-second', wt2Dir]);

const PORT = await freePort();
const BASE = `http://127.0.0.1:${PORT}`;
const webLog = [];

const web = spawn(
  path.join(BIN, 'yi-web.exe'),
  ['--listen', `127.0.0.1:${PORT}`, '--dist', path.join(SRC, 'app', 'dist'), '--data', path.join(RUN_DIR, 'web'), '--token', 'dev', '--yi-agentd-dir', BIN],
  {
    env: { ...process.env, YI_CONSOLE_HOME: path.join(RUN_DIR, 'yi') },
    stdio: ['ignore', 'pipe', 'pipe'],
  },
);
web.stdout?.on('data', (d) => webLog.push(d.toString()));
web.stderr?.on('data', (d) => webLog.push(d.toString()));

async function connectWs() {
  for (let i = 0; i < 60; i++) {
    try {
      const ws = new WebSocket(`ws://127.0.0.1:${PORT}/ws?token=dev`);
      await new Promise((res, rej) => {
        ws.onopen = res;
        ws.onerror = rej;
      });
      return ws;
    } catch {
      await sleep(250);
    }
  }
  throw new Error(`yi-web did not start on ${PORT}: ${webLog.join('')}`);
}

let ws;
const pending = new Map();
let nextId = 1;
const call = (cmd, args = {}) =>
  new Promise((res, rej) => {
    const id = nextId++;
    pending.set(id, { res, rej });
    ws.send(JSON.stringify({ id, cmd, args }));
  });
let hostId;
const rpc = (method, params = {}) => call('rpc', { hostId, method, params });

const manifest = [];
async function saveShot(page, name) {
  const outPath = path.join(OUT_DIR, name);
  const dlPath = path.join(DOWNLOAD_DIR, name);
  await page.screenshot({ path: outPath, animations: 'disabled' });
  const buf = await fs.readFile(outPath);
  const sha256 = crypto.createHash('sha256').update(buf).digest('hex');
  await fs.copyFile(outPath, dlPath);
  manifest.push({ name, bytes: buf.length, sha256, dlPath });
  log('saved screenshot', name, buf.length, sha256.slice(0, 12));
}

let sid;
try {
  ws = await connectWs();
  ws.onmessage = (m) => {
    const d = JSON.parse(m.data);
    if (d.event) return;
    const p = pending.get(d.id);
    if (!p) return;
    pending.delete(d.id);
    d.error ? p.rej(new Error(d.error)) : p.res(d.result);
  };

  for (let i = 0; i < 120; i++) {
    const { hosts } = await call('hosts.list');
    const local = hosts.find((h) => h.config.kind === 'local');
    if (local?.status.status === 'connected') {
      hostId = local.config.id;
      break;
    }
    await sleep(250);
  }
  assert.ok(hostId, 'local host connected');
  log('connected local host', hostId);

  // ---------- Part 1: Direct RPC verification of backend Phase 1 fixes ----------
  const conflictPath = path.join(repoDir, 'conflict.txt');
  const badUtf8Path = path.join(repoDir, 'bad-utf8.txt');

  // #42-PartB: fs.write must reject missing or non-string content without truncating
  await assert.rejects(rpc('fs.write', { path: conflictPath }), /content/i);
  await assert.rejects(rpc('fs.write', { path: conflictPath, content: null }), /content/i);
  assert.equal(await fs.readFile(conflictPath, 'utf8'), 'initial content\n');

  // #3: createOnly rejects existing; deleted-before-save rejects and does not resurrect
  await assert.rejects(rpc('fs.write', { path: conflictPath, content: 'overwrite\n', createOnly: true }), /已经存在/);
  const beforeDel = await rpc('fs.read', { path: conflictPath });
  assert.equal(beforeDel.content, 'initial content\n');
  await fs.rm(conflictPath);
  await assert.rejects(
    rpc('fs.write', {
      path: conflictPath,
      content: 'should not resurrect\n',
      expectModified: beforeDel.modified,
      expectSize: beforeDel.size,
    }),
    /被修改过/,
  );
  await assert.rejects(fs.stat(conflictPath));
  // Restore clean repo state so Changes tab stays clean for browser scenarios
  git(repoDir, ['checkout', '--', 'conflict.txt']);

  // #4: trailing invalid UTF-8 on complete file sets notUtf8: true, truncated: false
  const badRead = await rpc('fs.read', { path: badUtf8Path });
  assert.equal(badRead.notUtf8, true);
  assert.equal(badRead.truncated, false);
  assert.equal(badRead.binary, false);

  // #6: git.commit uses temporary GIT_INDEX_FILE so hook failure preserves partial staging
  await fs.writeFile(path.join(repoDir, 'partial.txt'), 'line1-staged\nline2\nline3\n', 'utf8');
  git(repoDir, ['add', 'partial.txt']);
  await fs.writeFile(path.join(repoDir, 'partial.txt'), 'line1-staged\nline2-unstaged\nline3\n', 'utf8');
  await fs.writeFile(path.join(repoDir, 'hook-test.txt'), 'hook-v2\n', 'utf8');

  const hookDir = path.join(repoDir, '.git', 'hooks');
  const hookPath = path.join(hookDir, 'pre-commit');
  await fs.mkdir(hookDir, { recursive: true });
  await fs.writeFile(hookPath, '#!/bin/sh\necho "blocked by test hook" >&2\nexit 1\n', 'utf8');
  await assert.rejects(rpc('git.commit', { cwd: repoDir, paths: ['hook-test.txt'], message: 'should fail hook' }));

  const cachedPartial = git(repoDir, ['diff', '--cached', '--', 'partial.txt']);
  const unstagedPartial = git(repoDir, ['diff', '--', 'partial.txt']);
  const cachedHookTest = git(repoDir, ['diff', '--cached', '--', 'hook-test.txt']);
  assert.match(cachedPartial, /\+line1-staged/);
  assert.doesNotMatch(cachedPartial, /line2-unstaged/);
  assert.match(unstagedPartial, /\+line2-unstaged/);
  assert.equal(cachedHookTest.trim(), '', 'failed commit must not leave hook-test.txt staged');

  await fs.rm(hookPath, { force: true });
  git(repoDir, ['reset', 'HEAD', '--', 'partial.txt']);
  git(repoDir, ['checkout', '--', 'partial.txt', 'hook-test.txt']);
  log('direct RPC checks (#3, #4, #6, #42-PartB) passed');

  // ---------- Part 2: Full-stack Browser Playwright E2E ----------
  const info = await rpc('session.create', { tool: 'files', cwd: repoDir });
  sid = info.id;

  const browser = await chromium.launch({
    executablePath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    headless: true,
  });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 1280, height: 860 },
      deviceScaleFactor: 2,
      locale: 'zh-CN',
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));

    await page.goto(`${BASE}/?token=dev`, { waitUntil: 'networkidle' });
    await page.locator('.session-row').first().click();
    await page.locator('.wp-views button[role="tab"]', { hasText: '搜索' }).waitFor({ state: 'visible' });

    // Scenario A (#24): UTF-16 Goto alignment after surrogate-pair emojis
    await page.locator('.wp-views button[role="tab"]', { hasText: '搜索' }).click();
    const searchInput = page.locator('.grep-inputs input').first();
    await searchInput.fill('alpha_target');
    await page.locator('.grep-hit').nth(1).waitFor({ state: 'visible' });
    await page.locator('.grep-hit').first().click();

    await page.locator('.cm-content').waitFor({ state: 'visible' });
    await page.locator('.cm-selectionBackground').first().waitFor({ state: 'visible' });

    const selAlignment = await page.evaluate(() => {
      const lineEl = document.querySelector('.cm-line');
      const selEl = document.querySelector('.cm-selectionBackground');
      if (!lineEl || !selEl) return null;
      const walker = document.createTreeWalker(lineEl, NodeFilter.SHOW_TEXT);
      let node;
      while ((node = walker.nextNode())) {
        const text = node.textContent || '';
        const idx = text.indexOf('alpha_target');
        if (idx >= 0) {
          const r = document.createRange();
          r.setStart(node, idx);
          r.setEnd(node, idx + 'alpha_target'.length);
          const target = r.getBoundingClientRect();
          const sel = selEl.getBoundingClientRect();
          return {
            lineText: lineEl.textContent,
            targetLeft: target.left,
            targetRight: target.right,
            selLeft: sel.left,
            selRight: sel.right,
            diffLeft: Math.abs(sel.left - target.left),
            diffRight: Math.abs(sel.right - target.right),
          };
        }
      }
      return null;
    });
    assert.ok(selAlignment, 'selection alignment metrics resolved');
    assert.ok(selAlignment.diffLeft < 3 && selAlignment.diffRight < 3, `UTF-16 goto selection misaligned: ${JSON.stringify(selAlignment)}`);
    log('Scenario A (#24 emoji goto) passed', selAlignment);
    await saveShot(page, '01-phase1-emoji-goto.png');

    // Scenario B (#2 + #23): Dirty draft overrides, stale replace disable, single-match replace, Ctrl+Z undo
    await page.locator('.cm-content').click();
    await page.keyboard.press('Control+End');
    await page.keyboard.type('edited_unsaved');
    await page.locator('.wp-actions button', { hasText: '保存' }).waitFor({ state: 'visible' });
    // Wait briefly so CodeEditor's 200ms debounce commits its typing state cleanly before single-match replace.
    await sleep(300);

    await page.locator('button.grep-rep-toggle').click();
    const repInput = page.locator('.grep-rep input');
    await repInput.waitFor({ state: 'visible' });
    await repInput.fill('BETA_REPL');
    await page.locator('.grep-hit ins', { hasText: 'BETA_REPL' }).nth(1).waitFor({ state: 'visible' });

    // Hover first hit so .grep-acts stays visible, then verify stale lock disables replace immediately on input change.
    const firstHit = page.locator('.grep-hit').first();
    await firstHit.hover();
    const singleReplaceBtn = firstHit.locator('.grep-acts button').first();
    const replaceAllBtn = page.locator('.grep-rep button').last();
    await singleReplaceBtn.waitFor({ state: 'visible' });

    await repInput.fill('BETA_REPL_X');
    assert.equal(await replaceAllBtn.isDisabled(), true, 'replace-all must disable while grep result is stale');
    assert.equal(await singleReplaceBtn.isDisabled(), true, 'single-match replace must disable while grep result is stale');

    await repInput.fill('BETA_REPL');
    await page.waitForFunction(() => {
      const btn = document.querySelector('.grep-rep button:last-child');
      return Boolean(btn && !btn.disabled);
    });
    await firstHit.hover();
    await singleReplaceBtn.click();

    await page.waitForFunction(() => {
      const text = document.querySelector('.cm-content')?.textContent || '';
      return text.includes('BETA_REPL middle alpha_target') && text.includes('edited_unsaved');
    });
    const afterSingleText = await page.locator('.cm-content').innerText();
    assert.ok(afterSingleText.includes('BETA_REPL middle alpha_target'));
    assert.ok(!afterSingleText.includes('BETA_REPL middle BETA_REPL'), 'only the selected match must be replaced');
    assert.ok(afterSingleText.includes('edited_unsaved'), 'unsaved draft edits on other lines must stay');

    // Let debounced dirty search refresh settle (1 remaining hit) before taking the screenshot.
    await page.waitForFunction(() => document.querySelectorAll('.grep-hit').length === 1);
    await saveShot(page, '02-phase1-dirty-single-replace.png');

    // Verify Ctrl+Z undoes the single-match replace (history stack preserved) and Ctrl+Y restores it.
    await page.locator('.cm-content').click();
    await page.keyboard.press('Control+z');
    await page.waitForFunction(() => {
      const text = document.querySelector('.cm-content')?.textContent || '';
      return text.includes('alpha_target middle alpha_target') && text.includes('edited_unsaved');
    });
    await page.keyboard.press('Control+y');
    await page.waitForFunction(() => {
      const text = document.querySelector('.cm-content')?.textContent || '';
      return text.includes('BETA_REPL middle alpha_target') && text.includes('edited_unsaved');
    });
    await sleep(300);
    log('Scenario B (#2 + #23 dirty single-match replace + undo) passed');

    // Scenario C (#1): Worktree switch prompts confirmDiscard() and Cancel preserves draft
    await page.locator('.wp-ctx-branch').click();
    await page.locator('.wp-bw-pop').waitFor({ state: 'visible' });
    await page.locator('.wp-bw-pop .wp-bw-item:not(.current-pin)', { hasText: 'wt-second' }).click();
    const dlg = page.locator('.dlg');
    await dlg.waitFor({ state: 'visible' });
    assert.match(await dlg.innerText(), /放弃.*emoji\.txt/);
    await sleep(200);
    await saveShot(page, '03-phase1-worktree-discard-confirm.png');
    await dlg.locator('.dlg-actions button', { hasText: '取消' }).click();
    await dlg.waitFor({ state: 'hidden' });
    assert.ok((await page.locator('.cm-content').innerText()).includes('BETA_REPL middle alpha_target'));
    log('Scenario C (#1 worktree confirmDiscard) passed');

    // Scenario D (#1): Disconnect keeps FilePanel mounted with offline banner & draft, reconnect saves cleanly
    await call('hosts.disconnect', { id: hostId });
    await page.locator('.wp-offline-banner').waitFor({ state: 'visible' });
    const saveBtn = page.locator('.wp-actions button', { hasText: '保存' });
    assert.equal(await saveBtn.isDisabled(), true, 'save button must disable while host is disconnected');
    const offlineText = await page.locator('.cm-content').innerText();
    assert.ok(offlineText.includes('BETA_REPL middle alpha_target') && offlineText.includes('edited_unsaved'));
    await saveShot(page, '04-phase1-offline-draft-preserved.png');

    await sleep(200);
    await call('hosts.connect', { id: hostId });
    await page.locator('.wp-offline-banner').waitFor({ state: 'hidden', timeout: 20000 });
    await page.waitForFunction(() => {
      const btns = [...document.querySelectorAll('.wp-actions button')];
      const b = btns.find((x) => x.textContent?.includes('保存'));
      return Boolean(b && !b.disabled);
    });
    const reconnectedText = await page.locator('.cm-content').innerText();
    assert.ok(reconnectedText.includes('BETA_REPL middle alpha_target') && reconnectedText.includes('edited_unsaved'));

    await saveBtn.click();
    await saveBtn.waitFor({ state: 'hidden', timeout: 10000 });
    const savedDisk = await fs.readFile(path.join(repoDir, 'emoji.txt'), 'utf8');
    assert.ok(savedDisk.includes('BETA_REPL middle alpha_target') && savedDisk.includes('edited_unsaved'));
    log('Scenario D (#1 disconnect draft preservation & reconnect save) passed');

    // Scenario E (#4): File with trailing invalid UTF-8 opens read-only
    await page.locator('.wp-views button[role="tab"]', { hasText: '文件' }).click();
    await page.locator('.wp-row[data-path$="bad-utf8.txt"]').click();
    await page.locator('.wp-actions', { hasText: '只读 · 不是 UTF-8 编码' }).waitFor({ state: 'visible' });
    await page.locator('.cm-content[contenteditable="false"]').waitFor({ state: 'visible' });
    await saveShot(page, '05-phase1-invalid-utf8-readonly.png');
    log('Scenario E (#4 invalid UTF-8 read-only) passed');

    assert.deepEqual(errors, [], `Browser page errors: ${errors.join('; ')}`);
    await ctx.close();
  } finally {
    await browser.close();
  }

  console.log('PASS phase1-audit-e2e');
  console.log('MANIFEST_JSON=' + JSON.stringify(manifest));
} finally {
  if (sid) {
    try {
      await rpc('session.kill', { sessionId: sid });
      await rpc('session.delete', { sessionId: sid });
    } catch {
      /* best effort */
    }
  }
  try {
    ws?.close();
  } catch {
    /* already closed */
  }
  try {
    execFileSync('taskkill', ['/T', '/F', '/PID', String(web.pid)], { stdio: 'ignore' });
  } catch {
    /* already exited */
  }
  try {
    const ps = `Get-CimInstance Win32_Process -Filter "Name='yi-agentd.exe'" | Where-Object { $_.ExecutablePath -like '${RUN_DIR}\\*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }`;
    execFileSync('powershell', ['-NoProfile', '-Command', ps], { stdio: 'ignore' });
  } catch {
    /* none */
  }
}
