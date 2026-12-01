// Full-stack Playwright + yi-agentd + yi-web E2E verification for compaction interruption fixes.
// Run on Windows after `cargo build -p yi-agentd -p yi-web` and `(cd app && npm run build)`.
// Isolated: YI_CONSOLE_HOME, yi-web --data, fake-claude, and test DB live under RUN_DIR; ~/.yi-console is untouched.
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

const SRC = process.env.SRC_DIR ?? 'D:\\agent-build\\yi-console-compact-fix';
const BIN = process.env.BIN_DIR ?? 'D:\\agent-build\\target-compact-fix\\debug';
const RUN_DIR = process.env.RUN_DIR ?? 'D:\\agent-build\\tmp\\compact-e2e-run';
const DOWNLOAD_DIR = process.env.YI_DOWNLOAD_DIR ?? 'C:\\Users\\di3.li\\Downloads\\compact-interrupt-e2e';
const OUT_DIR = path.join(RUN_DIR, 'shots');
const YI_HOME = path.join(RUN_DIR, 'yi');
const WORK_DIR = path.join(RUN_DIR, 'work');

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

await fs.rm(RUN_DIR, { recursive: true, force: true });
await fs.mkdir(OUT_DIR, { recursive: true });
await fs.mkdir(YI_HOME, { recursive: true });
await fs.mkdir(WORK_DIR, { recursive: true });
await fs.mkdir(DOWNLOAD_DIR, { recursive: true });
for (const entry of await fs.readdir(DOWNLOAD_DIR)) {
  if (entry.endsWith('.png')) await fs.rm(path.join(DOWNLOAD_DIR, entry), { force: true });
}

// Write deterministic mock Claude CLI into RUN_DIR.
const fakeClaudeCmd = path.join(RUN_DIR, 'fake-claude.cmd');
const fakeClaudeMjs = path.join(RUN_DIR, 'fake-claude.mjs');

await fs.writeFile(
  fakeClaudeCmd,
  '@echo off\r\nnode "%~dp0fake-claude.mjs" "%1"\r\n',
  'utf8',
);

