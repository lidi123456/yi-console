import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const APP_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const REPO_ROOT = path.resolve(APP_DIR, '..');

const CJK_RE = /[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\u3000-\u303f\uff00-\uffef]/;
const REF_RE = /\b(buzz|openbot|openclaw|superagent|agent-browser)\b/i;
const PH_RE = /\{\{\s*([a-zA-Z0-9_]+)\s*\}\}/g;

const SKIP_DIRS = new Set(['target', 'gen', 'node_modules', 'dist', '.git']);
const TEST_ONLY_RUST_FILES = new Set([
  'crates/yi-agentd/src/hub/tests.rs',
  'crates/yi-agentd/src/adapters/acp/tests.rs',
]);
const LEGAL_NOTICE_ALLOWLIST = new Set([
  'crates/browser/NOTICE',
  'crates/browser/src/lib.rs',
  'crates/browser/src/launch.rs',
  'crates/browser/src/snapshot.rs',
]);

function rel(p) {
  return path.relative(REPO_ROOT, p).replace(/\\/g, '/');
}

function walk(dir, pred) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    if (SKIP_DIRS.has(ent.name)) continue;
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) out.push(...walk(full, pred));
    else if (pred(rel(full), full)) out.push(full);
  }
  return out;
}

function flatten(obj, prefix = '', out = {}) {
  for (const [k, v] of Object.entries(obj)) {
    const nk = prefix ? `${prefix}.${k}` : k;
    if (v && typeof v === 'object' && !Array.isArray(v)) flatten(v, nk, out);
    else if (typeof v === 'string') out[nk] = v;
  }
  return out;
}

function placeholders(str) {
  return [...new Set([...str.matchAll(PH_RE)].map((m) => m[1]))].sort();
}

function prodPart(relPath, content) {
  if (relPath.endsWith('.rs')) {
    const idx = content.indexOf('#[cfg(test)]');
    return idx >= 0 ? content.slice(0, idx) : content;
  }
  return content;
}

function cutExpr(txt, start) {
  let inStr = false;
  let esc = false;
  let depth = 0;
  const end = Math.min(txt.length, start + 600);
  for (let i = start; i < end; i++) {
    const ch = txt[i];
    if (inStr) {
      if (esc) esc = false;
      else if (ch === '\\') esc = true;
      else if (ch === '"') inStr = false;
    } else {
      if (ch === '"') inStr = true;
      else if (ch === '(' || ch === '[' || ch === '{') depth++;
      else if (ch === ')' || ch === ']' || ch === '}') {
        if (depth > 0) depth--;
      } else if (ch === ';' && depth === 0) {
        return txt.slice(start, i);
      }
    }
  }
  return txt.slice(start, end);
}

