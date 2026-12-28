import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';
import {
  hasDaemonUpgradePill,
  isAppUpdatePillVisible,
  resolveAttnOverviewMode,
  resolveTitleBarCompaction,
  shouldShowTitleBarBrand,
} from '../src/titleBarHelpers.ts';

const appDir = path.resolve(import.meta.dirname, '..');
const srcDir = path.join(appDir, 'src');
const stylesDir = path.join(srcDir, 'styles');
const componentsDir = path.join(srcDir, 'components');
const localesDir = path.join(srcDir, 'locales');

function readText(filePath) {
  return fs.readFileSync(filePath, 'utf8');
}

function stripCssComments(css) {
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
    if (ch === '"' || ch === "'") inStr = ch;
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

function parseDecls(body, file) {
  const decls = {};
  for (const part of body.split(';')) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const colon = trimmed.indexOf(':');
    assert.ok(colon > 0, `Malformed CSS declaration in ${file}: ${trimmed}`);
    const prop = trimmed.slice(0, colon).trim();
    const val = trimmed.slice(colon + 1).trim().replace(/\s+/g, ' ');
    decls[prop] = val;
  }
  return decls;
}

function parseCssRules(cleanCss, ctx = [], file = '') {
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
            rules.push(...parseCssRules(body, [...ctx, normHdr], file));
          } else if (!normHdr.startsWith('@keyframes')) {
            rules.push({ ctx, hdr: normHdr, decls: parseDecls(body, file), file });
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

function findRuleDecls(rules, selector, mediaPredicate) {
  let merged = null;
  for (const r of rules) {
    if (!mediaPredicate(r.ctx)) continue;
    const sels = splitTopSelectors(r.hdr);
    if (sels.includes(selector)) {
      merged = { ...(merged ?? {}), ...r.decls };
    }
  }
  return merged;
}

function extractPlaceholders(str) {
  return [...str.matchAll(/\{\{([a-zA-Z0-9_]+)\}\}/g)].map((m) => m[1]).sort();
}

describe('TitleBar v4 pure helper behavior', () => {
  test('shouldShowTitleBarBrand covers all customFrame x isMac x macFullscreen combinations', () => {
    assert.equal(shouldShowTitleBarBrand(false, false, false), true);
    assert.equal(shouldShowTitleBarBrand(false, false, true), true);
    assert.equal(shouldShowTitleBarBrand(false, true, false), true);
    assert.equal(shouldShowTitleBarBrand(false, true, true), true);
    assert.equal(shouldShowTitleBarBrand(true, false, false), true);
    assert.equal(shouldShowTitleBarBrand(true, false, true), true);
    assert.equal(shouldShowTitleBarBrand(true, true, false), false, 'macOS framed non-fullscreen keeps traffic lights');
    assert.equal(shouldShowTitleBarBrand(true, true, true), true, 'macOS framed fullscreen shows TitleBar brand');
  });

  test('resolveTitleBarCompaction handles mobile, dual pills, and exact 959/960 & 1359/1360 viewport boundaries', () => {
    // Mobile never applies desktop compaction
    assert.deepEqual(
      resolveTitleBarCompaction({ mobile: true, hasDaemonPill: true, hasAppPill: true, hasAttn: true, viewportWidth: 390 }),
      { compactAttn: false, compactPills: false },
    );

    // Zero upgrade pills -> full attention label, no pill compaction even on tight viewports
    assert.deepEqual(
      resolveTitleBarCompaction({ hasDaemonPill: false, hasAppPill: false, hasAttn: true, viewportWidth: 800 }),
      { compactAttn: false, compactPills: false },
    );

    // Dual upgrade pills -> always compact both attention and upgrade pills across all desktop widths
    for (const viewportWidth of [undefined, 761, 960, 1280, 1360, 1920]) {
      assert.deepEqual(
        resolveTitleBarCompaction({ hasDaemonPill: true, hasAppPill: true, hasAttn: false, viewportWidth }),
        { compactAttn: true, compactPills: true },
      );
    }

    // Single upgrade pill WITH pending approvals -> 1359/1360 boundary
    for (const pair of [
      { hasDaemonPill: true, hasAppPill: false },
      { hasDaemonPill: false, hasAppPill: true },
    ]) {
      assert.deepEqual(
        resolveTitleBarCompaction({ ...pair, hasAttn: true, viewportWidth: 1359 }),
        { compactAttn: true, compactPills: true },
      );
      assert.deepEqual(
        resolveTitleBarCompaction({ ...pair, hasAttn: true, viewportWidth: 1360 }),
        { compactAttn: true, compactPills: false },
      );
    }

    // Single upgrade pill WITHOUT pending approvals -> 959/960 boundary
    for (const pair of [
      { hasDaemonPill: true, hasAppPill: false },
      { hasDaemonPill: false, hasAppPill: true },
    ]) {
      assert.deepEqual(
        resolveTitleBarCompaction({ ...pair, hasAttn: false, viewportWidth: 959 }),
        { compactAttn: true, compactPills: true },
      );
      assert.deepEqual(
        resolveTitleBarCompaction({ ...pair, hasAttn: false, viewportWidth: 960 }),
        { compactAttn: true, compactPills: false },
      );
      assert.deepEqual(
        resolveTitleBarCompaction({ ...pair, hasAttn: false, viewportWidth: 1280 }),
        { compactAttn: true, compactPills: false },
      );
    }
  });

  test('isAppUpdatePillVisible handles supported, phases, dismissed, and closedIn transitions', () => {
    for (const phase of ['idle', 'checking', 'latest', 'available', 'downloading', 'ready', 'installing', 'permission', 'error']) {
      assert.equal(
        isAppUpdatePillVisible({ phase, version: '1.5.0' }, { supported: false, dismissed: false }),
        false,
        `unsupported build must hide phase ${phase}`,
      );
    }

    for (const quietPhase of ['idle', 'checking', 'latest']) {
      assert.equal(isAppUpdatePillVisible({ phase: quietPhase }, { supported: true, dismissed: false }), false);
    }

    // available respects dismissed and closedIn
    assert.equal(isAppUpdatePillVisible({ phase: 'available', version: '1.5.0' }, { supported: true, dismissed: false }), true);
    assert.equal(isAppUpdatePillVisible({ phase: 'available', version: '1.5.0' }, { supported: true, dismissed: true }), false);
    assert.equal(
      isAppUpdatePillVisible({ phase: 'available', version: '1.5.0' }, { supported: true, dismissed: false, closedIn: 'available' }),
      false,
    );

    // Active/error phases ignore dismissed and respect exact closedIn phase
    for (const activePhase of ['downloading', 'ready', 'installing', 'permission', 'error']) {
      assert.equal(isAppUpdatePillVisible({ phase: activePhase, version: '1.5.0' }, { supported: true, dismissed: true }), true);
      assert.equal(
        isAppUpdatePillVisible({ phase: activePhase, version: '1.5.0' }, { supported: true, dismissed: false, closedIn: activePhase }),
        false,
      );
      const otherPhase = activePhase === 'error' ? 'ready' : 'error';
      assert.equal(
        isAppUpdatePillVisible({ phase: activePhase, version: '1.5.0' }, { supported: true, dismissed: false, closedIn: otherPhase }),
        true,
      );
    }
  });

  test('hasDaemonUpgradePill detects waiting and backgrounded upgrades accurately', () => {
    assert.equal(hasDaemonUpgradePill({}), false);
    assert.equal(hasDaemonUpgradePill({ local: { phase: 'uploading' } }), false);
    assert.equal(hasDaemonUpgradePill({ local: { phase: 'restarting', background: false } }), false);
    assert.equal(hasDaemonUpgradePill({ local: { phase: 'error', background: false } }), false);
    assert.equal(hasDaemonUpgradePill({ local: { phase: 'waiting' } }), true);
    assert.equal(hasDaemonUpgradePill({ local: { phase: 'waiting', background: false } }), true);
    assert.equal(hasDaemonUpgradePill({ gpu: { phase: 'uploading', background: true } }), true);
    assert.equal(hasDaemonUpgradePill({ gpu: { phase: 'error', background: true } }), true);
    assert.equal(
      hasDaemonUpgradePill({
        local: { phase: 'uploading', background: false },
        gpu: { phase: 'restarting', background: true },
      }),
      true,
    );
  });

  test('resolveAttnOverviewMode routes bot-only approvals to Bots view and session-only approvals to Sessions view', () => {
    assert.equal(resolveAttnOverviewMode(0, 2), true);
    assert.equal(resolveAttnOverviewMode(3, 0), false);
    assert.equal(resolveAttnOverviewMode(2, 1), null);
    assert.equal(resolveAttnOverviewMode(0, 0), null);
  });
});

describe('TitleBar v4 CSS layout, framing, token existence, and baseline contracts', () => {
  const titlebarCss = readText(path.join(stylesDir, 'titlebar-v4.css'));
  const shellLookCss = readText(path.join(stylesDir, 'shell-look.css'));
  const titlebarRules = parseCssRules(stripCssComments(titlebarCss), [], 'titlebar-v4.css');
  const shellLookRules = parseCssRules(stripCssComments(shellLookCss), [], 'shell-look.css');

  const isBase = (ctx) => ctx.length === 0;
  const isDesktopOnly = (ctx) =>
    ctx.some((c) => c.includes('min-width: 761px') && !c.includes('max-width: 1119px') && !c.includes('max-width: 959px'));
  const isNarrowDesktop = (ctx) =>
    ctx.some((c) => c.includes('min-width: 761px') && c.includes('max-width: 1119px'));
  const isTightDesktop = (ctx) =>
    ctx.some((c) => c.includes('min-width: 761px') && c.includes('max-width: 959px'));

  test('shell-look.css has balanced braces, no .composer rules, and no dark-mode parity drift', () => {
    for (const r of shellLookRules) {
      const sels = splitTopSelectors(r.hdr);
      assert.ok(!sels.includes('.composer'), 'shell-look.css must not define .composer');
      assert.ok(!sels.includes('.composer:focus-within'), 'shell-look.css must not define .composer:focus-within');
      assert.equal(
        r.ctx.some((c) => c.includes('prefers-color-scheme: dark')),
        false,
        'shell-look.css should rely on tokens.css without custom dark media queries',
      );
      for (const sel of sels) {
        assert.equal(
          sel.startsWith(":root[data-theme='dark']"),
          false,
          'shell-look.css should rely on tokens.css without custom dark attribute overrides',
        );
      }
    }
  });

  test('titlebar-v4.css enforces 36px symmetric 3-column grid, compact pill constraints across all framed widths, and graceful 1119px/959px fallbacks', () => {
    const deskBar = findRuleDecls(titlebarRules, '.titlebar', isDesktopOnly);
    assert.ok(deskBar, 'titlebar-v4.css must define desktop .titlebar inside @media (min-width: 761px)');
    assert.equal(deskBar.height, '36px');
    assert.equal(deskBar.display, 'grid');
    assert.equal(deskBar['grid-template-columns'], 'minmax(0, 1fr) auto minmax(0, 1fr)');

    const narrowBar = findRuleDecls(titlebarRules, '.titlebar', isNarrowDesktop);
    assert.ok(narrowBar, 'titlebar-v4.css must define narrow desktop .titlebar fallback for 761..1119px');
    assert.equal(narrowBar['grid-template-columns'], 'auto minmax(160px, 1fr) auto');

    const tightBar = findRuleDecls(titlebarRules, '.titlebar', isTightDesktop);
    assert.ok(tightBar, 'titlebar-v4.css must define tight desktop .titlebar fallback for 761..959px');
    assert.equal(tightBar['grid-template-columns'], 'auto minmax(100px, 1fr) auto');

    const tightKbd = findRuleDecls(titlebarRules, '.tb-search-kbd', isTightDesktop);
    assert.ok(tightKbd, 'tight desktop 761..959px must hide .tb-search-kbd');
    assert.equal(tightKbd.display, 'none');

    const deskSearch = findRuleDecls(titlebarRules, '.tb-search-btn', isDesktopOnly);
    assert.ok(deskSearch, 'titlebar-v4.css must define desktop .tb-search-btn width');
    assert.match(deskSearch.width ?? '', /^clamp\(190px,\s*24vw,\s*320px\)$/);

    const narrowSearch = findRuleDecls(titlebarRules, '.tb-search-btn', isNarrowDesktop);
    assert.ok(narrowSearch, 'titlebar-v4.css must define narrow desktop .tb-search-btn width');
    assert.equal(narrowSearch.width, '100%');
    assert.equal(narrowSearch['max-width'], '320px');

    const macClearance = findRuleDecls(titlebarRules, '.titlebar.mac:not(.fullscreen) .tb-left', isDesktopOnly);
    assert.ok(macClearance, 'macOS non-fullscreen clearance must live inside .tb-left to preserve center lock');
    assert.equal(macClearance['padding-left'], 'calc(78px / var(--app-zoom, 1))');

    const railHide = findRuleDecls(titlebarRules, ":root[data-tb-brand='1'] .nav-rail-brand", isDesktopOnly);
    assert.ok(railHide, 'duplicate .nav-rail-brand must hide only on desktop when data-tb-brand="1"');
    assert.equal(railHide.display, 'none');

    // Right status cluster, pinned window buttons, and compact pill rules live in base scope so <= 760px framed windows keep them
    const rightStatus = findRuleDecls(titlebarRules, '.tb-right > .tb-status', isBase);
    assert.ok(rightStatus, '.tb-right > .tb-status must apply at base scope for narrow framed windows');
    assert.equal(rightStatus.flex, '0 1 auto');
    assert.equal(rightStatus['min-width'], '0');

    const rightStatusLast = findRuleDecls(titlebarRules, '.tb-right > .tb-status:last-child', isBase);
    assert.ok(rightStatusLast, '.tb-right > .tb-status:last-child must apply at base scope');
    assert.equal(rightStatusLast['margin-right'], '10px');

    const winBtns = findRuleDecls(titlebarRules, '.tb-right .win-btns', isBase);
    assert.ok(winBtns, '.tb-right .win-btns must be pinned flex: none so window buttons never clip');
    assert.equal(winBtns.flex, 'none');

    const pillWrap = findRuleDecls(titlebarRules, '.titlebar .tb-pill-wrap', isBase);
    assert.ok(pillWrap, '.titlebar .tb-pill-wrap must shrink cleanly');
    assert.equal(pillWrap.flex, '0 1 auto');
    assert.equal(pillWrap['min-width'], '0');

    const compactPill = findRuleDecls(titlebarRules, '.titlebar .tb-pill.is-compact', isBase);
    assert.ok(compactPill, '.titlebar .tb-pill.is-compact must apply at base scope');
    assert.equal(compactPill['max-width'], '118px');

    const compactVer = findRuleDecls(titlebarRules, '.titlebar .tb-pill.is-compact .tb-pill-ver', isBase);
    assert.ok(compactVer, '.titlebar .tb-pill.is-compact .tb-pill-ver must apply at base scope');
    assert.equal(compactVer['max-width'], '52px');

    const compactBar = findRuleDecls(titlebarRules, '.titlebar .tb-pill.is-compact .tb-pill-bar', isBase);
    assert.ok(compactBar, '.titlebar .tb-pill.is-compact .tb-pill-bar must hide progress bar when compact');
    assert.equal(compactBar.display, 'none');
  });

  test('desktop framing (.main, .session-head, Row 2 headers) stays strictly scoped to >= 761px with zero dead selectors', () => {
    for (const r of titlebarRules) {
      const sels = splitTopSelectors(r.hdr);
      const inDesktopMedia = r.ctx.some((c) => c.includes('min-width: 761px'));
      for (const sel of sels) {
        assert.notEqual(sel, '.inbox-head', 'dead selector .inbox-head must stay removed');
        assert.notEqual(sel, '.ss-side-head', 'dead selector .ss-side-head must stay removed');
        assert.notEqual(sel, '.session-triage-bar', 'titlebar-v4.css must not override chat-refresh.css .session-triage-bar borders');
        if (
          sel === '.main' ||
          sel === '.titlebar' ||
          sel === '.session-head' ||
          sel === '.scope-head' ||
          sel === '.ov-head' ||
          sel === '.wp-top' ||
          sel === '.wp-tabs'
        ) {
          assert.equal(
            inDesktopMedia,
            true,
            `${sel} override in titlebar-v4.css must stay strictly inside @media (min-width: 761px) to protect mobile CSS`,
          );
        }
      }
      assert.equal(
        r.ctx.some((c) => c.includes('prefers-color-scheme: dark')),
        false,
        'titlebar-v4.css should rely on tokens.css custom properties with zero dark-mode parity drift',
      );
      for (const sel of sels) {
        assert.equal(
          sel.startsWith(":root[data-theme='dark']"),
          false,
          'titlebar-v4.css should not define standalone dark-theme blocks',
        );
      }
    }

    const deskMain = findRuleDecls(titlebarRules, '.main', isDesktopOnly);
    assert.ok(deskMain, 'desktop .main framing rule required');
    assert.equal(deskMain.margin, '0');
    assert.equal(deskMain['border-radius'], '0');
    assert.equal(deskMain['box-shadow'], 'none');
    assert.equal(deskMain['border-top'], '1px solid var(--hairline)');
    assert.equal(deskMain['border-left'], '1px solid var(--hairline)');

    const hiddenMain = findRuleDecls(titlebarRules, '.app.side-hidden .main', isDesktopOnly);
    assert.ok(hiddenMain, 'hidden sidebar desktop .main must clear left margin and border');
    assert.equal(hiddenMain['margin-left'], '0');
    assert.equal(hiddenMain['border-left'], 'none');

    const railOnly = findRuleDecls(titlebarRules, '.sidebar.is-rail-only .nav-rail', isDesktopOnly);
    assert.ok(railOnly, 'rail-only sidebar must drop duplicate right border next to .main');
    assert.equal(railOnly['border-right'], 'none');

    for (const sel of [
      '.scope-head',
      '.host-head:not(.ss-host-head)',
      '.side-pane-settings > .side-top',
      '.session-head',
      '.wp-top',
      '.wp-tabs',
      '.ov-head',
      '.nl-top',
      '.ne-toolbar',
      '.ne-empty-bar',
    ]) {
      const decls = findRuleDecls(titlebarRules, sel, isDesktopOnly);
      assert.ok(decls, `desktop 42px Row 2 baseline rule missing for ${sel}`);
      assert.equal(decls['min-height'], '42px', `${sel} must use 42px baseline`);
      assert.equal(decls['border-bottom'], '1px solid var(--hairline)', `${sel} must share 1px hairline bottom border`);
    }
  });

  test('every CSS custom property referenced in titlebar-v4.css and shell-look.css exists in tokens.css or sidebar.css', () => {
    const declared = new Set(['--app-zoom']);
    for (const sourceFile of ['tokens.css', 'sidebar.css']) {
      const rules = parseCssRules(stripCssComments(readText(path.join(stylesDir, sourceFile))), [], sourceFile);
      for (const r of rules) {
        for (const prop of Object.keys(r.decls)) {
          if (prop.startsWith('--')) declared.add(prop);
        }
      }
    }

    for (const [fileName, rules] of [
      ['titlebar-v4.css', titlebarRules],
      ['shell-look.css', shellLookRules],
    ]) {
      for (const r of rules) {
        for (const [prop, val] of Object.entries(r.decls)) {
          for (const m of val.matchAll(/var\(\s*(--[a-zA-Z0-9_-]+)/g)) {
            const token = m[1];
            assert.ok(
              declared.has(token),
              `Undefined CSS custom property ${token} referenced in ${fileName} (${r.hdr} -> ${prop}: ${val})`,
            );
          }
        }
      }
    }
  });
});

describe('TitleBar v4 component contracts, i18n parity, and repo hygiene', () => {
  const titleBarSrc = readText(path.join(componentsDir, 'TitleBar.tsx'));
  const statusSrc = readText(path.join(componentsDir, 'TitleBarStatus.tsx'));
  const appUpdateSrc = readText(path.join(componentsDir, 'AppUpdate.tsx'));
  const upgradeSrc = readText(path.join(componentsDir, 'Upgrade.tsx'));
  const sidebarSrc = readText(path.join(componentsDir, 'Sidebar.tsx'));

  test('TitleBar preserves drag regions on non-button tracks, centers palette trigger, and manages macOS/brand sync', () => {
    assert.match(titleBarSrc, /data-tauri-drag-region/);
    assert.match(titleBarSrc, /className="tb-left"\s*\{\.\.\.drag\}/);
    assert.match(titleBarSrc, /className="tb-right"\s*\{\.\.\.drag\}/);
    assert.match(titleBarSrc, /className="tb-drag-spacer"\s*\{\.\.\.drag\}/);

    const centerBlockMatch = /<div className="tb-center">([\s\S]*?)<\/div>/.exec(titleBarSrc);
    assert.ok(centerBlockMatch, 'TitleBar.tsx must render .tb-center container');
    const searchBtnMatch = /<button\b[\s\S]*?<\/button>/.exec(centerBlockMatch[1]);
    assert.ok(searchBtnMatch, 'TitleBar.tsx must render .tb-search-btn inside .tb-center');
    assert.match(searchBtnMatch[0], /className="tb-search-btn"/);
    assert.doesNotMatch(searchBtnMatch[0], /data-tauri-drag-region|\{\.\.\.drag\}/);
    assert.match(searchBtnMatch[0], /setState\(\{\s*palette:\s*true\s*\}\)/);
    assert.match(searchBtnMatch[0], /t\('searchPlaceholder'\)/);
    assert.match(searchBtnMatch[0], /t\('searchPaletteTip',\s*\{\s*mod:\s*MOD\s*\}\)/);
    assert.match(searchBtnMatch[0], /<kbd className="tb-search-kbd">\{`\$\{MOD\}\+K`\}<\/kbd>/);

    assert.match(titleBarSrc, /from '\.\.\/titleBarHelpers'/);
    assert.match(titleBarSrc, /export \{ shouldShowTitleBarBrand \}/);
    assert.match(titleBarSrc, /root\.dataset\.tbBrand = showTitleBarBrand \? '1' : '0'/);
    assert.match(titleBarSrc, /delete root\.dataset\.tbBrand/);
    assert.match(titleBarSrc, /className="tb-brand-btn"/);
    assert.match(titleBarSrc, /navigate\(\{\s*kind:\s*'home'\s*\}\)/);
    assert.match(titleBarSrc, /transport === 'closed' && <span className="rail-offline-dot" \/>/);

    assert.match(sidebarSrc, /className="nav-rail-brand"/);
    assert.match(sidebarSrc, /transport === 'closed' && <span className="rail-offline-dot" \/>/);
  });

  test('TitleBarStatus hides .tb-attn-btn on home/mobile, avoids .tb-pill classes, and passes compact to upgrade pills', () => {
    assert.match(statusSrc, /!mobile && attnCount > 0 && view\.kind !== 'home'/);
    assert.match(statusSrc, /navigate\(\{\s*kind:\s*'home'\s*\}\)/);
    assert.match(statusSrc, /from '\.\.\/titleBarHelpers'/);
    assert.match(statusSrc, /compact=\{compactPills\}/);

    const attnBtnMatch = /<button\b(?:(?!<button\b)[\s\S])*?tb-attn-btn[\s\S]*?<\/button>/.exec(statusSrc);
    assert.ok(attnBtnMatch, 'TitleBarStatus.tsx must render .tb-attn-btn');
    assert.doesNotMatch(attnBtnMatch[0], /\btb-pill\b|\btb-pill-wrap\b/, '.tb-attn-btn must never use .tb-pill or .tb-pill-wrap');
    assert.match(attnBtnMatch[0], /t\('pendingApprovals',\s*\{\s*count:\s*attnCount\s*\}\)/);
    assert.match(attnBtnMatch[0], /t\('pendingApprovalsTip',\s*\{\s*count:\s*attnCount\s*\}\)/);
    assert.doesNotMatch(statusSrc, /tb-running|runningSessions/, 'TitleBarStatus must not render a running pill');
  });

  test('AppUpdate.tsx and Upgrade.tsx preserve all upgrade-pills.mjs required classes and compact prop behavior', () => {
    for (const cls of [
      'tb-pill-wrap',
      'tb-pill-split',
      'tb-pill-main',
      'tb-pill-cta',
      'tb-pill-x',
      'tb-pill-dl',
      'tb-pill-ready',
      'tb-pill-spin',
      'tb-pill-warn',
      'tb-pill-err',
      'is-compact',
    ]) {
      assert.ok(appUpdateSrc.includes(cls), `AppUpdate.tsx must preserve class ${cls}`);
    }
    assert.match(appUpdateSrc, /t\('updateShort'\)/);
    assert.match(appUpdateSrc, /t\('installShort'\)/);
    assert.match(appUpdateSrc, /pillProgressText\(u,\s*Boolean\(mobile \|\| isCompact\)\)/);
    assert.match(appUpdateSrc, /compact\?:\s*boolean/);

    for (const cls of [
      'tb-pill-wrap',
      'tb-pill',
      'tb-pill-warn',
      'tb-pill-err',
      'tb-pill-spin',
      'tb-pill-bar',
      'is-compact',
    ]) {
      assert.ok(upgradeSrc.includes(cls), `Upgrade.tsx must preserve class ${cls}`);
    }
    assert.match(upgradeSrc, /compact\?:\s*boolean/);
    assert.match(upgradeSrc, /useBack\(blocking\.length > 0,\s*closeAll\)/);
  });

  test('all i18n keys used by TitleBar, TitleBarStatus, AppUpdate, and Upgrade exist in en & zh with matching placeholders', () => {
    const specs = [
      { file: 'TitleBar.tsx', src: titleBarSrc, namespaces: { t: 'titleBar', tx: 'sidebar' } },
      { file: 'TitleBarStatus.tsx', src: statusSrc, namespaces: { t: 'titleBar' } },
      { file: 'AppUpdate.tsx', src: appUpdateSrc, namespaces: { t: 'appUpdate' } },
      { file: 'Upgrade.tsx', src: upgradeSrc, namespaces: { t: 'upgrade' } },
    ];

    for (const { file, src, namespaces } of specs) {
      for (const [fn, ns] of Object.entries(namespaces)) {
        const en = JSON.parse(readText(path.join(localesDir, 'en', `${ns}.json`)));
        const zh = JSON.parse(readText(path.join(localesDir, 'zh', `${ns}.json`)));
        const keyRe = new RegExp(`\\b${fn}\\('([^']+)'`, 'g');
        for (const m of src.matchAll(keyRe)) {
          const key = m[1];
          const enVal = en[key] ?? en[`${key}_other`] ?? en[`${key}_one`];
          const zhVal = zh[key] ?? zh[`${key}_other`];
          assert.equal(typeof enVal, 'string', `Missing en i18n key ${ns}.${key} referenced in ${file}`);
          assert.equal(typeof zhVal, 'string', `Missing zh i18n key ${ns}.${key} referenced in ${file}`);
          assert.deepEqual(
            extractPlaceholders(zhVal),
            extractPlaceholders(enVal),
            `Placeholder drift between en and zh for ${ns}.${key}`,
          );
          if (en[`${key}_one`] !== undefined && en[`${key}_other`] !== undefined) {
            assert.deepEqual(
              extractPlaceholders(en[`${key}_one`]),
              extractPlaceholders(en[`${key}_other`]),
              `Plural placeholder drift in en for ${ns}.${key}`,
            );
          }
        }
      }
    }
  });

  test('all owned source, CSS, helper, and test files contain zero Chinese characters and zero concrete AI agent literals', () => {
    const ownedFiles = [
      path.join(srcDir, 'titleBarHelpers.ts'),
      path.join(componentsDir, 'TitleBar.tsx'),
      path.join(componentsDir, 'TitleBarStatus.tsx'),
      path.join(componentsDir, 'AppUpdate.tsx'),
      path.join(componentsDir, 'Upgrade.tsx'),
      path.join(componentsDir, 'Sidebar.tsx'),
      path.join(stylesDir, 'shell-look.css'),
      path.join(stylesDir, 'titlebar-v4.css'),
      path.join(appDir, 'tests', 'titlebar-v4.test.mjs'),
    ];
    // Build dynamic regex from char codes so this test file itself stays free of concrete agent names
    const allAgentNames = [
      [99, 108, 97, 117, 100, 101],
      [99, 111, 100, 101, 120],
      [99, 117, 114, 115, 111, 114],
      [107, 105, 114, 111],
      [113, 111, 100, 101, 114],
      [99, 111, 100, 101, 98, 117, 100, 100, 121],
      [97, 110, 116, 105, 103, 114, 97, 118, 105, 116, 121],
      [111, 112, 101, 110, 99, 111, 100, 101],
      [103, 105, 116, 104, 117, 98, 45, 99, 111, 112, 105, 108, 111, 116],
      [107, 105, 109, 105],
      [116, 114, 97, 101],
      [103, 111, 111, 115, 101],
      [97, 109, 112],
      [100, 101, 118, 105, 110],
      [103, 114, 111, 107],
    ].map((codes) => String.fromCharCode(...codes));
    const quotedAgentPattern = new RegExp(`['"](${allAgentNames.join('|')})['"]`, 'i');
    const cjkRe = /[\u4e00-\u9fff]/;

    for (const file of ownedFiles) {
      const content = readText(file);
      assert.doesNotMatch(content, cjkRe, `${path.relative(appDir, file)} must contain zero Chinese characters`);
      assert.doesNotMatch(
        content,
        quotedAgentPattern,
        `${path.relative(appDir, file)} must contain zero concrete AI agent literals`,
      );
    }
  });
});
