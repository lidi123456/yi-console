import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const APP_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const REPO_ROOT = path.resolve(APP_DIR, '..');

const read = (rel) => fs.readFileSync(path.join(REPO_ROOT, rel), 'utf8').replace(/\r\n/g, '\n');
const snakeToCamel = (s) => s.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());
const camelToSnake = (s) => s.replace(/([a-z0-9])([A-Z])/g, '$1_$2').toLowerCase();
const isTestOnlyRust = (r) => r.endsWith('/tests.rs') || r.endsWith('_tests.rs') || r.endsWith('/e2e.rs');

function bracketDelta(line) {
  let delta = 0;
  let inStr = false;
  let esc = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (inStr) {
      if (esc) esc = false;
      else if (ch === '\\') esc = true;
      else if (ch === '"') inStr = false;
    } else if (ch === '/' && line[i + 1] === '/') {
      break;
    } else if (ch === '"') {
      inStr = true;
    } else if (ch === '[') {
      delta++;
    } else if (ch === ']') {
      delta--;
    }
  }
  return delta;
}

/**
 * Strips ONLY items annotated with `#[cfg(test)]` (whether `mod tests { ... }`,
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

function extractBalanced(src, openIdx, openCh = '{', closeCh = '}') {
  let d = 0;
  let inStr = false;
  let esc = false;
  for (let i = openIdx; i < src.length; i++) {
    const ch = src[i];
    if (inStr) {
      if (esc) esc = false;
      else if (ch === '\\') esc = true;
      else if (ch === '"') inStr = false;
    } else if (ch === '/' && src[i + 1] === '/') {
      const nl = src.indexOf('\n', i);
      i = nl < 0 ? src.length : nl;
    } else if (ch === '/' && src[i + 1] === '*') {
      const end = src.indexOf('*/', i + 2);
      i = end < 0 ? src.length : end + 1;
    } else {
      if (ch === '"') inStr = true;
      else if (ch === openCh) d++;
      else if (ch === closeCh) {
        d--;
        if (d === 0) return src.slice(openIdx + 1, i);
      }
    }
  }
  return src.slice(openIdx + 1);
}

function walkFiles(dirRel, pred) {
  const root = path.join(REPO_ROOT, dirRel);
  const out = [];
  const skip = new Set(['target', 'node_modules', 'dist', 'gen', '.git']);
  (function walk(dir) {
    if (!fs.existsSync(dir)) return;
    for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
      if (skip.has(ent.name)) continue;
      const full = path.join(dir, ent.name);
      const rel = path.relative(REPO_ROOT, full).replace(/\\/g, '/');
      if (ent.isDirectory()) walk(full);
      else if (pred(rel)) out.push(rel);
    }
  })(root);
  return out.sort();
}

function parseProtoMethods() {
  const proto = stripCfgTestItems(read('crates/proto/src/lib.rs'));
  const m = proto.match(/pub mod methods \{/);
  assert.ok(m, 'crates/proto/src/lib.rs must contain pub mod methods');
  const body = extractBalanced(proto, m.index + m[0].length - 1);
  const byName = new Map();
  const byVal = new Map();
  for (const c of body.matchAll(/pub const (\w+):\s*&str\s*=\s*"([^"]+)";/g)) {
    byName.set(c[1], c[2]);
    if (!byVal.has(c[2])) byVal.set(c[2], []);
    byVal.get(c[2]).push(c[1]);
  }
  return { body, byName, byVal };
}

function parseRustStructsFromSource(rawSrc) {
  const src = stripCfgTestItems(rawSrc);
  const lines = src.split('\n');
  const out = new Map();
  for (let i = 0; i < lines.length; i++) {
    const attrs = [];
    let attrDepth = 0;
    let j = i;
    while (j < lines.length) {
      const trimmed = lines[j].trim();
      if (attrDepth > 0 || trimmed.startsWith('#[')) {
        attrs.push(trimmed);
        attrDepth = Math.max(0, attrDepth + bracketDelta(trimmed));
        j++;
        continue;
      }
      if (trimmed.startsWith('//') || trimmed === '') {
        j++;
        continue;
      }
      break;
    }
    const sm = j < lines.length && lines[j].trim().match(/^pub struct (\w+)\s*\{/);
    if (!sm) {
      i = Math.max(i, j);
      continue;
    }
    const name = sm[1];
    const attrStr = attrs.join(' ');
    const camel = attrStr.includes('rename_all = "camelCase"');
    const fields = new Map();
    let fattrs = [];
    let fattrDepth = 0;
    let k = j + 1;
    while (k < lines.length && lines[k].trim() !== '}') {
      const ls = lines[k].trim();
      if (fattrDepth > 0 || ls.startsWith('#[')) {
        fattrs.push(ls);
        fattrDepth = Math.max(0, fattrDepth + bracketDelta(ls));
      } else if (ls.startsWith('pub ')) {
        const fm = ls.match(/^pub (\w+):\s*([^,]+),?/);
        if (fm) {
          const fa = fattrs.join(' ');
          const ren = fa.match(/rename\s*=\s*"([^"]+)"/);
          const wire = ren ? ren[1] : camel ? snakeToCamel(fm[1]) : fm[1];
          fields.set(wire, {
            rust: fm[1],
            type: fm[2].trim(),
            canOmit: fa.includes('skip_serializing_if'),
            flatten: fa.includes('flatten'),
          });
        }
        fattrs = [];
      } else if (!ls.startsWith('//') && ls !== '') {
        fattrs = [];
      }
      k++;
    }
    out.set(name, fields);
    i = k;
  }
  return out;
}

