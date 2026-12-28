import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';
import {
  actKind,
  beginScopedAction,
  finishScopedAction,
  permButtonClass,
  pickCardPermissionOptions,
  resolvePrimaryAllowId,
  triageActionKey,
} from '../src/overviewFleet.ts';
import { offlineBuiltinAgentIds } from '../src/types.ts';

const appDir = path.resolve(import.meta.dirname, '..');
const homePath = path.join(appDir, 'src', 'components', 'Home.tsx');
const helperPath = path.join(appDir, 'src', 'overviewFleet.ts');
const cssPath = path.join(appDir, 'src', 'styles', 'overview-fleet.css');
const tokensPath = path.join(appDir, 'src', 'styles', 'tokens.css');
const enHomePath = path.join(appDir, 'src', 'locales', 'en', 'home.json');
const zhHomePath = path.join(appDir, 'src', 'locales', 'zh', 'home.json');
const resourcesDtsPath = path.join(appDir, 'src', 'locales', 'resources.d.ts');

const homeSrc = fs.readFileSync(homePath, 'utf8');
const helperSrc = fs.readFileSync(helperPath, 'utf8');
const cssSrc = fs.readFileSync(cssPath, 'utf8');
const tokensSrc = fs.readFileSync(tokensPath, 'utf8');
const enHome = JSON.parse(fs.readFileSync(enHomePath, 'utf8'));
const zhHome = JSON.parse(fs.readFileSync(zhHomePath, 'utf8'));
const resourcesDtsSrc = fs.readFileSync(resourcesDtsPath, 'utf8');

function stripCssComments(css) {
  return css.replace(/\/\*[\s\S]*?\*\//g, '');
}

function escapeRegExp(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function extractPlaceholders(template) {
  return [...new Set([...String(template).matchAll(/\{\{(\w+)\}\}/g)].map((m) => m[1]))].sort();
}

function parseResourcesHomeBlock(dts) {
  const m = /"home":\s*\{([\s\S]*?)^\s*\},/m.exec(dts);
  assert.ok(m, 'resources.d.ts must contain a "home" namespace block');
  const map = new Map();
  const entryRe = /"([A-Za-z0-9_]+)":\s*"((?:\\.|[^"\\])*)"/g;
  let match;
  while ((match = entryRe.exec(m[1])) !== null) {
    map.set(match[1], JSON.parse(`"${match[2]}"`));
  }
  return map;
}

function hasBalancedBraces(css) {
  let depth = 0;
  let inStr = null;
  for (let i = 0; i < css.length; i++) {
    const ch = css[i];
    if (inStr) {
      if (ch === '\\' && i + 1 < css.length) {
        i++;
        continue;
      }
      if (ch === inStr) inStr = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      inStr = ch;
      continue;
    }
    if (ch === '{') depth++;
    else if (ch === '}') {
      depth--;
      if (depth < 0) return false;
    }
  }
  return depth === 0;
}

