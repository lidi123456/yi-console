// Full-stack Playwright + yi-agentd + yi-web E2E verification for Phase 2 audit fixes.
// Run on Windows after `cargo build -p yi-agentd -p yi-web` and `(cd app && npm run build)`.
// Isolated: YI_CONSOLE_HOME, yi-web --data, and test DB live under RUN_DIR; ~/.yi-console is untouched.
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
const RUN_DIR = process.env.RUN_DIR ?? 'D:\\agent-build\\tmp\\phase2-e2e-run';
const DOWNLOAD_DIR = process.env.YI_DOWNLOAD_DIR ?? 'C:\\Users\\di3.li\\Downloads\\phase2-audit-fixes-e2e';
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

// Seed yi-agentd.db before yi-web launches yi-agentd so Hub::restore loads deterministic sessions & events.
const dbPath = path.join(YI_HOME, 'yi-agentd.db');
const seedPy = `
import json, sqlite3, sys, time
db_path, cwd = sys.argv[1], sys.argv[2]
conn = sqlite3.connect(db_path)
conn.executescript("""
CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, info TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, ts INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY (session_id, seq));
""")
now = int(time.time() * 1000)
usage = {"inputTokens": 0, "outputTokens": 0, "cacheReadTokens": 0, "cacheWriteTokens": 0, "costUsd": 0.0, "credits": 0.0}

def save_session(sid, title, last_seq, tool="codex", status="exited", updated_at=now, parent_id=None, side_chat=False):
    info = {
        "id": sid,
        "tool": tool,
        "mode": "structured",
        "cwd": cwd,
        "title": title,
        "status": status,
        "externalId": None,
        "createdAt": now - 60000,
        "updatedAt": updated_at,
        "lastSeq": last_seq,
        "pendingPermissions": 0,
        "usage": usage,
    }
    if parent_id is not None:
        info["parentId"] = parent_id
    if side_chat:
        info["sideChat"] = True
    conn.execute("INSERT INTO sessions(id, info) VALUES (?, ?)", (sid, json.dumps(info)))

def add_ev(sid, seq, ts, body):
    conn.execute("INSERT INTO events(session_id, seq, ts, body) VALUES (?, ?, ?, ?)", (sid, seq, ts, json.dumps(body)))

# 1) Top-level session with needle + plain message
save_session("top-1", "Phase2 Main Thread", 12, updated_at=now - 2000)
for i in range(1, 11):
    add_ev("top-1", i, now - 30000 + i * 100, {"kind": "user_message", "text": f"older message {i}"})
add_ev("top-1", 11, now - 5000, {"kind": "user_message", "text": "find phase2_unique_needle in top session"})
add_ev("top-1", 12, now - 4000, {"kind": "assistant_text", "id": "m12", "text": "plain body only"})

# 2) 5 newer side-chat sessions carrying the same needle (SQL search must exclude them BEFORE LIMIT)
for k in range(1, 6):
    sid = f"side-{k}"
    save_session(sid, f"Hidden Side {k}", 1, updated_at=now - 1000 + k * 50, parent_id="top-1", side_chat=True)
    add_ev(sid, 1, now - 1000 + k * 50, {"kind": "user_message", "text": f"phase2_unique_needle inside child side {k}"})

# 3) Session for /clear catch-up & no-resurrection test
save_session("top-clear", "Phase2 Clear Session", 4, updated_at=now - 3000)
add_ev("top-clear", 1, now - 10000, {"kind": "user_message", "text": "pre_clear_alpha"})
add_ev("top-clear", 2, now - 9000, {"kind": "assistant_text", "id": "c2", "text": "pre_clear_reply"})
add_ev("top-clear", 3, now - 8000, {"kind": "user_message", "text": "pre_clear_beta"})
add_ev("top-clear", 4, now - 7000, {"kind": "assistant_text", "id": "c4", "text": "pre_clear_reply_2"})

# 4) Session for removal cleanup test
save_session("top-remove", "Phase2 Remove Me", 0, tool="files", status="idle", updated_at=now - 4000)

conn.commit()
conn.close()
`;
execFileSync('python', ['-c', seedPy, dbPath, WORK_DIR], { stdio: 'inherit' });
log('seeded yi-agentd.db');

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

