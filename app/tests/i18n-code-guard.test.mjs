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
const isTestOnlyRust = (r) => r.endsWith('/tests.rs') || r.endsWith('_tests.rs') || r.endsWith('/e2e.rs');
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

/**
 * Strips ONLY items annotated with `#[cfg(test)]` (including `mod tests { ... }`,
 * external `mod tests;`, test-only `fn`/`struct`/`const`/`use`, or struct fields),
 * properly handling Rust comments, strings, raw strings, and char literals while
 * preserving all subsequent production code and exact line numbers.
 */
function stripCfgTestItems(src) {
  const n = src.length;
  const out = src.split('');

  const skipLineComment = (i) => {
    const nl = src.indexOf('\n', i);
    return nl < 0 ? n : nl + 1;
  };
  const skipBlockComment = (i) => {
    let d = 1;
    i += 2;
    while (i < n && d > 0) {
      if (src[i] === '/' && src[i + 1] === '*') {
        d++;
        i += 2;
      } else if (src[i] === '*' && src[i + 1] === '/') {
        d--;
        i += 2;
      } else {
        i++;
      }
    }
    return i;
  };
  const skipString = (i) => {
    let p = i + 1;
    while (p < n) {
      if (src[p] === '\\') p += 2;
      else if (src[p] === '"') return p + 1;
      else p++;
    }
    return n;
  };
  const trySkipRawString = (i) => {
    let p = i;
    if ((src[p] === 'b' || src[p] === 'c') && src[p + 1] === 'r') p++;
    if (src[p] !== 'r') return -1;
    if (i > 0 && /[A-Za-z0-9_]/.test(src[i - 1])) return -1;
    p++;
    let hashes = 0;
    while (p < n && src[p] === '#') {
      hashes++;
      p++;
    }
    if (p >= n || src[p] !== '"') return -1;
    p++;
    const endSeq = '"' + '#'.repeat(hashes);
    const idx = src.indexOf(endSeq, p);
    return idx < 0 ? n : idx + endSeq.length;
  };
  const trySkipCharLit = (i) => {
    if (src[i] !== "'") return -1;
    if (i + 2 < n && src[i + 1] === '\\') {
      let p = i + 3;
      while (p < n && src[p] !== "'" && src[p] !== '\n') p++;
      return p < n && src[p] === "'" ? p + 1 : -1;
    }
    if (i + 2 < n && src[i + 2] === "'" && src[i + 1] !== '\n') return i + 3;
    return -1;
  };

  const cfgPositions = [];
  for (let i = 0; i < n; ) {
    const ch = src[i];
    if (ch === '/' && i + 1 < n) {
      if (src[i + 1] === '/') {
        i = skipLineComment(i);
        continue;
      }
      if (src[i + 1] === '*') {
        i = skipBlockComment(i);
        continue;
      }
    }
    if (ch === 'r' || ch === 'b' || ch === 'c') {
      const rs = trySkipRawString(i);
      if (rs >= 0) {
        i = rs;
        continue;
      }
    }
    if (ch === '"') {
      i = skipString(i);
      continue;
    }
    if (ch === "'") {
      const cl = trySkipCharLit(i);
      if (cl >= 0) {
        i = cl;
        continue;
      }
    }
    if (ch === '#' && src.startsWith('#[cfg(test)]', i)) {
      cfgPositions.push(i);
      i += '#[cfg(test)]'.length;
      continue;
    }
    i++;
  }

  for (const pos of cfgPositions) {
    if (out[pos] === ' ') continue;
    let j = pos + '#[cfg(test)]'.length;
    while (j < n) {
      while (j < n && /\s/.test(src[j])) j++;
      if (src[j] === '/' && src[j + 1] === '/') {
        j = skipLineComment(j);
        continue;
      }
      if (src[j] === '/' && src[j + 1] === '*') {
        j = skipBlockComment(j);
        continue;
      }
      if (src[j] === '#' && src[j + 1] === '[') {
        let d = 1;
        j += 2;
        while (j < n && d > 0) {
          if (src[j] === '"') j = skipString(j);
          else if (src[j] === '[') {
            d++;
            j++;
          } else if (src[j] === ']') {
            d--;
            j++;
          } else {
            j++;
          }
        }
        continue;
      }
      break;
    }

    const head = src.slice(j, j + 160);
    const isCommaTerminable =
      !/^(?:(?:pub(?:\s*\([^)]*\))?\s+)?(?:(?:async|unsafe|const|default)\s+|extern\s+(?:"[^"]*"\s+)?)*(?:(?:fn|mod|struct|enum|trait|impl|type|use|static|const|if|match|for|while|loop|let|return)\b|macro_rules!)|\{)/.test(
        head,
      );
    const trackAngles =
      isCommaTerminable ||
      /^(?:pub(?:\s*\([^)]*\))?\s+)?(?:(?:async|unsafe|const|default)\s+|extern\s+(?:"[^"]*"\s+)?)*(?:fn|struct|enum|trait|impl|type)\b/.test(
        head,
      );

    let db = 0;
    let dp = 0;
    let dk = 0;
    let da = 0;
    let sawBrace = false;
    let k = j;
    while (k < n) {
      const ch = src[k];
      if (ch === '/' && k + 1 < n) {
        if (src[k + 1] === '/') {
          k = skipLineComment(k);
          continue;
        }
        if (src[k + 1] === '*') {
          k = skipBlockComment(k);
          continue;
        }
      }
      if (ch === 'r' || ch === 'b' || ch === 'c') {
        const rs = trySkipRawString(k);
        if (rs >= 0) {
          k = rs;
          continue;
        }
      }
      if (ch === '"') {
        k = skipString(k);
        continue;
      }
      if (ch === "'") {
        const cl = trySkipCharLit(k);
        if (cl >= 0) {
          k = cl;
          continue;
        }
      }
      if (ch === '<' && trackAngles && !sawBrace && db === 0 && dp === 0 && dk === 0) {
        if (src[k + 1] !== '=' && src[k + 1] !== '<' && (k === 0 || src[k - 1] !== '<')) {
          da++;
        }
      } else if (ch === '>' && trackAngles && !sawBrace && db === 0 && dp === 0 && dk === 0 && da > 0) {
        if (src[k + 1] !== '=' && (k === 0 || (src[k - 1] !== '-' && src[k - 1] !== '='))) {
          da--;
        }
      } else if (ch === '{') {
        if (dp === 0 && dk === 0 && da === 0) sawBrace = true;
        db++;
      } else if (ch === '}') {
        if (db === 0) break;
        db--;
        if (sawBrace && db === 0 && dp === 0 && dk === 0) {
          k++;
          break;
        }
      } else if (ch === '(') {
        dp++;
      } else if (ch === ')') {
        if (dp === 0 && db === 0 && dk === 0) break;
        dp = Math.max(0, dp - 1);
      } else if (ch === '[') {
        dk++;
      } else if (ch === ']') {
        if (dk === 0 && db === 0 && dp === 0) break;
        dk = Math.max(0, dk - 1);
      } else if (ch === ';' && db === 0 && dp === 0 && dk === 0) {
        k++;
        break;
      } else if (ch === ',' && isCommaTerminable && db === 0 && dp === 0 && dk === 0 && da === 0 && !sawBrace) {
        k++;
        break;
      }
      k++;
    }
    for (let idx = pos; idx < Math.min(k, n); idx++) {
      if (out[idx] !== '\n') out[idx] = ' ';
    }
  }
  return out.join('');
}