await fs.writeFile(
  fakeClaudeMjs,
  `import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';

if (process.argv[2] === '--version') {
  process.stdout.write('2.1.0 (Claude Code)\\n');
  process.exit(0);
}

const gateDir = path.dirname(process.argv[1]);
let inited = false;
let compacted = false;
let turnCounter = 0;
let activeCancel = null;

function emit(obj) {
  process.stdout.write(JSON.stringify(obj) + '\\n');
}

function userText(v) {
  const c = v?.message?.content;
  if (typeof c === 'string') return c;
  if (Array.isArray(c)) return c.map((b) => (typeof b?.text === 'string' ? b.text : '')).join('\\n');
  return '';
}

function pollGate(fileName, timeoutMs, onReady) {
  const gatePath = path.join(gateDir, fileName);
  const started = Date.now();
  let done = false;
  const timer = setInterval(() => {
    if (done) return;
    if (fs.existsSync(gatePath) || Date.now() - started >= timeoutMs) {
      done = true;
      clearInterval(timer);
      activeCancel = null;
      onReady();
    }
  }, 50);
  activeCancel = () => {
    if (done) return;
    done = true;
    clearInterval(timer);
    activeCancel = null;
  };
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (line) => {
  const s = line.trim();
  if (!s) return;
  let v;
  try {
    v = JSON.parse(s);
  } catch {
    return;
  }
  if (v.type === 'control_request') {
    const rid = v.request_id || '';
    const sub = v.request?.subtype || '';
    if (sub === 'initialize') {
      emit({
        type: 'control_response',
        response: {
          subtype: 'success',
          request_id: rid,
          response: {
            models: [
              {
                value: 'claude-opus-5-5',
                displayName: 'Opus 5.5',
                description: '',
                resolvedModel: 'claude-opus-5-5',
                supportsEffort: false,
                supportedEffortLevels: [],
              },
            ],
            commands: [
              { name: 'compact', description: 'Compact context', argumentHint: '' },
            ],
          },
        },
      });
    } else if (sub === 'get_context_usage') {
      emit({
        type: 'control_response',
        response: {
          subtype: 'success',
          request_id: rid,
          response: { percentage: compacted ? 24 : 85 },
        },
      });
    } else if (sub === 'interrupt') {
      if (activeCancel) activeCancel();
      emit({
        type: 'control_response',
        response: { subtype: 'success', request_id: rid, response: {} },
      });
      emit({
        type: 'result',
        subtype: 'error_during_execution',
        is_error: true,
        total_cost_usd: 0.01 * Math.max(1, turnCounter),
        usage: { input_tokens: 1000, output_tokens: 50 },
      });
    } else {
      emit({
        type: 'control_response',
        response: { subtype: 'success', request_id: rid, response: {} },
      });
    }
    return;
  }

  if (v.type === 'user') {
    turnCounter += 1;
    const text = userText(v);
    if (!inited) {
      inited = true;
      emit({
        type: 'system',
        subtype: 'init',
        session_id: 'fake-ext-' + process.pid,
        model: 'claude-opus-5-5',
        permissionMode: 'default',
      });
    }

    if (text.includes('TURN1_COMPACT')) {
      emit({
        type: 'assistant',
        parent_tool_use_id: null,
        message: { id: 'msg-t1', content: [{ type: 'text', text: '开始处理并触发自动压缩…' }] },
      });
      emit({ type: 'system', subtype: 'status', status: 'compacting' });
      activeCancel = () => {
        activeCancel = null;
      };
    } else if (text.includes('TURN2_NORMAL')) {
      const gateFile = text.includes('RESTART_TURN2') ? 'release-restart-turn2' : 'release-turn2';
      const toolId = 'tool-' + turnCounter;
      emit({
        type: 'assistant',
        parent_tool_use_id: null,
        message: {
          id: 'msg-t2a-' + turnCounter,
          content: [{ type: 'tool_use', id: toolId, name: 'Bash', input: { command: 'echo turn2-check' } }],
        },
      });
      pollGate(gateFile, 15000, () => {
        emit({
          type: 'user',
          parent_tool_use_id: null,
          message: {
            role: 'user',
            content: [{ type: 'tool_result', tool_use_id: toolId, content: 'turn2-ok', is_error: false }],
          },
        });
        emit({
          type: 'assistant',
          parent_tool_use_id: null,
          message: { id: 'msg-t2b-' + turnCounter, content: [{ type: 'text', text: '第二轮已完成，本次没有压缩。' }] },
        });
        emit({
          type: 'result',
          subtype: 'success',
          is_error: false,
          stop_reason: 'end_turn',
          total_cost_usd: 0.02 * turnCounter,
          usage: { input_tokens: 1200, output_tokens: 80 },
        });
      });
    } else if (text.includes('TURN3_COMPACT_DONE')) {
      emit({ type: 'system', subtype: 'status', status: 'compacting' });
      pollGate('release-turn3', 15000, () => {
        compacted = true;
        emit({ type: 'system', subtype: 'status', status: null });
        emit({
          type: 'system',
          subtype: 'compact_boundary',
          compact_metadata: {
            trigger: 'auto',
            pre_tokens: 172000,
            post_tokens: 41000,
            duration_ms: 14000,
          },
        });
        emit({
          type: 'assistant',
          parent_tool_use_id: null,
          message: { id: 'msg-t3', content: [{ type: 'text', text: '第三轮压缩已完成并继续执行。' }] },
        });
        emit({
          type: 'result',
          subtype: 'success',
          is_error: false,
          stop_reason: 'end_turn',
          total_cost_usd: 0.05,
          usage: { input_tokens: 1500, output_tokens: 100 },
        });
      });
    } else if (text.includes('TURN_HOLD_COMPACT')) {
      emit({ type: 'system', subtype: 'status', status: 'compacting' });
      activeCancel = () => {
        activeCancel = null;
      };
    }
  }
});
`,
  'utf8',
);

// Point Claude adapter to fake-claude.cmd and disable memory prompt injection.
await fs.writeFile(
  path.join(YI_HOME, 'settings.json'),
  JSON.stringify({
    tools: { claude: { command: fakeClaudeCmd } },
    memory: { enabled: false },
  }),
  'utf8',
);