function bridgeRpc(method, params) {
  return new Promise((resolve, reject) => {
    const child = spawn(path.join(BIN, 'yi-agentd.exe'), ['bridge', '--local'], {
      env: { ...process.env, YI_CONSOLE_HOME: YI_HOME },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    let out = '';
    let err = '';
    const timer = setTimeout(() => {
      try {
        child.kill();
      } catch {}
      reject(new Error(`bridgeRpc timeout for ${method}: ${err}`));
    }, 15000);
    child.stderr.on('data', (d) => {
      err += d.toString();
    });
    child.stdout.on('data', (d) => {
      out += d.toString();
      const nl = out.indexOf('\n');
      if (nl >= 0) {
        clearTimeout(timer);
        const line = out.slice(0, nl).trim();
        try {
          child.stdin.end();
          child.kill();
        } catch {}
        try {
          const resp = JSON.parse(line);
          if (resp.error) reject(new Error(resp.error.message || JSON.stringify(resp.error)));
          else resolve(resp.result);
        } catch (e) {
          reject(new Error(`bad bridge JSON: ${line} (${e.message})`));
        }
      }
    });
    child.on('error', (e) => {
      clearTimeout(timer);
      reject(e);
    });
    child.stdin.write(JSON.stringify({ id: 1, method, params }) + '\n');
  });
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

let shellSid;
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

  // Direct RPC sanity for #26: limit=1 must return top-1 even with 5 newer matching side chats, and "user_message" returns 0
  const searchTopOnly = await rpc('search.messages', { query: 'phase2_unique_needle', limit: 1 });
  assert.equal(searchTopOnly.length, 1);
  assert.equal(searchTopOnly[0].sessionId, 'top-1');
  const searchKeyOnly = await rpc('search.messages', { query: 'user_message', limit: 10 });
  assert.equal(searchKeyOnly.length, 0);

  // Create a live shell session for Scenario B (#19 terminal snapshot reconnect catch-up)
  const shellInfo = await rpc('session.create', { tool: 'shell', cwd: WORK_DIR, title: 'Phase2 Shell Term', cols: 80, rows: 24 });
  shellSid = shellInfo.id;

  const browser = await chromium.launch({
    executablePath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    headless: true,
    args: ['--disable-webgl', '--disable-webgl2'],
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
    await page.locator('.session-row', { hasText: 'Phase2 Main Thread' }).waitFor({ state: 'visible' });

    // Scenario A (#26): Global search excludes child sessions and JSON field names
    const sideSearch = page.locator('.side-pane-main .side-search input');
    await sideSearch.fill('user_message');
    await page.locator('button.search-msgs').click();
    const searchInput = page.locator('.search-box input');
    await searchInput.waitFor({ state: 'visible' });

    await searchInput.fill('user_message');
    await page.locator('.search-sum', { hasText: '没有找到' }).waitFor({ state: 'visible' });

    await searchInput.fill('phase2_unique_needle');
    await page.locator('.search-group').first().waitFor({ state: 'visible' });
    assert.equal(await page.locator('.search-group').count(), 1, 'only top-1 must match in global search');
    assert.match(await page.locator('.search-group').first().innerText(), /Phase2 Main Thread/);
    await saveShot(page, '01-phase2-global-search-clean.png');
    log('Scenario A (#26 global search) passed');
    await sideSearch.fill('');

    // Scenario B (#18 + #19): Disconnect host, generate terminal output on daemon, reconnect & catch up snapshot
    await page.locator('.session-row', { hasText: 'Phase2 Shell Term' }).click();
    await page.locator('.xterm-screen').waitFor({ state: 'visible' });
    let shellReady = false;
    for (let i = 0; i < 32; i++) {
      const initSub = await rpc('session.subscribe', { sessionId: shellSid, sinceSeq: 0 });
      if (initSub.terminal && initSub.terminal.length > 0) {
        shellReady = true;
        break;
      }
      await sleep(250);
    }
    assert.ok(shellReady, 'shell terminal prompt initialized before disconnect');

    await call('hosts.disconnect', { id: hostId });
    await page.locator('button.host-connect').waitFor({ state: 'visible' });

    await bridgeRpc('pty.input', {
      sessionId: shellSid,
      data: Buffer.from('echo PHASE2_RECONNECT_OK\r\n').toString('base64'),
    });
    let offlineCaught = false;
    for (let i = 0; i < 32; i++) {
      const bridgeSub = await bridgeRpc('session.subscribe', { sessionId: shellSid, sinceSeq: 0 });
      const text = Buffer.from(bridgeSub.terminal || '', 'base64').toString('utf8');
      if (text.includes('PHASE2_RECONNECT_OK')) {
        offlineCaught = true;
        break;
      }
      await sleep(250);
    }
    assert.ok(offlineCaught, 'daemon shell recorded PHASE2_RECONNECT_OK while UI disconnected');

    await call('hosts.connect', { id: hostId });
    await page.locator('button.host-connect').waitFor({ state: 'hidden', timeout: 20000 });
    await page.waitForFunction(
      () => (document.querySelector('.xterm-rows')?.textContent ?? '').includes('PHASE2_RECONNECT_OK'),
      { timeout: 10000 },
    );
    await sleep(200);

    const sub = await rpc('session.subscribe', { sessionId: shellSid, sinceSeq: 0 });
    const termText = Buffer.from(sub.terminal || '', 'base64').toString('utf8');
    assert.ok(termText.includes('PHASE2_RECONNECT_OK'), 'shell snapshot caught up offline PTY output');
    await saveShot(page, '02-phase2-reconnect-catchup.png');
    log('Scenario B (#18 + #19 reconnect terminal catch-up) passed');

    // Scenario C (#18 + #20): Open top-clear, disconnect, run session.clear via bridge, reconnect -> cleared & never resurrects
    await page.locator('.session-row', { hasText: 'Phase2 Clear Session' }).click();
    await page.locator('.msg-user', { hasText: 'pre_clear_alpha' }).waitFor({ state: 'visible' });
    assert.equal(await page.locator('.msg-user').count(), 2);

    await call('hosts.disconnect', { id: hostId });
    await page.locator('button.host-connect').waitFor({ state: 'visible' });

    await bridgeRpc('session.clear', { sessionId: 'top-clear' });
    await sleep(200);

    await call('hosts.connect', { id: hostId });
    await page.locator('button.host-connect').waitFor({ state: 'hidden', timeout: 20000 });
    await page.locator('.msg-user', { hasText: 'pre_clear_alpha' }).waitFor({ state: 'hidden', timeout: 10000 });
    assert.equal(await page.locator('.msg-user').count(), 0, 'cleared session must stay empty without resurrection');
    await saveShot(page, '03-phase2-clear-no-resurrect.png');
    log('Scenario C (#20 /clear no resurrection) passed');

    // Scenario D (#27): Open top-remove, delete it, verify clean removal & eviction with zero page errors
    const removeRow = page.locator('.session-row', { hasText: 'Phase2 Remove Me' });
    await removeRow.click();
    await page.locator('.file-panel').waitFor({ state: 'visible' });
    await rpc('session.delete', { sessionId: 'top-remove' });
    await removeRow.waitFor({ state: 'hidden', timeout: 10000 });
    await sleep(400);
    assert.equal(await page.locator('.toast-error').count(), 0, 'deleting an open session must not emit an error toast');
    assert.equal(await page.locator('.session-row', { hasText: 'Phase2 Remove Me' }).count(), 0);
    await saveShot(page, '04-phase2-session-removed-clean.png');
    log('Scenario D (#27 session removal cleanup) passed');

    assert.deepEqual(errors, [], `Browser page errors: ${errors.join('; ')}`);
    await ctx.close();
  } finally {
    await browser.close();
  }

  console.log('PASS phase2-audit-e2e');
  console.log('MANIFEST_JSON=' + JSON.stringify(manifest));
} finally {
  if (shellSid) {
    try {
      await rpc('session.kill', { sessionId: shellSid });
      await rpc('session.delete', { sessionId: shellSid });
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