describe('i18n and source hygiene guardrails', () => {
  test('no CJK characters in production source files, English locales, or internal docs', () => {
    const targets = [
      ...walk(path.join(REPO_ROOT, 'crates'), (r) => r.endsWith('.rs') && !TEST_ONLY_RUST_FILES.has(r)),
      ...walk(path.join(REPO_ROOT, 'app/src-tauri/src'), (r) => r.endsWith('.rs')),
      ...walk(
        path.join(REPO_ROOT, 'app/src-tauri/android'),
        (r) => (r.endsWith('.kt') || r.endsWith('.xml')) && !r.includes('/values-zh/'),
      ),
      path.join(REPO_ROOT, 'app/src-tauri/Info.ios.plist'),
      ...walk(
        path.join(REPO_ROOT, 'app/src'),
        (r) =>
          (r.endsWith('.ts') || r.endsWith('.tsx') || r.endsWith('.css') || r.endsWith('.json')) &&
          !r.includes('app/src/locales/zh/'),
      ),
      ...walk(path.join(REPO_ROOT, 'docs/internals'), (r) => r.endsWith('.md')),
      path.join(REPO_ROOT, 'AGENTS.md'),
    ].filter((p) => fs.existsSync(p));

    const hits = [];
    for (const file of targets) {
      const r = rel(file);
      const text = prodPart(r, fs.readFileSync(file, 'utf8'));
      const lines = text.split('\n');
      for (let i = 0; i < lines.length; i++) {
        if (CJK_RE.test(lines[i])) {
          hits.push(`${r}:${i + 1}: ${lines[i].trim().slice(0, 100)}`);
          if (hits.length >= 20) break;
        }
      }
      if (hits.length >= 20) break;
    }
    assert.deepEqual(hits, [], `Unexpected CJK characters found:\n${hits.join('\n')}`);
  });

  test('no competitor or external reference product names outside legal attribution headers', () => {
    const targets = [
      ...walk(path.join(REPO_ROOT, 'crates'), (r) => r.endsWith('.rs') || r.endsWith('NOTICE')),
      ...walk(path.join(REPO_ROOT, 'app/src'), (r) => r.endsWith('.ts') || r.endsWith('.tsx') || r.endsWith('.css') || r.endsWith('.json')),
      ...walk(path.join(REPO_ROOT, 'app/src-tauri/src'), (r) => r.endsWith('.rs')),
      ...walk(path.join(REPO_ROOT, 'app/src-tauri/android'), (r) => r.endsWith('.kt') || r.endsWith('.xml')),
      ...walk(path.join(REPO_ROOT, 'docs'), (r) => r.endsWith('.md')),
      path.join(REPO_ROOT, 'AGENTS.md'),
    ].filter((p) => fs.existsSync(p));

    const hits = [];
    for (const file of targets) {
      const r = rel(file);
      if (LEGAL_NOTICE_ALLOWLIST.has(r)) continue;
      const m = fs.readFileSync(file, 'utf8').match(REF_RE);
      if (m) hits.push(`${r}: matched "${m[0]}"`);
    }
    assert.deepEqual(hits, [], `Unexpected external reference mentions:\n${hits.join('\n')}`);
  });

  test('every Rust/Kotlin structured error key exists in EN/ZH errors.json with matching placeholders', () => {
    const enErr = flatten(JSON.parse(fs.readFileSync(path.join(APP_DIR, 'src/locales/en/errors.json'), 'utf8')));
    const zhErr = flatten(JSON.parse(fs.readFileSync(path.join(APP_DIR, 'src/locales/zh/errors.json'), 'utf8')));

    assert.deepEqual(Object.keys(enErr).sort(), Object.keys(zhErr).sort(), 'EN and ZH errors.json keys must match');
    for (const k of Object.keys(enErr)) {
      assert.deepEqual(placeholders(enErr[k]), placeholders(zhErr[k]), `Placeholder mismatch for errors.${k}`);
    }

    const ctorRe =
      /(?:ErrorDetail::new\(\s*"([a-zA-Z0-9_.-]+)"|AppError::(?:i18n|busy|unsupported|unauthorized|forbidden|timeout|disconnected|conflict|already_exists|not_found|pairing_invalid|branch_not_merged)\(\s*"([a-zA-Z0-9_.-]+)"|AppError::coded\(\s*[^,]+,\s*"([a-zA-Z0-9_.-]+)"|HubCallError::coded\(\s*[^,]+,\s*"([a-zA-Z0-9_.-]+)"|HubCallError::i18n\(\s*"([a-zA-Z0-9_.-]+)"|UpdateError\(\s*"([a-zA-Z0-9_.-]+)"|emitError\(\s*"([a-zA-Z0-9_.-]+)"|wt_err_code\(\s*[^,]+,\s*"([a-zA-Z0-9_.-]+)"|wt_err\(\s*"([a-zA-Z0-9_.-]+)"|label_key:\s*Some\(\s*"([a-zA-Z0-9_.-]+)"|reserved_key:\s*"([a-zA-Z0-9_.-]+)")/g;

    const files = [
      ...walk(path.join(REPO_ROOT, 'crates'), (r) => r.endsWith('.rs') && !TEST_ONLY_RUST_FILES.has(r)),
      ...walk(path.join(REPO_ROOT, 'app/src-tauri/src'), (r) => r.endsWith('.rs')),
      ...walk(path.join(REPO_ROOT, 'app/src-tauri/android'), (r) => r.endsWith('.kt')),
    ];

    const missing = [];
    const paramMissing = [];
    for (const file of files) {
      const r = rel(file);
      const txt = prodPart(r, fs.readFileSync(file, 'utf8'));
      for (const m of txt.matchAll(ctorRe)) {
        const key = m.slice(1).find(Boolean);
        if (!key) continue;
        if (!(key in enErr)) {
          missing.push(`${r}: ${key}`);
          continue;
        }
        const expected = placeholders(enErr[key]);
        if (expected.length === 0) continue;
        const expr = cutExpr(txt, m.index ?? 0);
        const passed = new Set([
          ...[...expr.matchAll(/\.param(?:_cause)?\(\s*"([a-zA-Z0-9_]+)"/g)].map((x) => x[1]),
          ...[...expr.matchAll(/"([a-zA-Z0-9_]+)"\s+to\s+/g)].map((x) => x[1]),
        ]);
        const absent = expected.filter((p) => !passed.has(p));
        if (absent.length > 0) {
          paramMissing.push(`${r}: ${key} missing params [${absent.join(', ')}]`);
        }
      }
    }

    assert.deepEqual(missing, [], `Error keys missing from errors.json:\n${missing.join('\n')}`);
    assert.deepEqual(paramMissing, [], `Error constructors missing placeholders:\n${paramMissing.join('\n')}`);
  });
});