describe('Overview Fleet pure helpers (overviewFleet.ts)', () => {
  test('pickCardPermissionOptions handles empty/missing inputs, empty-id filtering, and deduplication', () => {
    assert.deepEqual(pickCardPermissionOptions(undefined), []);
    assert.deepEqual(pickCardPermissionOptions([]), []);

    const filtered = pickCardPermissionOptions([
      { id: '', label: 'Empty', kind: 'allow_once' },
      { id: '   ', label: 'Blank', kind: 'reject_once' },
      { id: 'allow-1', label: 'Allow once', kind: 'allow_once' },
      { id: 'allow-1', label: 'Allow duplicate', kind: 'allow_always' },
      { id: 'rej-1', label: 'Reject once', kind: 'reject_once' },
    ]);
    assert.deepEqual(
      filtered.map((o) => ({ id: o.id, label: o.label })),
      [
        { id: 'rej-1', label: 'Reject once' },
        { id: 'allow-1', label: 'Allow once' },
      ],
    );
  });

  test('pickCardPermissionOptions orders reject options left and primary allow_once rightmost', () => {
    const ordered = pickCardPermissionOptions([
      { id: 'allow-1', label: 'Allow once', kind: 'allow_once' },
      { id: 'custom-1', label: 'Ask again', kind: 'custom' },
      { id: 'allow-all', label: 'Always allow', kind: 'allow_always' },
      { id: 'rej-1', label: 'Reject', kind: 'reject_once' },
    ]);
    assert.deepEqual(
      ordered.map((o) => o.id),
      ['rej-1', 'custom-1', 'allow-all', 'allow-1'],
    );
  });

  test('pickCardPermissionOptions caps >4 options while preserving reject + allow_always + allow_once', () => {
    const capped = pickCardPermissionOptions([
      { id: 'c1', label: 'Custom 1', kind: 'custom' },
      { id: 'c2', label: 'Custom 2', kind: 'custom' },
      { id: 'allow-1', label: 'Allow once', kind: 'allow_once' },
      { id: 'allow-all', label: 'Always allow', kind: 'allow_always' },
      { id: 'rej-all', label: 'Always reject', kind: 'reject_always' },
      { id: 'rej-1', label: 'Reject once', kind: 'reject_once' },
    ]);
    assert.equal(capped.length, 4);
    assert.deepEqual(
      capped.map((o) => o.id),
      ['rej-1', 'c1', 'allow-all', 'allow-1'],
    );
  });

  test('resolvePrimaryAllowId and permButtonClass emphasize allow_once or sole allow fallback', () => {
    const multi = [
      { id: 'rej', label: 'Reject', kind: 'reject_once' },
      { id: 'all', label: 'Always', kind: 'allow_always' },
      { id: 'once', label: 'Allow', kind: 'allow_once' },
    ];
    const primary = resolvePrimaryAllowId(multi);
    assert.equal(primary, 'once');
    assert.equal(permButtonClass(multi[0], primary), 'btn small danger-ghost');
    assert.equal(permButtonClass(multi[1], primary), 'btn small');
    assert.equal(permButtonClass(multi[2], primary), 'btn small ov-allow-btn');

    const alwaysOnly = [
      { id: 'rej', label: 'Reject', kind: 'reject_once' },
      { id: 'all', label: 'Always', kind: 'allow_always' },
    ];
    const fallbackPrimary = resolvePrimaryAllowId(alwaysOnly);
    assert.equal(fallbackPrimary, 'all');
    assert.equal(permButtonClass(alwaysOnly[1], fallbackPrimary), 'btn small ov-allow-btn');
  });

  test('triageActionKey and scoped busy transitions isolate sequential permissions and stale completions', () => {
    const k1 = triageActionKey({
      pendingRequestId: 'req-1',
      hasPendingWait: true,
      restartInterrupted: false,
      hasPausedAutoResume: false,
    });
    const k2 = triageActionKey({
      pendingRequestId: 'req-2',
      hasPendingWait: true,
      restartInterrupted: false,
      hasPausedAutoResume: false,
    });
    assert.equal(k1, 'perm:req-1');
    assert.equal(k2, 'perm:req-2');
    assert.equal(
      triageActionKey({ hasPendingWait: true, restartInterrupted: false, hasPausedAutoResume: false }),
      'perm:none',
    );
    assert.equal(
      triageActionKey({ hasPendingWait: false, restartInterrupted: true, hasPausedAutoResume: false }),
      'interrupted',
    );
    assert.equal(
      triageActionKey({ hasPendingWait: false, restartInterrupted: false, hasPausedAutoResume: true }),
      'paused',
    );
    assert.equal(
      triageActionKey({ hasPendingWait: false, restartInterrupted: false, hasPausedAutoResume: false }),
      'other',
    );

    // Start req-1; rapid duplicate on req-1 is rejected synchronously
    const active1 = beginScopedAction(null, k1, 1);
    assert.deepEqual(active1, { key: 'perm:req-1', seq: 1 });
    assert.equal(beginScopedAction(active1, k1, 2), null);

    // While req-1 is still settling, req-2 arrives and can immediately start without waiting on req-1
    const active2 = beginScopedAction(active1, k2, 2);
    assert.deepEqual(active2, { key: 'perm:req-2', seq: 2 });

    // Late completion of req-1 (seq 1) must NOT clear req-2's active busy lock
    assert.deepEqual(finishScopedAction(active2, 1), { key: 'perm:req-2', seq: 2 });

    // Matching completion of req-2 (seq 2) clears the busy lock cleanly
    assert.equal(finishScopedAction(active2, 2), null);
  });

  test('actKind classifies reported tool calls accurately', () => {
    assert.equal(actKind('TodoWrite'), 'plan');
    assert.equal(actKind('WebFetch'), 'web');
    assert.equal(actKind('Bash'), 'command');
    assert.equal(actKind('EditFile'), 'edit');
    assert.equal(actKind('ReadFile'), 'read');
    assert.equal(actKind('GrepSearch'), 'search');
    assert.equal(actKind('TaskSubagent'), 'agent');
    assert.equal(actKind('CustomTool'), 'other');
  });
});