// Seed yi-agentd.db with a daemon-restart interrupted compaction session (no turn_end).
const dbPath = path.join(YI_HOME, 'yi-agentd.db');
const db = new DatabaseSync(dbPath);
db.exec(`
  CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, info TEXT NOT NULL);
  CREATE TABLE IF NOT EXISTS events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, ts INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY (session_id, seq));
`);
{
  const now = Date.now();
  const usage = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 };
  const info = {
    id: 'sess-restart',
    tool: 'claude',
    mode: 'structured',
    cwd: WORK_DIR,
    title: 'Compact E2E Restart',
    status: 'exited',
    externalId: null,
    createdAt: now - 60000,
    updatedAt: now - 5000,
    lastSeq: 3,
    pendingPermissions: 0,
    usage,
  };
  db.prepare('INSERT INTO sessions(id, info) VALUES (?, ?)').run('sess-restart', JSON.stringify(info));
  const addEv = db.prepare('INSERT INTO events(session_id, seq, ts, body) VALUES (?, ?, ?, ?)');
  addEv.run('sess-restart', 1, now - 10000, JSON.stringify({ kind: 'user_message', text: '重启前的对话' }));
  addEv.run('sess-restart', 2, now - 8000, JSON.stringify({ kind: 'compact', phase: 'start' }));
  addEv.run('sess-restart', 3, now - 5000, JSON.stringify({ kind: 'interrupted', reason: 'restart' }));
}
db.close();
log('seeded yi-agentd.db and fake-claude');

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

async function sendPrompt(page, text) {
  const ta = page.locator('.composer-row textarea');
  await ta.waitFor({ state: 'visible' });
  await ta.fill(text);
  await ta.press('Enter');
}

