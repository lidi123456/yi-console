import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';

const appDir = path.resolve(import.meta.dirname, '..');
const stylesEntryPath = path.join(appDir, 'src', 'styles.css');
const stylesDir = path.join(appDir, 'src', 'styles');

/** Strip block comments while preserving line structure where unneeded. */
function stripComments(css) {
  let out = '';
  let inComment = false;
  let inStr = null;
  for (let i = 0; i < css.length; i++) {
    const ch = css[i];
    const nxt = css[i + 1] ?? '';
    if (inComment) {
      if (ch === '*' && nxt === '/') {
        inComment = false;
        i++;
      }
      continue;
    }
    if (inStr) {
      out += ch;
      if (ch === '\\' && i + 1 < css.length) {
        out += nxt;
        i++;
        continue;
      }
      if (ch === inStr) inStr = null;
      continue;
    }
    if (ch === '/' && nxt === '*') {
      inComment = true;
      i++;
      continue;
    }
    if (ch === '"' || ch === "'") {
      inStr = ch;
    }
    out += ch;
  }
  return out;
}

function splitTopSelectors(hdr) {
  const out = [];
  let cur = '';
  let parens = 0;
  for (const ch of hdr) {
    if (ch === '(') parens++;
    else if (ch === ')') parens--;
    if (ch === ',' && parens === 0) {
      const s = cur.trim();
      if (s) out.push(s);
      cur = '';
    } else {
      cur += ch;
    }
  }
  const tail = cur.trim();
  if (tail) out.push(tail);
  return out;
}

function parseDecls(body) {
  const decls = {};
  for (const part of body.split(';')) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const colon = trimmed.indexOf(':');
    assert.ok(colon > 0, `Malformed CSS declaration: ${trimmed}`);
    const prop = trimmed.slice(0, colon).trim();
    const val = trimmed.slice(colon + 1).trim().replace(/\s+/g, ' ');
    decls[prop] = val;
  }
  return decls;
}

function parseRules(cleanCss, ctx = [], file = '') {
  const rules = [];
  let depth = 0;
  let hdr = '';
  let body = '';
  let inStr = null;
  for (let i = 0; i < cleanCss.length; i++) {
    const ch = cleanCss[i];
    const nxt = cleanCss[i + 1] ?? '';
    if (inStr) {
      if (depth > 0) body += ch;
      else hdr += ch;
      if (ch === '\\' && i + 1 < cleanCss.length) {
        if (depth > 0) body += nxt;
        else hdr += nxt;
        i++;
        continue;
      }
      if (ch === inStr) inStr = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      inStr = ch;
      if (depth > 0) body += ch;
      else hdr += ch;
      continue;
    }
    if (depth === 0) {
      if (ch === '{') {
        depth = 1;
        body = '';
      } else if (ch === ';') {
        hdr = '';
      } else if (ch === '}') {
        assert.fail(`Unexpected closing brace in ${file}`);
      } else {
        hdr += ch;
      }
    } else {
      if (ch === '{') {
        depth++;
        body += ch;
      } else if (ch === '}') {
        depth--;
        assert.ok(depth >= 0, `Negative brace depth in ${file}`);
        if (depth === 0) {
          const normHdr = hdr.replace(/\s+/g, ' ').trim();
          if (normHdr.startsWith('@media') || normHdr.startsWith('@container') || normHdr.startsWith('@supports')) {
            rules.push(...parseRules(body, [...ctx, normHdr], file));
          } else if (!normHdr.startsWith('@keyframes')) {
            rules.push({ ctx, hdr: normHdr, decls: parseDecls(body), file });
          }
          hdr = '';
          body = '';
        } else {
          body += ch;
        }
      } else {
        body += ch;
      }
    }
  }
  assert.equal(depth, 0, `Unclosed brace in ${file}`);
  return rules;
}

function readStyleManifest() {
  const entry = stripComments(fs.readFileSync(stylesEntryPath, 'utf8'));
  const statements = entry
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean);
  const imports = statements.map((stmt) => {
    const m = /^\@import\s+['"]\.\/styles\/([^'"]+\.css)['"];$/.exec(stmt);
    assert.ok(m, `styles.css must only contain ordered @import './styles/<name>.css'; statements (found: ${stmt})`);
    return m[1];
  });
  return imports;
}