function prodPart(relPath, content) {
  const norm = content.replace(/\r\n/g, '\n');
  if (relPath.endsWith('.rs')) {
    return stripCfgTestItems(norm);
  }
  return norm;
}

function cutExpr(txt, start) {
  let inStr = false;
  let esc = false;
  let depth = 0;
  const end = Math.min(txt.length, start + 800);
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
  test('stripCfgTestItems handles generic return types, where clauses, trailing-comma-less fields, and const-generic braces', () => {
    const sample = [
      '#[cfg(test)]',
      'pub(crate) fn session_usage(text: &str) -> HashMap<String, Usage> {',
      '    let _ = "TEST_ONLY_GENERIC_RET";',
      '}',
      '#[cfg(test)]',
      'pub(crate) fn with_where<F>(f: F) -> Result<Value>',
      'where',
      '    F: FnOnce(&str) -> Vec<(String, i32)>,',
      '{',
      '    let _ = "TEST_ONLY_WHERE";',
      '}',
      'pub struct Demo {',
      '    pub keep_a: u32,',
      '    #[cfg(test)]',
      '    pub test_buf: [u8; { 1 + 2 }],',
      '    #[cfg(test)]',
      '    pub test_last: HashMap<String, i32>',
      '}',
      '#[cfg(test)]',
      'fn const_generic_fn() -> Arr<{ 1 + 2 }> {',
      '    let _ = "TEST_ONLY_CONST_GENERIC";',
      '}',
      'pub fn prod_after() -> &\'static str { "PROD_SURVIVES" }',
    ].join('\n');

    const stripped = stripCfgTestItems(sample);
    assert.equal(stripped.split('\n').length, sample.split('\n').length, 'must preserve exact line numbers');
    assert.doesNotMatch(stripped, /TEST_ONLY_GENERIC_RET/);
    assert.doesNotMatch(stripped, /TEST_ONLY_WHERE/);
    assert.doesNotMatch(stripped, /TEST_ONLY_CONST_GENERIC/);
    assert.doesNotMatch(stripped, /test_buf/);
    assert.doesNotMatch(stripped, /test_last/);
    assert.match(stripped, /pub keep_a: u32,/);
    assert.match(stripped, /\}/);
    assert.match(stripped, /PROD_SURVIVES/);
  });

  test('no CJK characters in production source files, English locales, or internal docs', () => {
    const targets = [
      ...walk(path.join(REPO_ROOT, 'crates'), (r) => r.endsWith('.rs') && !isTestOnlyRust(r)),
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
      /(?:ErrorDetail::new\(\s*"([a-zA-Z0-9_.-]+)"|ErrorDetail\s*\{\s*key:\s*"([a-zA-Z0-9_.-]+)"|AppError::(?:i18n|busy|unsupported|unauthorized|forbidden|timeout|disconnected|conflict|already_exists|not_found|pairing_invalid|branch_not_merged)\(\s*"([a-zA-Z0-9_.-]+)"|AppError::coded\(\s*[^,;]{1,80},\s*"([a-zA-Z0-9_.-]+)"|\.with_key\(\s*"([a-zA-Z0-9_.-]+)"|HubCallError::coded\(\s*[^,;]{1,80},\s*"([a-zA-Z0-9_.-]+)"|HubCallError::i18n\(\s*"([a-zA-Z0-9_.-]+)"|UpdateError\(\s*"([a-zA-Z0-9_.-]+)"|emitError\(\s*"([a-zA-Z0-9_.-]+)"|wt_err_code\(\s*[^,;]{1,80},\s*"([a-zA-Z0-9_.-]+)"|wt_err\(\s*"([a-zA-Z0-9_.-]+)"|label_key:\s*Some\(\s*"([a-zA-Z0-9_.-]+)"|reserved_key:\s*"([a-zA-Z0-9_.-]+)")/g;

    const files = [
      ...walk(path.join(REPO_ROOT, 'crates'), (r) => r.endsWith('.rs') && !isTestOnlyRust(r)),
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
          ...[...expr.matchAll(/\.param(?:_cause|_detail)?\(\s*"([a-zA-Z0-9_]+)"/g)].map((x) => x[1]),
          ...[...expr.matchAll(/"([a-zA-Z0-9_]+)"\s+to\s+/g)].map((x) => x[1]),
        ]);
        if (m[0].includes('label_key:')) {
          const slice = txt.slice(m.index ?? 0, (m.index ?? 0) + 400);
          for (const x of slice.matchAll(/"([a-zA-Z0-9_]+)"\s*:/g)) passed.add(x[1]);
        }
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