function parseRustStructs(relPath) {
  return parseRustStructsFromSource(read(relPath));
}

function parseRustEventBodyVariants(protoSrc) {
  const proto = stripCfgTestItems(protoSrc);
  const ebStart = proto.match(/pub enum EventBody \{/);
  assert.ok(ebStart, 'Rust source must define pub enum EventBody');
  const ebBody = extractBalanced(proto, ebStart.index + ebStart[0].length - 1);

  const rustVars = new Map();
  const lines = ebBody.split('\n');
  for (let i = 0; i < lines.length; i++) {
    const s = lines[i].trim();
    const tup = s.match(/^(\w+)\((\w+)\),?$/);
    const emp = s.match(/^(\w+)\s*\{\s*\},?$/);
    const st = s.match(/^(\w+)\s*\{$/);
    if (tup || emp) {
      rustVars.set(camelToSnake((tup || emp)[1]), new Map());
    } else if (st) {
      const fields = new Map();
      let fattrs = [];
      let fattrDepth = 0;
      i++;
      while (i < lines.length && !/^\},?$/.test(lines[i].trim())) {
        const fsLine = lines[i].trim();
        if (fattrDepth > 0 || fsLine.startsWith('#[')) {
          fattrs.push(fsLine);
          fattrDepth = Math.max(0, fattrDepth + bracketDelta(fsLine));
        } else if (!fsLine.startsWith('//') && fsLine) {
          const fm = fsLine.match(/^(\w+):\s*([^,]+),?/);
          if (fm) {
            const fa = fattrs.join(' ');
            const ren = fa.match(/rename\s*=\s*"([^"]+)"/);
            const wire = ren ? ren[1] : snakeToCamel(fm[1]);
            fields.set(wire, { canOmit: fa.includes('skip_serializing_if') });
          }
          fattrs = [];
        }
        i++;
      }
      rustVars.set(camelToSnake(st[1]), fields);
    }
  }
  return rustVars;
}