describe('CSS layer structure and cascade guardrails', () => {
  test('styles.css imports every file in src/styles/ uniquely with balanced braces', () => {
    const imports = readStyleManifest();
    assert.ok(imports.length >= 20);
    assert.equal(new Set(imports).size, imports.length, 'Duplicate @import entries in styles.css');

    const diskFiles = fs.readdirSync(stylesDir).filter((f) => f.endsWith('.css')).sort();
    assert.deepEqual([...imports].sort(), diskFiles, 'Mismatch between @import manifest and app/src/styles/*.css files');

    for (const file of imports) {
      const full = path.join(stylesDir, file);
      const raw = fs.readFileSync(full, 'utf8');
      parseRules(stripComments(raw), [], file);
    }
  });

  test('all prefers-color-scheme: dark rules keep exact parity with :root[data-theme="dark"]', () => {
    const imports = readStyleManifest();
    const darkMedia = new Map();
    const darkAttr = new Map();

    for (const file of imports) {
      const raw = fs.readFileSync(path.join(stylesDir, file), 'utf8');
      const rules = parseRules(stripComments(raw), [], file);
      for (const r of rules) {
        const isDarkMedia = r.ctx.some((c) => c.includes('prefers-color-scheme: dark'));
        for (const sel of splitTopSelectors(r.hdr)) {
          if (isDarkMedia && sel.startsWith(":root:not([data-theme='light'])")) {
            const norm = sel.replace(":root:not([data-theme='light'])", 'DARK_ROOT');
            darkMedia.set(norm, { ...(darkMedia.get(norm) ?? {}), ...r.decls });
          } else if (r.ctx.length === 0 && sel.startsWith(":root[data-theme='dark']")) {
            const norm = sel.replace(":root[data-theme='dark']", 'DARK_ROOT');
            darkAttr.set(norm, { ...(darkAttr.get(norm) ?? {}), ...r.decls });
          }
        }
      }
    }

    assert.ok(darkMedia.size > 0);
    assert.deepEqual([...darkMedia.keys()].sort(), [...darkAttr.keys()].sort(), 'Dark selector set drift');
    for (const [sel, mediaDecls] of darkMedia.entries()) {
      assert.deepEqual(darkAttr.get(sel), mediaDecls, `Dark declaration mismatch for ${sel}`);
    }
  });

  test('dead shadowed overrides stay removed in shell-look, command-overlays, and typography', () => {
    for (const file of ['shell-look.css', 'command-overlays.css']) {
      const raw = fs.readFileSync(path.join(stylesDir, file), 'utf8');
      const rules = parseRules(stripComments(raw), [], file);
      for (const r of rules) {
        if (r.ctx.length !== 0) continue;
        const sels = splitTopSelectors(r.hdr);
        assert.ok(!sels.includes('.composer'), `${file} must not reintroduce shadowed top-level .composer`);
        assert.ok(!sels.includes('.composer:focus-within'), `${file} must not reintroduce shadowed .composer:focus-within`);
      }
    }

    const typoRaw = fs.readFileSync(path.join(stylesDir, 'typography.css'), 'utf8');
    const typoRules = parseRules(stripComments(typoRaw), [], 'typography.css');
    for (const r of typoRules) {
      for (const sel of splitTopSelectors(r.hdr)) {
        if (sel === ':root' || sel === ":root:not([data-theme='light'])" || sel === ":root[data-theme='dark']") {
          for (const dup of ['--text', '--text-2', '--text-3']) {
            assert.equal(dup in r.decls, false, `typography.css must not redeclare ${dup} in ${sel}`);
          }
        }
      }
    }
  });

  test('inline file link chips align by text baseline and reset nested inline code borders', () => {
    const raw = fs.readFileSync(path.join(stylesDir, 'command-overlays.css'), 'utf8');
    const rules = parseRules(stripComments(raw), [], 'command-overlays.css');
    const bySel = new Map();
    for (const r of rules) {
      if (r.ctx.length !== 0) continue;
      for (const sel of splitTopSelectors(r.hdr)) {
        bySel.set(sel, { ...(bySel.get(sel) ?? {}), ...r.decls });
      }
    }

    const chip = bySel.get('.md a.md-file');
    assert.ok(chip, 'command-overlays.css must define .md a.md-file');
    assert.equal(chip['align-items'], 'baseline');
    assert.equal(chip['vertical-align'], 'baseline');

    const icon = bySel.get('.md-file-icon');
    assert.ok(icon, 'command-overlays.css must define .md-file-icon');
    assert.equal(icon['align-self'], 'center');

    const nestedCode = bySel.get('.chat.modern .msg-assistant .md a.md-file code');
    assert.ok(nestedCode, 'command-overlays.css must reset code inside .md a.md-file');
    assert.equal(nestedCode.border, 'none');
    assert.equal(nestedCode['border-radius'], '0');
    assert.equal(nestedCode['line-height'], 'inherit');
  });

  test('composer model picker caps width on .model-menu-wrap so long labels leave no gap before send-btn', () => {
    const cmdRaw = fs.readFileSync(path.join(stylesDir, 'command-overlays.css'), 'utf8');
    const cmdRules = parseRules(stripComments(cmdRaw), [], 'command-overlays.css');
    const topBySel = new Map();
    for (const r of cmdRules) {
      if (r.ctx.length !== 0) continue;
      for (const sel of splitTopSelectors(r.hdr)) {
        topBySel.set(sel, { ...(topBySel.get(sel) ?? {}), ...r.decls });
      }
    }

    const wrap = topBySel.get('.composer-tools > .model-menu-wrap');
    assert.ok(wrap, 'command-overlays.css must define .composer-tools > .model-menu-wrap');
    assert.equal(wrap.flex, '0 1 auto');
    assert.equal(wrap['min-width'], '0');
    assert.match(wrap['max-width'] ?? '', /^\d+px$/, 'wrapper max-width must be a definite px length');

    const btn = topBySel.get('.composer-tools .model-btn');
    assert.ok(btn, 'command-overlays.css must define .composer-tools .model-btn');
    assert.equal(btn['max-width'], '100%', 'child button must use max-width: 100% instead of min(Npx, 100%)');
    assert.equal(btn['min-width'], '0');
    assert.equal(btn.overflow, 'hidden');

    const wbRaw = fs.readFileSync(path.join(stylesDir, 'workbench.css'), 'utf8');
    const wbRules = parseRules(stripComments(wbRaw), [], 'workbench.css');
    for (const r of wbRules) {
      for (const sel of splitTopSelectors(r.hdr)) {
        if (sel === '.composer-tools .model-btn') {
          assert.equal('max-width' in r.decls, false, 'workbench.css must not override .composer-tools .model-btn max-width');
        }
      }
    }
  });

  test('desktop FilePanel width rules cap chat reservation at 50% and workbench.css does not conflict with file-panel-workspace.css', () => {
    const fpwRaw = fs.readFileSync(path.join(stylesDir, 'file-panel-workspace.css'), 'utf8');
    const fpwRules = parseRules(stripComments(fpwRaw), [], 'file-panel-workspace.css');
    let desktopMax = null;
    let narrowDesktopMax = null;
    let browseMin = null;
    for (const r of fpwRules) {
      const media = r.ctx.join(' ');
      for (const sel of splitTopSelectors(r.hdr)) {
        if (sel === '.file-panel:not(.full):not(.standalone)' && 'max-width' in r.decls) {
          if (media.includes('max-width: 1100px')) narrowDesktopMax = r.decls['max-width'];
          else if (media.includes('min-width: 761px')) desktopMax = r.decls['max-width'];
        }
        if (sel === '.file-panel.browse' && media.includes('min-width: 761px') && 'min-width' in r.decls) {
          browseMin = r.decls['min-width'];
        }
      }
    }
    assert.equal(desktopMax, 'calc(100% - min(420px, 50%))');
    assert.equal(narrowDesktopMax, 'calc(100% - min(380px, 50%))');
    assert.equal(browseMin, 'min(240px, 50%)');

    const wbRaw = fs.readFileSync(path.join(stylesDir, 'workbench.css'), 'utf8');
    const wbRules = parseRules(stripComments(wbRaw), [], 'workbench.css');
    for (const r of wbRules) {
      for (const sel of splitTopSelectors(r.hdr)) {
        if (sel.includes('.file-panel')) {
          assert.equal('max-width' in r.decls, false, `workbench.css must not override ${sel} max-width`);
        }
      }
    }
  });

  test('browser toolbar and bookmark popovers stay position: fixed so .wb-bar overflow-x: auto never clips them', () => {
    const raw = fs.readFileSync(path.join(stylesDir, 'browser-session.css'), 'utf8');
    const rules = parseRules(stripComments(raw), [], 'browser-session.css');
    const bySel = new Map();
    for (const r of rules) {
      if (r.ctx.length !== 0) continue;
      for (const sel of splitTopSelectors(r.hdr)) {
        bySel.set(sel, { ...(bySel.get(sel) ?? {}), ...r.decls });
      }
    }
    for (const sel of ['.pop.bs-dl-pop', '.pop.bs-zoom-pop', '.pop.bs-bm-pop', '.pop.bs-bm-folder-pop']) {
      const decls = bySel.get(sel);
      assert.ok(decls, `browser-session.css must define ${sel}`);
      assert.equal(decls.position, 'fixed', `${sel} must use position: fixed to escape .wb-bar overflow clipping`);
      const z = Number(decls['z-index']);
      assert.ok(Number.isFinite(z) && z > 25 && z < 39, `${sel} z-index (${decls['z-index']}) must sit above mobile drawers (25) and below mobile sidebar scrim (39)`);
    }
  });

  test('streaming cursor ::after does not hijack .md-table-wrap right-scroll fade or pulse on tables', () => {
    const raw = fs.readFileSync(path.join(stylesDir, 'mobile.css'), 'utf8');
    const rules = parseRules(stripComments(raw), [], 'mobile.css');
    const bySel = new Map();
    for (const r of rules) {
      if (r.ctx.length !== 0) continue;
      for (const sel of splitTopSelectors(r.hdr)) {
        bySel.set(sel, { ...(bySel.get(sel) ?? {}), ...r.decls });
      }
    }
    const baseTable = bySel.get('.streaming .md > .md-table-wrap:last-child::after');
    assert.ok(baseTable, 'mobile.css must suppress streaming cursor ::after on .md-table-wrap');
    assert.equal(baseTable.content, 'none');
    assert.equal(baseTable.animation, 'none');

    const scrollRightTable = bySel.get('.streaming .md > .md-table-wrap.has-scroll-right:last-child::after');
    assert.ok(scrollRightTable, 'mobile.css must preserve clean non-pulsing right-scroll fade on streaming tables');
    assert.equal(scrollRightTable.content, "''");
    assert.equal(scrollRightTable.animation, 'none');
  });
});