const createdSessions = [];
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

  const mainInfo = await rpc('session.create', { tool: 'claude', cwd: WORK_DIR, title: 'Compact E2E Main' });
  createdSessions.push(mainInfo.id);
  const holdInfo = await rpc('session.create', { tool: 'claude', cwd: WORK_DIR, title: 'Compact E2E Hold' });
  createdSessions.push(holdInfo.id);

  const browser = await chromium.launch({
    executablePath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    headless: true,
    args: ['--disable-webgl', '--disable-webgl2'],
  });

  try {
    const errors = [];
    const ctx = await browser.newContext({
      viewport: { width: 1280, height: 860 },
      deviceScaleFactor: 2,
      locale: 'zh-CN',
    });
    const page = await ctx.newPage();
    page.on('pageerror', (e) => errors.push(e.message));
    await page.addInitScript(() => {
      localStorage.setItem('ui-lang', '"zh"');
      localStorage.setItem('ui-theme', '"light"');
    });

    await page.goto(`${BASE}/?token=dev`, { waitUntil: 'networkidle' });
    await page.locator('.session-row', { hasText: 'Compact E2E Main' }).waitFor({ state: 'visible' });

    // -------- Scenario 1: Turn 1 live compaction --------
    await page.locator('.session-row', { hasText: 'Compact E2E Main' }).click();
    await sendPrompt(page, 'TURN1_COMPACT');
    await page.locator('.compact-note .spinner').waitFor({ state: 'visible', timeout: 15000 });
    assert.equal(await page.locator('.compact-note').count(), 1);
    assert.match(await page.locator('.compact-note').first().innerText(), /正在压缩上下文/);
    assert.equal(await page.locator('.m-waiting').count(), 0, 'ModernWaiting suppressed during compacting tail');
    assert.equal(await page.locator('.typing').count(), 0, 'Waiting suppressed during compacting tail');
    await saveShot(page, '01-turn1-compacting.png');
    log('Scenario 1 (Turn 1 live compaction) passed');

    // -------- Scenario 2: Interrupt mid-compaction --------
    const stopBtn = page.locator('button.send-btn.stop');
    await stopBtn.waitFor({ state: 'visible', timeout: 10000 });
    await stopBtn.click();
    await page.waitForFunction(
      () => {
        const notes = [...document.querySelectorAll('.compact-note')];
        return (
          notes.length === 1 &&
          notes[0].textContent?.includes('上下文压缩未完成') &&
          document.querySelectorAll('.compact-note .spinner').length === 0
        );
      },
      null,
      { timeout: 15000 },
    );
    await page.locator('.attn-text', { hasText: '已中断' }).waitFor({ state: 'visible', timeout: 10000 });
    await saveShot(page, '02-turn1-interrupted.png');
    log('Scenario 2 (Interrupt mid-compaction) passed');

    // -------- Scenario 3 (Bug 1): Turn 2 running without compaction must NOT resurrect Turn 1 spinner --------
    await sendPrompt(page, 'TURN2_NORMAL');
    await page.locator('button.send-btn.stop').waitFor({ state: 'visible', timeout: 15000 });
    await page.waitForFunction(
      () => document.querySelectorAll('.act-group, .tl-tool').length > 0,
      null,
      { timeout: 15000 },
    );
    assert.equal(await page.locator('.compact-note').count(), 1);
    assert.match(await page.locator('.compact-note').first().innerText(), /上下文压缩未完成/);
    assert.equal(await page.locator('.compact-note .spinner').count(), 0, 'Turn 1 compact row must NOT spin in Turn 2');
    await saveShot(page, '03-turn2-running-no-zombie.png');
    await fs.writeFile(path.join(RUN_DIR, 'release-turn2'), 'go', 'utf8');
    await page.locator('.msg-assistant', { hasText: '第二轮已完成，本次没有压缩。' }).waitFor({ state: 'visible', timeout: 15000 });
    log('Scenario 3 (Bug 1: no zombie spinner during Turn 2) passed');

    // -------- Scenario 4 (Bug 2 & 3): Turn 3 compacts again in same Claude process --------
    await sendPrompt(page, 'TURN3_COMPACT_DONE');
    await page.waitForFunction(
      () => document.querySelectorAll('.compact-note').length === 2,
      null,
      { timeout: 15000 },
    );
    assert.match(await page.locator('.compact-note').nth(0).innerText(), /上下文压缩未完成/);
    assert.equal(await page.locator('.compact-note').nth(0).locator('.spinner').count(), 0);
    assert.match(await page.locator('.compact-note').nth(1).innerText(), /正在压缩上下文/);
    assert.equal(await page.locator('.compact-note').nth(1).locator('.spinner').count(), 1);
    assert.equal(await page.locator('.m-waiting').count(), 0);
    assert.equal(await page.locator('.typing').count(), 0);
    await saveShot(page, '04-turn3-compacting-again.png');

    await fs.writeFile(path.join(RUN_DIR, 'release-turn3'), 'go', 'utf8');
    await page.waitForFunction(
      () => {
        const notes = [...document.querySelectorAll('.compact-note')];
        return notes.length === 2 && notes[1].textContent?.includes('上下文已自动压缩');
      },
      null,
      { timeout: 15000 },
    );
    const turn1After = await page.locator('.compact-note').nth(0).innerText();
    const turn3After = await page.locator('.compact-note').nth(1).innerText();
    assert.match(turn1After, /上下文压缩未完成/, 'Turn 1 row must NOT be overwritten by Turn 3');
    assert.match(turn3After, /上下文已自动压缩/);
    assert.match(turn3After, /172k → 41k tokens/);
    assert.match(turn3After, /用时 14 秒/);
    await page.locator('.msg-assistant', { hasText: '第三轮压缩已完成并继续执行。' }).waitFor({ state: 'visible', timeout: 15000 });
    await saveShot(page, '05-turn3-compacted-done.png');
    log('Scenario 4 (Bug 2 & 3: same-process re-compaction + in-place replacement) passed');

    // -------- Scenario 5: Daemon restart interrupted compaction (no turn_end) --------
    await page.locator('.session-row', { hasText: 'Compact E2E Restart' }).click();
    await page.locator('.compact-note').first().waitFor({ state: 'visible', timeout: 15000 });
    assert.match(await page.locator('.compact-note').first().innerText(), /上下文压缩未完成/);
    assert.equal(await page.locator('.compact-note .spinner').count(), 0);

    await sendPrompt(page, 'RESTART_TURN2 TURN2_NORMAL');
    await page.locator('button.send-btn.stop').waitFor({ state: 'visible', timeout: 15000 });
    await page.waitForFunction(
      () => document.querySelectorAll('.act-group, .tl-tool').length > 0,
      null,
      { timeout: 15000 },
    );
    assert.match(await page.locator('.compact-note').first().innerText(), /上下文压缩未完成/);
    assert.equal(await page.locator('.compact-note .spinner').count(), 0, 'Daemon-restart compact row must NOT spin on resume');
    await saveShot(page, '06-restart-no-zombie.png');
    await fs.writeFile(path.join(RUN_DIR, 'release-restart-turn2'), 'go', 'utf8');
    await page.locator('.msg-assistant', { hasText: '第二轮已完成，本次没有压缩。' }).waitFor({ state: 'visible', timeout: 15000 });
    log('Scenario 5 (Daemon restart without turn_end) passed');

    // -------- Scenario 6: 30s wait hint + EN + Dark theme --------
    const clockCtx = await browser.newContext({
      viewport: { width: 1280, height: 860 },
      deviceScaleFactor: 2,
      locale: 'zh-CN',
    });
    const clockPage = await clockCtx.newPage();
    clockPage.on('pageerror', (e) => errors.push(e.message));
    await clockPage.clock.install();
    await clockPage.goto(`${BASE}/?token=dev`, { waitUntil: 'networkidle' });
    await clockPage.evaluate(() => {
      localStorage.setItem('ui-lang', '"zh"');
      localStorage.setItem('ui-theme', '"light"');
    });
    await clockPage.reload({ waitUntil: 'networkidle' });
    await clockPage.locator('.session-row', { hasText: 'Compact E2E Hold' }).click();

    await sendPrompt(clockPage, 'TURN_HOLD_COMPACT');
    await clockPage.locator('.compact-note .spinner').waitFor({ state: 'visible', timeout: 15000 });
    await clockPage.clock.fastForward(35500);
    await clockPage.locator('.compact-note-hint').waitFor({ state: 'visible', timeout: 10000 });
    const zhHintRow = await clockPage.locator('.compact-note').first().innerText();
    assert.match(zhHintRow, /3[456]秒/);
    assert.match(zhHintRow, /上下文较大时可能需要 1–2 分钟，中断后下次继续会重新压缩/);
    assert.equal(await clockPage.locator('.m-waiting').count(), 0);
    await saveShot(clockPage, '07-compacting-wait-hint-35s.png');

    await clockPage.evaluate(() => {
      localStorage.setItem('ui-lang', '"en"');
      localStorage.setItem('ui-theme', '"dark"');
    });
    await clockPage.reload({ waitUntil: 'networkidle' });
    await clockPage.locator('.session-row', { hasText: 'Compact E2E Hold' }).click();
    await clockPage.locator('.compact-note .spinner').waitFor({ state: 'visible', timeout: 15000 });
    await clockPage.clock.fastForward(35500);
    await clockPage.locator('.compact-note-hint').waitFor({ state: 'visible', timeout: 10000 });
    const enDarkHintRow = await clockPage.locator('.compact-note').first().innerText();
    assert.match(enDarkHintRow, /Compacting context…\s*3[456]s/);
    assert.match(enDarkHintRow, /Large contexts may take 1–2 minutes; interrupting will re-trigger compaction next time/);
    assert.equal(await clockPage.evaluate(() => document.documentElement.dataset.theme), 'dark');
    await saveShot(clockPage, '08-dark-en-wait-hint.png');
    log('Scenario 6 (30s wait hint + EN + Dark theme) passed');

    await clockCtx.close();
    assert.deepEqual(errors, [], `Browser page errors: ${errors.join('; ')}`);
    await ctx.close();
  } finally {
    await browser.close();
  }

  console.log('PASS compact-interrupt-e2e');
  console.log('MANIFEST_JSON=' + JSON.stringify(manifest));
} finally {
  for (const sid of [...createdSessions, 'sess-restart']) {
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