function parseTsInterfaces(relPath) {
  const lines = read(relPath).split('\n');
  const out = new Map();
  for (let i = 0; i < lines.length; i++) {
    const im = lines[i].match(/^export interface (\w+)(?:\s+extends\s+(\w+))?\s*\{/);
    if (!im) continue;
    const name = im[1];
    let depth = (lines[i].match(/\{/g) || []).length - (lines[i].match(/\}/g) || []).length;
    const fields = new Map();
    let k = i + 1;
    while (k < lines.length && depth > 0) {
      if (depth === 1) {
        const s = lines[k].trim();
        if (!s.startsWith('//') && !s.startsWith('/*') && !s.startsWith('*') && !s.startsWith('[')) {
          const fm = s.match(/^(?:readonly\s+)?(?:'([^']+)'|"([^"]+)"|(\w+))(\?)?:\s*(.+?);?$/);
          if (fm) fields.set(fm[1] || fm[2] || fm[3], { optional: Boolean(fm[4]), type: fm[5].trim() });
        }
      }
      depth += (lines[k].match(/\{/g) || []).length - (lines[k].match(/\}/g) || []).length;
      k++;
    }
    out.set(name, { extends: im[2] || null, fields });
    i = k - 1;
  }
  return out;
}

describe('full-stack protocol & type-contract invariants', () => {
  test('0. parser self-tests: stripCfgTestItems and multi-line serde attributes', () => {
    const cfgSample = [
      '#[cfg(test)]',
      'pub(crate) fn session_usage(text: &str) -> HashMap<String, Usage> {',
      '    let _ = "STRIP_ME_GENERIC";',
      '}',
      '#[cfg(test)]',
      'pub(crate) fn usage_from_batches<F>(f: F) -> Result<Value>',
      'where',
      '    F: FnOnce(&str) -> Vec<(String, i32)>,',
      '{',
      '    let _ = "STRIP_ME_WHERE";',
      '}',
      'pub struct PartialCfg {',
      '    pub keep: u32,',
      '    #[cfg(test)]',
      '    pub buf: [u8; { 1 + 2 }],',
      '    #[cfg(test)]',
      '    pub last_only: HashMap<String, Vec<u8>>',
      '}',
      '#[cfg(test)]',
      'fn with_const_generic() -> Arr<{ 1 + 2 }> {',
      '    let _ = "STRIP_ME_CONST_GEN";',
      '}',
      '#[cfg(test)]',
      'macro_rules! test_only_macro { ($a:expr, $b:expr) => { "STRIP_ME_MACRO" }; }',
      'fn keep_fn(a: u32, #[cfg(test)] b: HashMap<String, u32>) {',
      '    let _ = ["KEEP_ELEM", #[cfg(test)] "STRIP_ELEM"];',
      '    if a < 10 { let _ = "KEEP_PROD"; }',
      '}',
    ].join('\n');
    const stripped = stripCfgTestItems(cfgSample);
    assert.equal(stripped.split('\n').length, cfgSample.split('\n').length, 'line count must stay intact');
    assert.doesNotMatch(stripped, /STRIP_ME_GENERIC/);
    assert.doesNotMatch(stripped, /STRIP_ME_WHERE/);
    assert.doesNotMatch(stripped, /STRIP_ME_CONST_GEN/);
    assert.doesNotMatch(stripped, /STRIP_ME_MACRO/);
    assert.doesNotMatch(stripped, /STRIP_ELEM/);
    assert.doesNotMatch(stripped, /\bbuf\b|\blast_only\b/);
    assert.match(stripped, /pub keep: u32,/);
    assert.match(stripped, /KEEP_ELEM/);
    assert.match(stripped, /KEEP_PROD/);

    const mlStructSrc = [
      '#[derive(',
      '    Debug,',
      '    Serialize',
      ')]',
      '#[serde(',
      '    rename_all = "camelCase"',
      ')]',
      'pub struct MultiLineDemo {',
      '    #[serde(',
      '        default,',
      '        deserialize_with = "deserialize_manifest_i18n",',
      '        skip_serializing_if = "HashMap::is_empty"',
      '    )]',
      '    pub i18n_map: HashMap<String, String>,',
      '    #[serde(',
      '        rename = "customWire"',
      '    )]',
      '    pub raw_name: String,',
      '}',
    ].join('\n');
    const parsedStructs = parseRustStructsFromSource(mlStructSrc);
    assert.ok(parsedStructs.has('MultiLineDemo'));
    const demoFields = parsedStructs.get('MultiLineDemo');
    assert.equal(demoFields.get('i18nMap')?.canOmit, true, 'must preserve multi-line skip_serializing_if');
    assert.equal(demoFields.get('customWire')?.canOmit, false, 'must preserve multi-line rename');

    const mlEnumSrc = [
      'pub enum EventBody {',
      '    DemoEvent {',
      '        #[serde(',
      '            default,',
      '            skip_serializing_if = "Option::is_none"',
      '        )]',
      '        opt_field: Option<String>,',
      '    },',
      '}',
    ].join('\n');
    const parsedVars = parseRustEventBodyVariants(mlEnumSrc);
    assert.equal(parsedVars.get('demo_event')?.get('optField')?.canOmit, true);
  });

  test('1. every proto::methods request constant is dispatched, every frontend rpc()/botCall() is in proto::methods, and compat downgrade is symmetric', () => {
    const { body: modBody, byName, byVal } = parseProtoMethods();
    assert.ok(byName.size >= 300, `expected >= 300 proto::methods constants, got ${byName.size}`);

    const serverFiles = fs.existsSync(path.join(REPO_ROOT, 'crates/yi-agentd/src/server.rs'))
      ? ['crates/yi-agentd/src/server.rs']
      : walkFiles('crates/yi-agentd/src/server', (r) => r.endsWith('.rs') && !isTestOnlyRust(r));
    assert.ok(serverFiles.length > 0, 'crates/yi-agentd/src/server must contain production Rust files');
    const server = serverFiles.map((f) => stripCfgTestItems(read(f))).join('\n');
    const botsCmd = stripCfgTestItems(read('crates/bots/src/engine/commands.rs'));
    const compat = stripCfgTestItems(read('crates/client/src/compat.rs'));

    // 1a. Every request constant in proto::methods is referenced in server.rs or bots/commands.rs
    const unhandled = [];
    for (const [name, val] of byName) {
      if (name.startsWith('EV_')) continue;
      const inSrv = new RegExp(`\\b${name}\\b`).test(server);
      const inBots = new RegExp(`\\bmethods::${name}\\b`).test(botsCmd);
      if (!inSrv && !inBots) unhandled.push(`${name} (${val})`);
    }
    assert.deepEqual(unhandled, [], `Unhandled proto::methods constants:\n${unhandled.join('\n')}`);

    // 1b. Every app/src rpc(), botCall(), and bots/connectors/interactions/tasks call() targets a registered proto::methods constant
    const unknownRpc = [];
    let checkedRpc = 0;
    let checkedBotCall = 0;
    const rpcRe = /\brpc(?:<(?:[^<>]|<[^<>]*>)*>)?\(\s*[^,]+,\s*['"]([^'"]+)['"]/g;
    const botCallRe = /\bbotCall(?:<(?:[^<>]|<[^<>]*>)*>)?\(\s*['"]([^'"]+)['"]/g;
    const domainCallRe = /\bcall(?:<(?:[^<>]|<[^<>]*>)*>)?\(\s*['"]((?:bots|connectors|interactions|tasks)\.[^'"]+)['"]/g;
    for (const rel of walkFiles('app/src', (r) => r.endsWith('.ts') || r.endsWith('.tsx'))) {
      const txt = read(rel);
      for (const m of txt.matchAll(rpcRe)) {
        checkedRpc++;
        if (!byVal.has(m[1])) unknownRpc.push(`${rel}: rpc(${m[1]})`);
      }
      for (const m of txt.matchAll(botCallRe)) {
        checkedBotCall++;
        if (!byVal.has(m[1])) unknownRpc.push(`${rel}: botCall(${m[1]})`);
      }
      for (const m of txt.matchAll(domainCallRe)) {
        checkedBotCall++;
        if (!byVal.has(m[1])) unknownRpc.push(`${rel}: call(${m[1]})`);
      }
    }
    assert.ok(checkedRpc >= 100, `expected >= 100 frontend rpc() calls, got ${checkedRpc}`);
    assert.ok(checkedBotCall >= 80, `expected >= 80 frontend botCall()/call() calls, got ${checkedBotCall}`);
    assert.deepEqual(unknownRpc, [], `Frontend rpc()/botCall() calls missing from proto::methods:\n${unknownRpc.join('\n')}`);

    // 1c. canonical_agent_method (v1->v2) and compat::downgrade_method (v2->v1) are exact inverses
    const canonBlock = modBody.match(/pub fn canonical_agent_method\([\s\S]*?\n    \}/)?.[0] ?? '';
    const downBlock = compat.match(/pub fn downgrade_method\([\s\S]*?\n\}/)?.[0] ?? '';
    const canon = new Map();
    for (const m of canonBlock.matchAll(/(\w+)\s*=>\s*\{?\s*(\w+)\s*\}?\s*,?/g)) {
      if (byName.has(m[1]) && byName.has(m[2])) canon.set(byName.get(m[1]), byName.get(m[2]));
    }
    const down = new Map();
    for (const m of downBlock.matchAll(/(?:methods::(\w+)|"([^"]+)")\s*=>\s*\{?\s*methods::(\w+)\s*\}?\s*,?/g)) {
      const k = m[1] ? byName.get(m[1]) : m[2];
      down.set(k, byName.get(m[3]));
    }
    assert.ok(canon.size >= 25, `expected >= 25 canonical_agent_method mappings, got ${canon.size}`);
    assert.ok(down.size >= 25, `expected >= 25 downgrade_method mappings, got ${down.size}`);
    for (const [v1, v2] of canon) {
      assert.equal(down.get(v2), v1, `compat::downgrade_method(${v2}) must invert canonical_agent_method(${v1})`);
    }
    for (const [v2, v1] of down) {
      assert.ok(byVal.has(v2), `compat::downgrade_method references non-existent proto method "${v2}"`);
      assert.equal(canon.get(v1), v2, `proto::canonical_agent_method(${v1}) must invert downgrade_method(${v2})`);
    }
  });

  test('2. EventBody variants, fields, and skip_serializing_if optionality match app/src/types.ts 1:1', () => {
    const types = read('app/src/types.ts');
    const rustVars = parseRustEventBodyVariants(read('crates/proto/src/lib.rs'));
    // HandoffPayload wire fields (crates/proto/src/agent.rs)
    rustVars.set(
      'handoff',
      new Map([
        ['sessionId', { canOmit: false }],
        ['agent', { canOmit: true }],
        ['tool', { canOmit: false }],
        ['acpAgentId', { canOmit: true }],
        ['to', { canOmit: false }],
      ]),
    );
    assert.ok(rustVars.size >= 30, `expected >= 30 EventBody variants, got ${rustVars.size}`);

    const tsVars = new Map();
    const parseChunkFields = (chunk) => {
      const clean = chunk.replace(/\/\*[\s\S]*?\*\//g, '').replace(/\/\/.*/g, '');
      const map = new Map();
      for (const fm of clean.matchAll(/(?:^|[;\n])\s*(\w+)(\?)?:\s*([^;]+)/g)) {
        if (fm[1] !== 'kind') map.set(fm[1], { optional: Boolean(fm[2]) });
      }
      return map;
    };
    for (const m of types.matchAll(/export type (\w+Event)\s*=\s*\{([\s\S]*?)\};/g)) {
      const km = m[2].match(/kind:\s*'([^']+)'/);
      if (km) tsVars.set(km[1], parseChunkFields(m[2]));
    }
    const ebTs = types.slice(types.indexOf('export type EventBody ='), types.indexOf('export type HubEvent'));
    let pos = 0;
    while (true) {
      const sub = ebTs.slice(pos);
      const km = sub.match(/\{\s*kind:\s*'([^']+)'/);
      if (!km) break;
      const openIdx = pos + km.index;
      const chunk = extractBalanced(ebTs, openIdx);
      tsVars.set(km[1], parseChunkFields(chunk));
      pos = openIdx + chunk.length + 2;
    }

    assert.deepEqual([...rustVars.keys()].sort(), [...tsVars.keys()].sort(), 'EventBody variant tags drifted');

    // Only documented client-injected field: Tauri hub_events.rs delta coalescing adds deltaSeqStart
    const CLIENT_INJECTED = new Set(['assistant_delta.deltaSeqStart', 'thinking_delta.deltaSeqStart']);
    const drifts = [];
    for (const [kind, rf] of rustVars) {
      const tf = tsVars.get(kind);
      for (const [f, info] of rf) {
        if (!tf.has(f)) drifts.push(`${kind}.${f}: missing in TS`);
        else if (info.canOmit && !tf.get(f).optional) drifts.push(`${kind}.${f}: Rust skip_serializing_if but TS required`);
      }
      for (const f of tf.keys()) {
        if (!rf.has(f) && !CLIENT_INJECTED.has(`${kind}.${f}`)) drifts.push(`${kind}.${f}: extra in TS`);
      }
    }
    assert.deepEqual(drifts, [], `EventBody field/optionality drift:\n${drifts.join('\n')}`);
  });

  test('3. core proto, notes & bots wire structs enforce field + skip_serializing_if optionality parity', () => {
    const pairs = [
      {
        rust: 'crates/proto/src/lib.rs',
        ts: 'app/src/types.ts',
        aliases: { HelloResult: 'Hello', ReviewMeta: 'ReviewSessionMeta', ClientMcp: 'SessionClientMcp' },
      },
      { rust: 'crates/proto/src/agent.rs', ts: 'app/src/types.ts', aliases: {} },
      { rust: 'crates/notes/src/types.rs', ts: 'app/src/notes.ts', aliases: {} },
      { rust: 'crates/bots/src/builtin/mod.rs', ts: 'app/src/bots.ts', aliases: {} },
      { rust: 'crates/bots/src/store.rs', ts: 'app/src/bots.ts', aliases: {} },
      { rust: 'crates/bots/src/ycp/protocol.rs', ts: 'app/src/bots.ts', aliases: { Attachment: 'BotAttachment' } },
    ];
    const drifts = [];
    let checkedStructs = 0;
    for (const { rust, ts, aliases } of pairs) {
      const rStructs = parseRustStructs(rust);
      const tIfaces = parseTsInterfaces(ts);
      for (const [rName, rFields] of rStructs) {
        const tName = aliases[rName] ?? rName;
        if (!tIfaces.has(tName)) continue;
        checkedStructs++;
        const ti = tIfaces.get(tName);
        const tFields = new Map(
          ti.extends && tIfaces.has(ti.extends) ? [...tIfaces.get(ti.extends).fields, ...ti.fields] : ti.fields,
        );
        for (const [wf, info] of rFields) {
          if (info.flatten) continue;
          if (!tFields.has(wf)) drifts.push(`${rName}.${wf} (${rust}) missing in ${ts}:${tName}`);
          else if (info.canOmit && !tFields.get(wf).optional) {
            drifts.push(`${rName}.${wf} has skip_serializing_if in ${rust} but is required in ${ts}:${tName}`);
          }
        }
        for (const tf of tFields.keys()) {
          if (!rFields.has(tf) && ![...rFields.values()].some((x) => x.flatten)) {
            drifts.push(`${ts}:${tName}.${tf} does not exist on ${rust}:${rName}`);
          }
        }
      }
    }
    assert.ok(checkedStructs >= 30, `expected >= 30 matched wire structs, got ${checkedStructs}`);
    assert.deepEqual(drifts, [], `Wire struct contract drift:\n${drifts.join('\n')}`);
  });

  test('4. every Rust/Kotlin structured error key (with balanced #[cfg(test)] stripping) & declarative UI key exists in EN/ZH locales with exact placeholders', () => {
    const flatten = (o, p = '', out = {}) => {
      for (const [k, v] of Object.entries(o)) {
        const nk = p ? `${p}.${k}` : k;
        if (v && typeof v === 'object' && !Array.isArray(v)) flatten(v, nk, out);
        else if (typeof v === 'string') out[nk] = v;
      }
      return out;
    };
    const ph = (s) => [...new Set([...s.matchAll(/\{\{\s*([a-zA-Z0-9_]+)\s*\}\}/g)].map((m) => m[1]))].sort();
    const enErr = flatten(JSON.parse(read('app/src/locales/en/errors.json')));
    const zhErr = flatten(JSON.parse(read('app/src/locales/zh/errors.json')));
    assert.deepEqual(Object.keys(enErr).sort(), Object.keys(zhErr).sort(), 'EN/ZH errors.json keys differ');
    for (const k of Object.keys(enErr)) {
      assert.deepEqual(ph(enErr[k]), ph(zhErr[k]), `EN/ZH placeholder mismatch for errors.${k}`);
    }

    const ctorRe =
      /(?:ErrorDetail::new\(\s*"([a-zA-Z0-9_.-]+)"|ErrorDetail\s*\{\s*key:\s*"([a-zA-Z0-9_.-]+)"|AppError::(?:i18n|busy|unsupported|unauthorized|forbidden|timeout|disconnected|conflict|already_exists|not_found|pairing_invalid|branch_not_merged)\(\s*"([a-zA-Z0-9_.-]+)"|AppError::coded\(\s*[^,;]{1,80},\s*"([a-zA-Z0-9_.-]+)"|\.with_key\(\s*"([a-zA-Z0-9_.-]+)"|HubCallError::coded\(\s*[^,;]{1,80},\s*"([a-zA-Z0-9_.-]+)"|HubCallError::i18n\(\s*"([a-zA-Z0-9_.-]+)"|UpdateError\(\s*"([a-zA-Z0-9_.-]+)"|emitError\(\s*"([a-zA-Z0-9_.-]+)"|wt_err_code\(\s*[^,;]{1,80},\s*"([a-zA-Z0-9_.-]+)"|wt_err\(\s*"([a-zA-Z0-9_.-]+)"|label_key:\s*Some\(\s*"([a-zA-Z0-9_.-]+)"|reserved_key:\s*"([a-zA-Z0-9_.-]+)")/g;

    const missingKeys = [];
    const missingParams = [];
    let checkedErrorKeys = 0;
    for (const rel of [
      ...walkFiles('crates', (r) => r.endsWith('.rs') && !isTestOnlyRust(r)),
      ...walkFiles('app/src-tauri/src', (r) => r.endsWith('.rs')),
      ...walkFiles('app/src-tauri/android', (r) => r.endsWith('.kt')),
    ]) {
      const txt = rel.endsWith('.rs') ? stripCfgTestItems(read(rel)) : read(rel);
      for (const m of txt.matchAll(ctorRe)) {
        const key = m.slice(1).find(Boolean);
        if (!key) continue;
        checkedErrorKeys++;
        const line = txt.slice(0, m.index).split('\n').length;
        if (!(key in enErr)) {
          missingKeys.push(`${rel}:${line}: ${key}`);
          continue;
        }
        const expected = ph(enErr[key]);
        if (expected.length === 0) continue;
        let d = 0;
        let inS = false;
        let esc = false;
        let end = Math.min(txt.length, m.index + 800);
        for (let i = m.index; i < end; i++) {
          const ch = txt[i];
          if (inS) {
            if (esc) esc = false;
            else if (ch === '\\') esc = true;
            else if (ch === '"') inS = false;
          } else if (ch === '"') inS = true;
          else if ('([{'.includes(ch)) d++;
          else if (')]}'.includes(ch)) d = Math.max(0, d - 1);
          else if (ch === ';' && d === 0) {
            end = i;
            break;
          }
        }
        const expr = txt.slice(m.index, end);
        const passed = new Set([
          ...[...expr.matchAll(/\.param(?:_cause|_detail)?\(\s*"([a-zA-Z0-9_]+)"/g)].map((x) => x[1]),
          ...[...expr.matchAll(/"([a-zA-Z0-9_]+)"\s+to\s+/g)].map((x) => x[1]),
        ]);
        if (m[0].includes('label_key:')) {
          for (const x of txt.slice(m.index, m.index + 400).matchAll(/"([a-zA-Z0-9_]+)"\s*:/g)) passed.add(x[1]);
        }
        const absent = expected.filter((p) => !passed.has(p));
        if (absent.length) missingParams.push(`${rel}:${line}: ${key} missing [${absent.join(', ')}]`);
      }
    }
    assert.ok(checkedErrorKeys >= 200, `expected >= 200 structured error key usages, got ${checkedErrorKeys}`);
    assert.deepEqual(missingKeys, [], `Missing error keys:\n${missingKeys.join('\n')}`);
    assert.deepEqual(missingParams, [], `Missing placeholder params:\n${missingParams.join('\n')}`);

    // Declarative AgentAuthSchema & ProviderAuthUiHints UI keys must exist in accounts.json (both en & zh)
    const enAcc = JSON.parse(read('app/src/locales/en/accounts.json'));
    const zhAcc = JSON.parse(read('app/src/locales/zh/accounts.json'));
    const badUiKeys = [];
    let checkedUiKeys = 0;
    for (const rel of [
      ...walkFiles('crates/yi-agentd/src/agents', (r) => r.endsWith('.rs')),
      'crates/client/src/compat.rs',
    ]) {
      const txt = stripCfgTestItems(read(rel));
      for (const m of txt.matchAll(
        /\b(?:oauth_label_key|api_key_label_key|isolation_chip_key|title_key|subtitle_key|terminal_title_key|terminal_step_key|terminal_note_key|hint_key|name_title_key|add_title_key|add_subtitle_key|empty_desc_key|import_placeholder_key):\s*(?:Some\()?"([^"]+)"/g,
      )) {
        checkedUiKeys++;
        if (!(m[1] in enAcc) || !(m[1] in zhAcc)) {
          const line = txt.slice(0, m.index).split('\n').length;
          badUiKeys.push(`${rel}:${line}: accounts.${m[1]}`);
        }
      }
    }
    assert.ok(checkedUiKeys >= 20, `expected >= 20 declarative auth UI keys, got ${checkedUiKeys}`);
    assert.deepEqual(badUiKeys, [], `Invalid AgentAuthSchema/ProviderAuthUiHints keys:\n${badUiKeys.join('\n')}`);
  });

  test('5. zero unkeyed AppError constructors in non-test Rust production code', () => {
    const skipString = (src, i) => {
      const n = src.length;
      let p = i + 1;
      while (p < n) {
        if (src[p] === '\\') p += 2;
        else if (src[p] === '"') return p + 1;
        else p++;
      }
      return n;
    };
    const trySkipRawString = (src, i) => {
      const n = src.length;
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
    const trySkipCharLit = (src, i) => {
      const n = src.length;
      if (src[i] !== "'") return -1;
      if (i + 2 < n && src[i + 1] === '\\') {
        let p = i + 3;
        while (p < n && src[p] !== "'" && src[p] !== '\n') p++;
        return p < n && src[p] === "'" ? p + 1 : -1;
      }
      if (i + 2 < n && src[i + 2] === "'" && src[i + 1] !== '\n') return i + 3;
      return -1;
    };
    const skipBalancedParens = (src, openIdx) => {
      const n = src.length;
      if (src[openIdx] !== '(') return -1;
      let depth = 0;
      for (let p = openIdx; p < n; ) {
        const ch = src[p];
        if (ch === 'r' || ch === 'b' || ch === 'c') {
          const rs = trySkipRawString(src, p);
          if (rs >= 0) {
            p = rs;
            continue;
          }
        }
        if (ch === '"') {
          p = skipString(src, p);
          continue;
        }
        if (ch === "'") {
          const cl = trySkipCharLit(src, p);
          if (cl >= 0) {
            p = cl;
            continue;
          }
        }
        if (ch === '(') {
          depth++;
        } else if (ch === ')') {
          depth--;
          if (depth === 0) return p + 1;
        }
        p++;
      }
      return -1;
    };
    const hasKeyedMethodChain = (src, startPos) => {
      const n = src.length;
      let p = startPos;
      while (p < n) {
        while (p < n && /\s/.test(src[p])) p++;
        if (src[p] !== '.') return false;
        p++;
        while (p < n && /\s/.test(src[p])) p++;
        const idStart = p;
        while (p < n && /[A-Za-z0-9_]/.test(src[p])) p++;
        if (p === idStart) return false;
        const method = src.slice(idStart, p);
        while (p < n && /\s/.test(src[p])) p++;
        if (src[p] !== '(') return false;
        if (method === 'with_key' || method === 'with_detail') return true;
        const next = skipBalancedParens(src, p);
        if (next < 0) return false;
        p = next;
      }
      return false;
    };
    const stripCommentsPreserveLines = (src) => {
      const n = src.length;
      const out = src.split('');
      for (let i = 0; i < n; ) {
        const ch = src[i];
        if (ch === '/' && src[i + 1] === '/') {
          const nl = src.indexOf('\n', i);
          const end = nl < 0 ? n : nl;
          for (let k = i; k < end; k++) out[k] = ' ';
          i = end;
          continue;
        }
        if (ch === '/' && src[i + 1] === '*') {
          let d = 1;
          let k = i + 2;
          while (k < n && d > 0) {
            if (src[k] === '/' && src[k + 1] === '*') {
              d++;
              k += 2;
            } else if (src[k] === '*' && src[k + 1] === '/') {
              d--;
              k += 2;
            } else {
              k++;
            }
          }
          for (let p = i; p < k; p++) {
            if (out[p] !== '\n') out[p] = ' ';
          }
          i = k;
          continue;
        }
        if (ch === 'r' || ch === 'b' || ch === 'c') {
          const rs = trySkipRawString(src, i);
          if (rs >= 0) {
            i = rs;
            continue;
          }
        }
        if (ch === '"') {
          i = skipString(src, i);
          continue;
        }
        if (ch === "'") {
          const cl = trySkipCharLit(src, i);
          if (cl >= 0) {
            i = cl;
            continue;
          }
        }
        i++;
      }
      return out.join('');
    };

    // Explicit allowlist for dynamic wire-error pass-through forwarders (which propagate remote
    // `errorCode` + optional `errorDetail` across process boundaries; note `clientmcp.rs` uses
    // `AppError { code, message, detail }` directly) and machine-to-machine YCP store validation:
    // - `crates/client/src/ipc_bridge.rs`: dynamic IPC WireResp forwarder (`app.with_detail(d)` on next line)
    // - `crates/bots/src/store.rs`: machine-to-machine YCP `outbox_nack` protocol validation
    const ALLOWLIST_MAX = new Map([
      ['crates/client/src/ipc_bridge.rs', 1],
      ['crates/bots/src/store.rs', 2],
    ]);

    const unkeyedRe = /\bAppError::(invalid_params|not_found|already_exists|conflict|branch_not_merged|new)\s*\(/g;
    const rawLitRe = /\bAppError\s*\{/g;

    const files = [
      ...walkFiles('crates', (r) => r.endsWith('.rs') && !isTestOnlyRust(r)),
      ...walkFiles('app/src-tauri/src', (r) => r.endsWith('.rs')),
    ];

    const violations = [];
    const perFile = new Map();
    for (const rel of files) {
      const txt = stripCommentsPreserveLines(stripCfgTestItems(read(rel)));
      for (const m of txt.matchAll(unkeyedRe)) {
        const afterArgs = skipBalancedParens(txt, m.index + m[0].length - 1);
        if (afterArgs >= 0 && hasKeyedMethodChain(txt, afterArgs)) {
          continue;
        }
        const line = txt.slice(0, m.index).split('\n').length;
        const list = perFile.get(rel) ?? [];
        list.push(`${rel}:${line}: AppError::${m[1]}(...)`);
        perFile.set(rel, list);
      }
      for (const m of txt.matchAll(rawLitRe)) {
        const before = txt.slice(Math.max(0, m.index - 32), m.index);
        if (/(?:\b(?:impl|struct|for|where)|->)\s*$/.test(before)) continue;
        const body = extractBalanced(txt, m.index + m[0].length - 1);
        if (/\bdetail\s*:\s*None\b/.test(body)) {
          const line = txt.slice(0, m.index).split('\n').length;
          violations.push(`${rel}:${line}: AppError { ..., detail: None }`);
        }
      }
    }

    for (const [rel, hits] of perFile) {
      const allowed = ALLOWLIST_MAX.get(rel) ?? 0;
      if (hits.length > allowed) {
        violations.push(...hits.map((h) => `${h} (file has ${hits.length}, allowed ${allowed})`));
      }
    }

    assert.deepEqual(
      violations,
      [],
      `Unkeyed AppError constructors in production Rust (use AppError::coded/i18n/busy/etc. with errors.json key):\n${violations.join('\n')}`,
    );
  });
});