describe('Overview Command Center (Home.tsx)', () => {
  test('preserves all header controls, backward-compatible triage strip selectors, external MCP confirms, and lower panels', () => {
    // Header controls & Usage Stats preservation
    assert.match(homeSrc, /className="ov-head"/);
    assert.match(homeSrc, /openQuickAccounts/);
    assert.match(homeSrc, /openQuotaDialog/);
    assert.match(homeSrc, /openQuickUsageStats/);
    assert.match(homeSrc, /openNewSession/);
    assert.match(homeSrc, /<BotBoard\s*\/>/);

    // Backward-compatible triage strip selectors asserted by existing E2E suites
    assert.match(homeSrc, /ov-triage-strip\$\{cols\.attn\.length > 0 \? ' has-attn' : ' has-review'\}/);
    assert.match(homeSrc, /ov-allow-btn[\s\S]{0,160}openTriageItem\(cols\.attn\[0\]\)/);
    assert.match(homeSrc, /openTriageItem\(cols\.review\[0\]\)[\s\S]{0,120}t\('reviewNext'\)/);
    assert.match(homeSrc, /t\('markAllRead'\)/);

    // Must not reintroduce legacy duplicated 4-column board or host chips
    assert.equal(homeSrc.includes('ov-board'), false, 'Home.tsx must not reintroduce .ov-board');
    assert.equal(homeSrc.includes('ov-hosts'), false, 'Home.tsx must not reintroduce .ov-hosts');

    // External MCP confirmations and lower dashboard panels stay intact
    assert.match(homeSrc, /<ExtConfirmCard\b/);
    assert.match(homeSrc, /<ProjectPanel\b/);
    assert.match(homeSrc, /<WeekPanel\b/);
    assert.match(homeSrc, /<FeedPanel\b/);
  });

  test('renders actionable Triage Deck with requestId-scoped busy guards, non-blocking Open buttons, and non-colliding card footers', () => {
    assert.match(homeSrc, /className="ov-fleet-sec ov-fleet-triage"/);
    assert.match(homeSrc, /className="ov-triage-grid"/);
    assert.match(homeSrc, /<SessionAttnCard\b/);

    // Subtype 1: pending question opens session to answer instead of showing allow/reject
    assert.match(homeSrc, /p\?\.question\s*\?/);
    assert.match(homeSrc, /t\('asksAQuestion'\)/);
    assert.match(homeSrc, /t\('answer'\)/);

    // Subtype 2: pending permission options resolve via session.permission RPC with requestId-scoped busy guard + fallback
    assert.match(homeSrc, /rpc\(x\.hostId,\s*'session\.permission',\s*\{\s*sessionId:\s*s\.id,\s*requestId,\s*optionId\s*\}\)/);
    assert.match(homeSrc, /triageActionKey\(/);
    assert.match(homeSrc, /beginScopedAction\(/);
    assert.match(homeSrc, /finishScopedAction\(/);
    assert.match(homeSrc, /const busy = busyKey === actionKey;/);
    assert.match(homeSrc, /errorToast\(e\)/);
    assert.match(homeSrc, /t\('openApprovals'\)/);

    // Non-mutating Open buttons inside triage cards stay clickable even while an RPC is settling
    assert.equal(
      /disabled=\{busy\}\s+onClick=\{\(\) => openTriageItem\(x\)\}/.test(homeSrc),
      false,
      'Open navigation buttons in SessionAttnCard must not be disabled by busy',
    );

    // Card footers use .ov-triage-card-acts so they never collide with .ov-triage-acts on .ov-triage-strip
    assert.equal(
      homeSrc.includes('ov-acts ov-triage-acts'),
      false,
      'Triage cards must use .ov-triage-card-acts instead of colliding with .ov-triage-acts',
    );
    assert.equal([...homeSrc.matchAll(/ov-acts ov-triage-card-acts/g)].length, 2);

    // Tool name chip exposes full name via tooltip
    assert.match(homeSrc, /className="ov-ask-tool"\s+title=\{p\.toolName\}/);

    // Relative timestamps pass raw ts directly to timeAgo without clamping to stale now ticks
    assert.equal(homeSrc.includes('timeAgo(Math.min('), false, 'Home.tsx must not clamp timestamps with Math.min(ts, now) before timeAgo()');
    assert.match(homeSrc, /yi-console:ov-mode/);

    // Subtype 3: non-pending attention states (restartInterrupted, autoResumePaused, error)
    assert.match(homeSrc, /s\.restartInterrupted/);
    assert.match(homeSrc, /s\.autoResumePaused/);
    assert.match(homeSrc, /session\.interrupted/);
    assert.match(homeSrc, /session\.autoResume/);
    assert.match(homeSrc, /t\('exitedWithError'\)/);
  });

  test('renders compact Live Running Monitor strictly from cols.run without duplicating review cards or fabricating diff counts', () => {
    assert.match(homeSrc, /className="ov-fleet-sec ov-fleet-running"/);
    assert.match(homeSrc, /className="ov-run-grid"/);
    assert.match(homeSrc, /cols\.run\.map\(/);
    assert.match(homeSrc, /<LiveRunCard\b/);
    assert.match(homeSrc, /<StatusSpinner\s+size=\{12\}\s*\/>/);

    // Anti-duplication: cols.review is used strictly by markAllRead / reviewNext, never rendered as a card wall
    const reviewMaps = [...homeSrc.matchAll(/cols\.review\.map\(/g)];
    assert.equal(reviewMaps.length, 1, 'cols.review.map must only appear in markAllRead');
    assert.match(homeSrc, /markSeen\(cols\.review\.map\(/);
    assert.equal(homeSrc.includes('ReviewCard'), false, 'Home.tsx must not mirror Inbox review cards');

    // No fabricated per-session +N -M diff line counters
    assert.equal(/\+\$\{[^}]*\}\s*-\$\{/.test(homeSrc), false, 'Home.tsx must not fabricate +N -M diff counts');
  });

  test('every t(...) key and placeholder in Home.tsx matches en/home.json, zh/home.json, and resources.d.ts', () => {
    const resHome = parseResourcesHomeBlock(resourcesDtsSrc);
    const keys = new Set();
    const callRe = /\bt\(\s*'([^']+)'(?:\s*,\s*\{([\s\S]*?)\})?\s*\)/g;
    let m;
    while ((m = callRe.exec(homeSrc)) !== null) {
      const k = m[1];
      const argBody = m[2] ?? '';
      keys.add(k);

      assert.ok(Object.prototype.hasOwnProperty.call(enHome, k), `Missing key '${k}' in locales/en/home.json`);
      assert.ok(Object.prototype.hasOwnProperty.call(zhHome, k), `Missing key '${k}' in locales/zh/home.json`);
      assert.ok(resHome.has(k), `Missing key '${k}' in locales/resources.d.ts`);

      const enPh = extractPlaceholders(enHome[k]);
      const zhPh = extractPlaceholders(zhHome[k]);
      const dtsPh = extractPlaceholders(resHome.get(k));
      assert.deepEqual(zhPh, enPh, `Placeholder mismatch between en and zh for '${k}'`);
      assert.deepEqual(dtsPh, enPh, `Placeholder mismatch between en and resources.d.ts for '${k}'`);

      for (const ph of enPh) {
        assert.match(argBody, new RegExp(`\\b${escapeRegExp(ph)}\\b`), `Call to t('${k}') must supply placeholder '${ph}'`);
      }
      if (enPh.length === 0) {
        assert.equal(argBody.trim(), '', `Call to t('${k}') must not pass unexpected interpolation params`);
      }
    }

    assert.ok(keys.size >= 25, `Expected at least 25 i18n keys in Home.tsx, found ${keys.size}`);
    for (const requiredKey of ['triageDeckTitle', 'triagePendingCount', 'liveRunningTitle']) {
      assert.ok(keys.has(requiredKey), `Home.tsx must use pre-registered i18n key '${requiredKey}'`);
    }
  });

  test('Home.tsx and overviewFleet.ts contain zero Chinese characters and zero concrete AI agent names', () => {
    const agentIds = offlineBuiltinAgentIds();
    assert.ok(agentIds.length >= 9);
    const pattern = new RegExp(`\\b(${agentIds.map(escapeRegExp).join('|')})\\b`, 'i');

    for (const [label, src] of [
      ['Home.tsx', homeSrc],
      ['overviewFleet.ts', helperSrc],
    ]) {
      assert.doesNotMatch(src, /[\u4e00-\u9fff]/, `${label} must contain English-only source text and comments`);
      assert.doesNotMatch(src, pattern, `${label} must remain free of concrete AI agent names`);
    }
  });
});

describe('Overview Fleet styles (overview-fleet.css)', () => {
  const cleanCss = stripCssComments(cssSrc);

  test('has balanced braces, responsive grids, non-colliding card footer layout, clamped tool chip, and zero dark-mode blocks', () => {
    assert.equal(hasBalancedBraces(cleanCss), true, 'overview-fleet.css must have balanced braces');
    assert.match(cleanCss, /\.ov-triage-grid\s*\{[\s\S]*?repeat\(auto-fill,\s*minmax\(300px,\s*1fr\)\)/);
    assert.match(cleanCss, /\.ov-run-grid\s*\{[\s\S]*?repeat\(auto-fill,\s*minmax\(240px,\s*1fr\)\)/);
    assert.match(cleanCss, /@media\s*\(max-width:\s*760px\)[\s\S]*?grid-template-columns:\s*1fr/);

    // Card footer class stays isolated from overview.css .ov-triage-acts { margin-left: auto }
    assert.equal(
      /\.ov-acts\.ov-triage-acts\b/.test(cleanCss),
      false,
      'overview-fleet.css must not reuse .ov-triage-acts on triage card footers',
    );
    assert.match(cleanCss, /\.ov-acts\.ov-triage-card-acts\s*\{[\s\S]*?width:\s*100%;[\s\S]*?margin-left:\s*0;/);

    // Long MCP tool names truncate cleanly instead of pushing .ov-ask-more off-card
    assert.match(
      cleanCss,
      /\.ov-ask-tool\s*\{[\s\S]*?flex:\s*0 1 auto;[\s\S]*?min-width:\s*0;[\s\S]*?max-width:\s*140px;[\s\S]*?overflow:\s*hidden;[\s\S]*?text-overflow:\s*ellipsis;[\s\S]*?white-space:\s*nowrap;/,
    );

    // Dark-mode parity stays automatic by consuming tokens.css variables with zero custom dark blocks
    assert.doesNotMatch(cleanCss, /prefers-color-scheme:\s*dark/, 'overview-fleet.css must not add custom dark media blocks');
    assert.doesNotMatch(cleanCss, /data-theme=['"]dark['"]/, 'overview-fleet.css must not add custom dark theme selectors');
  });

  test('uses only CSS custom properties defined in tokens.css', () => {
    const definedTokens = new Set();
    const defRe = /(--[a-z0-9-]+)\s*:/gi;
    let m;
    while ((m = defRe.exec(tokensSrc)) !== null) {
      definedTokens.add(m[1]);
    }
    const usedRe = /var\(\s*(--[a-z0-9-]+)/gi;
    while ((m = usedRe.exec(cleanCss)) !== null) {
      assert.ok(definedTokens.has(m[1]), `overview-fleet.css references undefined token ${m[1]}`);
    }
  });

  test('contains zero Chinese characters and zero concrete AI agent names', () => {
    assert.doesNotMatch(cssSrc, /[\u4e00-\u9fff]/, 'overview-fleet.css must contain English-only comments');

    const agentIds = offlineBuiltinAgentIds();
    const pattern = new RegExp(`\\b(${agentIds.map(escapeRegExp).join('|')})\\b`, 'i');
    assert.doesNotMatch(cssSrc, pattern, 'overview-fleet.css must remain free of concrete AI agent names');
  });
});
