import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { beforeEach, describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import {
  clearNotesStatusBar,
  clearSessionStatusBar,
  filterDedupedStatusLineItems,
  getNotesStatusBar,
  getSessionGitChanged,
  getSessionStatusBar,
  resetGlobalStatusBarStateForTests,
  setNotesStatusBar,
  setSessionGitChanged,
  setSessionStatusBar,
} from '../src/globalStatusBarState.ts';
import {
  derivePinnedFlags,
  formatClientVersion,
  formatNotesPath,
  formatSideHeaderUsage,
  formatUsageSummary,
  resolveAuthMenuAnchor,
  resolveWorkspaceLabelSpec,
} from '../src/components/globalStatusBarHelpers.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

const readSrc = (rel) => fs.readFileSync(path.join(APP_SRC, rel), 'utf8');
const readLocale = (lang, ns) =>
  JSON.parse(fs.readFileSync(path.join(APP_SRC, 'locales', lang, `${ns}.json`), 'utf8'));

const CONCRETE_AGENT_RE =
  /\b(claude|codex|cursor|kiro|qoder|codebuddy|antigravity|opencode|pi|github-copilot|copilot|kimi|trae|goose|amp|devin|grok)\b/i;
const CJK_RE = /[\u3400-\u9fff\uf900-\ufaff]/;

function stripCssComments(css) {
  return css.replace(/\/\*[\s\S]*?\*\//g, '');
}

function assertBalancedCssBraces(css, label) {
  const clean = stripCssComments(css);
  let depth = 0;
  let inStr = null;
  for (let i = 0; i < clean.length; i++) {
    const ch = clean[i];
    if (inStr) {
      if (ch === '\\') {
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
      assert.ok(depth >= 0, `Unexpected closing brace in ${label}`);
    }
  }
  assert.equal(depth, 0, `Unclosed brace in ${label}`);
}

function collectDefinedCssTokens(tokensCss) {
  const tokens = new Set();
  for (const m of stripCssComments(tokensCss).matchAll(/(--[a-z0-9-]+)\s*:/gi)) {
    tokens.add(m[1]);
  }
  return tokens;
}

function extractPlaceholders(str) {
  return [...new Set(Array.from(str.matchAll(/\{\{\s*([a-zA-Z0-9_]+)\s*\}\}/g), (m) => m[1]))].sort();
}

function makeBridge(overrides = {}) {
  const baseInfo = {
    id: 's-1',
    tool: 'acp',
    agent: 'sample-agent',
    mode: 'structured',
    cwd: '/workspace/project',
    title: 'Sample session',
    status: 'idle',
    externalId: null,
    createdAt: 1_700_000_000_000,
    updatedAt: 1_700_000_010_000,
    lastSeq: 5,
    pendingPermissions: 0,
    model: 'sample-model-v1',
    contextPercent: 42,
    usage: {
      inputTokens: 12000,
      outputTokens: 3400,
      cacheReadTokens: 0,
      cacheWriteTokens: 0,
      costUsd: 0.125,
      credits: 0,
    },
  };
  return {
    hostId: 'local',
    hostName: 'Local',
    hostConnected: true,
    sessionId: 's-1',
    events: [],
    toolLabel: 'Sample Agent',
    canSwitchAuth: true,
    activeAccountLabel: 'dev@example.com',
    branch: 'feat/global-bar',
    cwdShort: '~/project',
    isTerminalMode: false,
    isFilesOnly: false,
    isBrowserOnly: false,
    browserMeta: null,
    onOpenAuthMenu: () => {},
    onOpenWorktreeMenu: () => {},
    onOpenUsage: () => {},
    onCopyPath: () => {},
    ...overrides,
    info: { ...baseInfo, ...(overrides.info ?? {}) },
  };
}

describe('globalStatusBarHelpers unit behavior', () => {
  test('formatUsageSummary handles zero tokens, 0% context, combined metrics, and invalid numbers', () => {
    const zeroUsage = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 };

    // 0 tokens + null/undefined context -> fallback label
    assert.equal(formatUsageSummary({ usage: zeroUsage, contextPercent: null }, 'Usage'), 'Usage');
    assert.equal(formatUsageSummary({ usage: zeroUsage, contextPercent: undefined }, 'Usage'), 'Usage');

    // 0 tokens + explicit 0% context -> must display 0% (never drop 0 as falsy)
    assert.equal(formatUsageSummary({ usage: zeroUsage, contextPercent: 0 }, 'Usage'), '0%');
    assert.equal(formatUsageSummary({ usage: zeroUsage, contextPercent: 42.6 }, 'Usage'), '43%');

    // Non-zero tokens across all token buckets + context percent + cost
    assert.equal(
      formatUsageSummary(
        {
          usage: { inputTokens: 10_000, outputTokens: 3_000, cacheReadTokens: 2_000, cacheWriteTokens: 400, costUsd: 0.2, credits: 0 },
          contextPercent: 42.2,
        },
        'Usage',
      ),
      '15.4k · 42% · $0.200',
    );

    // Non-zero credits when costUsd is 0
    assert.equal(
      formatUsageSummary(
        {
          usage: { ...zeroUsage, inputTokens: 5_000, credits: 1.5 },
          contextPercent: 18,
        },
        'Usage',
      ),
      '5.0k · 18% · 1.50 cr',
    );

    // Non-zero tokens with null context
    assert.equal(
      formatUsageSummary(
        {
          usage: { ...zeroUsage, inputTokens: 640 },
          contextPercent: null,
        },
        'Usage',
      ),
      '640',
    );

    // Non-finite context falls back cleanly
    assert.equal(formatUsageSummary({ usage: zeroUsage, contextPercent: Number.NaN }, 'Usage'), 'Usage');
  });

  test('formatClientVersion normalizes bare, v-prefixed, uppercase V-prefixed, and empty strings', () => {
    assert.equal(formatClientVersion('0.12.0+abc123'), 'v0.12.0+abc123');
    assert.equal(formatClientVersion('v0.12.0'), 'v0.12.0');
    assert.equal(formatClientVersion('V1.4.2'), 'V1.4.2');
    assert.equal(formatClientVersion(''), '');
    assert.equal(formatClientVersion('   '), '');
  });

  test('formatNotesPath formats vault + relative path and falls back cleanly', () => {
    assert.equal(formatNotesPath({ vaultName: 'Docs', relPath: 'specs/bar.md' }, 'Notes'), 'Docs/specs/bar.md');
    assert.equal(formatNotesPath({ vaultName: 'Docs', relPath: '' }, 'Notes'), 'Docs');
    assert.equal(formatNotesPath({ vaultName: '', relPath: 'inbox.md' }, 'Notes'), 'inbox.md');
    assert.equal(formatNotesPath({ vaultName: '', relPath: '' }, 'Notes'), 'Notes');
    assert.equal(formatNotesPath(null, 'Notes'), 'Notes');
  });

  test('resolveAuthMenuAnchor uses pointer coords on click and trigger bounding rect on keyboard (0, 0)', () => {
    assert.deepEqual(
      resolveAuthMenuAnchor({ clientX: 148, clientY: 746 }, { left: 112, top: 734 }),
      { clientX: 148, clientY: 746 },
    );
    assert.deepEqual(
      resolveAuthMenuAnchor({ clientX: 0, clientY: 0 }, { left: 112, top: 734 }),
      { clientX: 112, clientY: 734 },
    );
  });

  test('resolveWorkspaceLabelSpec routes every View kind accurately without mislabeling non-settings views', () => {
    const stateSrc = readSrc('store/state.ts');
    const viewBlock = /export type View =([\s\S]*?)\r?\n(?:\r?\n|export\s)/.exec(stateSrc)?.[1] ?? '';
    const allViewKinds = [...new Set(Array.from(viewBlock.matchAll(/kind:\s*'([^']+)'/g), (m) => m[1]))];
    assert.ok(allViewKinds.length >= 16, `Expected full View union in store/state.ts, found ${allViewKinds.length}`);

    const expected = {
      home: null,
      notes: null,
      session: null,
      new: { ns: 'statusLine', key: 'newSessionWorkspace' },
      files: { ns: 'statusLine', key: 'filesWorkspace' },
      settings: { ns: 'statusLine', key: 'settingsWorkspace' },
      hosts: { ns: 'statusLine', key: 'settingsWorkspace' },
      prefs: { ns: 'statusLine', key: 'settingsWorkspace' },
      history: { ns: 'sidebar', key: 'sessionHistory' },
      stats: { ns: 'sidebar', key: 'usageStats' },
      ports: { ns: 'sidebar', key: 'portForwarding' },
      memory: { ns: 'sidebar', key: 'memory' },
      search: { ns: 'searchView', key: 'searchMessages' },
      bot: { ns: 'sidebar', key: 'botsWorkspace' },
      botCreating: { ns: 'sidebar', key: 'botsWorkspace' },
      botEvents: { ns: 'sidebar', key: 'botsWorkspace' },
      connectors: { ns: 'prefsView', key: 'managePlugins' },
    };

    for (const kind of allViewKinds) {
      assert.ok(Object.hasOwn(expected, kind), `Unhandled View['kind'] in test expectations: ${kind}`);
      assert.deepEqual(resolveWorkspaceLabelSpec(kind), expected[kind], `Wrong workspace label spec for view kind "${kind}"`);
    }

    // Explicitly assert non-settings views never map to settingsWorkspace
    for (const nonSettings of ['history', 'stats', 'ports', 'memory', 'search', 'bot', 'botCreating', 'botEvents', 'connectors']) {
      const spec = resolveWorkspaceLabelSpec(nonSettings);
      assert.ok(spec, `Expected non-null label spec for "${nonSettings}"`);
      assert.notEqual(spec.key, 'settingsWorkspace', `View "${nonSettings}" must not be labeled as Settings`);
    }
  });
});

describe('GlobalStatusBar state & slot deduplication integration', () => {
  beforeEach(() => {
    resetGlobalStatusBarStateForTests();
  });

  test('desktop AI chat pins account/branch/dir/model/usage and keeps non-pinned custom fields in center slot', () => {
    const bridge = makeBridge();
    setSessionStatusBar(bridge);
    assert.equal(getSessionStatusBar()?.sessionId, 's-1');

    const flags = derivePinnedFlags(bridge);
    assert.deepEqual(flags, {
      pinnedAccount: true,
      pinnedBranch: true,
      pinnedUsage: true,
      pinnedModel: true,
      pinnedDir: true,
    });

    const defaultItems = ['model', 'context', 'branch', 'tokens', 'cost'];
    assert.deepEqual(filterDedupedStatusLineItems({ items: defaultItems, template: '' }, flags), []);

    const richItems = ['tool', 'account', 'branch', 'dir', 'cwd', 'model', 'context', 'tokens', 'cost', 'lastTurn', 'quota', 'status'];
    assert.deepEqual(filterDedupedStatusLineItems({ items: richItems, template: '' }, flags), [
      'lastTurn',
      'quota',
      'status',
    ]);
  });

  test('desktop AI terminal, browser-only, files-only, and notes bridges coexist cleanly', () => {
    const termBridge = makeBridge({
      sessionId: 's-term',
      isTerminalMode: true,
      canSwitchAuth: false,
      branch: null,
      info: { id: 's-term', mode: 'terminal', model: null },
    });
    setSessionStatusBar(termBridge);
    assert.equal(getSessionStatusBar()?.isTerminalMode, true);
    assert.deepEqual(
      filterDedupedStatusLineItems(
        { items: ['tool', 'model', 'account', 'branch', 'context', 'cost', 'lastTurn'], template: '' },
        derivePinnedFlags(termBridge),
      ),
      ['model', 'account', 'branch', 'lastTurn'],
    );

    const browserBridge = makeBridge({
      sessionId: 's-browser',
      isBrowserOnly: true,
      browserMeta: { profileName: 'Work', color: 'teal', engineLabel: 'Chrome (CDP)' },
      info: { id: 's-browser', tool: 'browser' },
    });
    setSessionStatusBar(browserBridge);
    assert.equal(getSessionStatusBar()?.isBrowserOnly, true);
    assert.equal(getSessionStatusBar()?.browserMeta?.profileName, 'Work');

    const filesBridge = makeBridge({
      sessionId: 's-files',
      isFilesOnly: true,
      info: { id: 's-files', tool: 'files' },
    });
    setSessionStatusBar(filesBridge);
    assert.equal(getSessionStatusBar()?.isFilesOnly, true);
    clearSessionStatusBar('local', 's-browser');
    assert.equal(getSessionStatusBar()?.sessionId, 's-files');
    clearSessionStatusBar('local', 's-files');
    assert.equal(getSessionStatusBar(), null);

    setNotesStatusBar({
      ownerKey: 'local:vault-1',
      vaultName: 'Docs',
      relPath: 'specs/statusbar.md',
      metaText: 'Markdown · 1,280 chars',
    });
    assert.deepEqual(getNotesStatusBar(), {
      ownerKey: 'local:vault-1',
      vaultName: 'Docs',
      relPath: 'specs/statusbar.md',
      metaText: 'Markdown · 1,280 chars',
    });
    clearNotesStatusBar('local:other-vault');
    assert.equal(getNotesStatusBar()?.vaultName, 'Docs');
    clearNotesStatusBar('local:vault-1');
    assert.equal(getNotesStatusBar(), null);
  });

  test('custom user template yields empty deduped items so StatusLine renders template verbatim', () => {
    const flags = derivePinnedFlags(makeBridge());
    assert.deepEqual(
      filterDedupedStatusLineItems(
        { items: ['model', 'branch', 'cost'], template: '{model} | {branch} | {cost} | {command}' },
        flags,
      ),
      [],
    );
  });

  test('passive git changed cache tracks observed counts and clears on non-git null', () => {
    setSessionGitChanged('local', '/workspace/project/', 7);
    assert.equal(getSessionGitChanged('local', '/workspace/project'), 7);
    setSessionGitChanged('local', '/workspace/project', 0);
    assert.equal(getSessionGitChanged('local', '/workspace/project'), 0);
    setSessionGitChanged('local', '/workspace/project', null);
    assert.equal(getSessionGitChanged('local', '/workspace/project'), null);
  });
});

describe('StatusLine.tsx slot mode, stale state clearing, and passive git feed contracts', () => {
  const src = readSrc('components/StatusLine.tsx');

  test('supports slotMode + pinnedFlags and preserves custom templates and ANSI command output', () => {
    assert.match(src, /from\s+['"]\.\.\/globalStatusBarState['"]/);
    assert.match(src, /\bfilterDedupedStatusLineItems\b/);
    assert.match(src, /\bsetSessionGitChanged\b/);
    assert.match(src, /\bGlobalStatusBarPinnedFlags\b/);
    assert.match(src, /\bslotMode\s*=\s*false\b/);
    assert.match(src, /\bpinnedFlags\?:\s*GlobalStatusBarPinnedFlags\b/);
    assert.match(src, /filterDedupedStatusLineItems\(cfg,\s*pinnedFlags\)/);
    assert.match(src, /cfg\.template\.replace\(/);
    assert.match(src, /<Ansi\s+text=/);
    assert.match(src, /status-line-slot/);
    assert.match(src, /!slotMode\s*&&\s*\(reserveSpace\s*\|\|\s*compact\)/);
  });

  test('clears stale git/cmd/err state when wantGit or wantCmd turns false and only feeds git cache when wantGit succeeds', () => {
    assert.match(src, /if\s*\(!wantGit\)\s*setGit\(null\)/);
    assert.match(src, /if\s*\(!wantCmd\)\s*\{[\s\S]*?setCmd\(null\)[\s\S]*?setErrState\(null\)/);
    assert.match(src, /showCmd\s*=\s*!compact\s*&&\s*wantCmd\b/);
    assert.match(src, /showErr\s*=\s*!compact\s*&&\s*wantCmd\b/);
    assert.match(src, /if\s*\(wantGit\)\s*\{[\s\S]*?setSessionGitChanged\(hostId,\s*info\.cwd,/);
    assert.equal(CJK_RE.test(src), false, 'StatusLine.tsx must contain zero Chinese characters');
  });
});

describe('GlobalStatusBar.tsx contracts and i18n parity', () => {
  const src = readSrc('components/GlobalStatusBar.tsx');
  const helperSrc = readSrc('components/globalStatusBarHelpers.ts');

  test('guards mobile viewports (<= 760px), keys StatusLine per session, and delegates actions without reinventing popovers', () => {
    assert.match(src, /\(max-width:\s*760px\)/);
    assert.match(src, /if\s*\(isMobileViewport\)\s*return\s+null/);
    assert.match(src, /subscribeSessionStatusBar/);
    assert.match(src, /subscribeNotesStatusBar/);
    assert.match(src, /useStore/);
    assert.match(src, /useLang\(\)/);
    assert.match(src, /yi-console:keep-awake-changed/);
    assert.match(src, /<footer[\s\S]*?className="global-statusbar"[\s\S]*?role="contentinfo"/);
    assert.match(src, /getBoundingClientRect\(\)/);
    assert.match(src, /resolveAuthMenuAnchor\(/);
    assert.match(src, /onOpenAuthMenu\(/);
    assert.match(src, /onOpenWorktreeMenu\(/);
    assert.match(src, /onOpenUsage/);
    assert.match(src, /onCopyPath/);
    assert.match(src, /<StatusLine[\s\S]*?key=\{`\$\{hostId\}::\$\{info\.id\}`\}[\s\S]*?slotMode/);
    assert.match(src, /isSettingsView\(view\)/);
    assert.match(src, /resolveWorkspaceLabelSpec\(view\.kind\)/);
    assert.match(src, /\{workspaceLabel\s*&&\s*\(/);
    assert.doesNotMatch(src, /UsageDialog|WorktreeHeadPopover|AccountManager|openAgentAuthMenu/);
  });

  test('imports lightweight TermTools directly without TerminalView/xterm coupling and renders StatusLine in shell sessions', () => {
    const termToolsSrc = readSrc('components/TermTools.tsx');
    assert.match(src, /import\s+\{\s*TermTools\s*\}\s+from\s+['"]\.\/TermTools['"]/);
    assert.doesNotMatch(src, /TerminalView/);
    assert.doesNotMatch(termToolsSrc, /@xterm\/|TerminalView/);
    assert.match(src, /if\s*\(info\.tool\s*===\s*'shell'\)[\s\S]*?<StatusLine[\s\S]*?slotMode[\s\S]*?pinnedFlags=\{shellPinnedFlags\}/);
    assert.match(src, /isTerminalMode/);
    assert.match(src, /<TermTools\s*\/>/);

    // Shell pinned flags only pin directory, leaving git branch/changes and custom statusLine output intact
    const shellPinned = derivePinnedFlags({
      canSwitchAuth: false,
      onOpenAuthMenu: undefined,
      branch: 'main',
      onOpenUsage: undefined,
      cwdShort: '~/repo',
      info: { model: 'ignored', tool: 'shell' },
    });
    assert.deepEqual(shellPinned, {
      pinnedAccount: false,
      pinnedBranch: false,
      pinnedUsage: false,
      pinnedModel: false,
      pinnedDir: true,
    });
  });

  test('every i18n key referenced by GlobalStatusBar.tsx exists in both en and zh with matching placeholders', () => {
    const nsByVar = new Map();
    for (const m of src.matchAll(/const\s+([a-zA-Z_$][\w$]*)\s*=\s*getT\(['"]([^'"]+)['"]\)/g)) {
      nsByVar.set(m[1], m[2]);
    }
    assert.ok(nsByVar.size >= 4, 'Expected GlobalStatusBar.tsx to bind its i18n namespaces via getT(...)');

    const referenced = [];
    for (const [fnName, ns] of nsByVar.entries()) {
      const callRe = new RegExp(`\\b${fnName}\\(\\s*['"]([^'"]+)['"]`, 'g');
      for (const m of src.matchAll(callRe)) {
        referenced.push({ ns, key: m[1] });
      }
    }
    assert.ok(referenced.length >= 15, `Expected all GlobalStatusBar i18n keys to be discovered, found ${referenced.length}`);

    const cache = new Map();
    const load = (lang, ns) => {
      const k = `${lang}:${ns}`;
      if (!cache.has(k)) cache.set(k, readLocale(lang, ns));
      return cache.get(k);
    };

    for (const { ns, key } of referenced) {
      const en = load('en', ns);
      const zh = load('zh', ns);
      assert.equal(typeof en[key], 'string', `Missing English i18n key ${ns}.${key}`);
      assert.equal(typeof zh[key], 'string', `Missing Chinese i18n key ${ns}.${key}`);
      assert.deepEqual(
        extractPlaceholders(zh[key]),
        extractPlaceholders(en[key]),
        `Placeholder mismatch between en and zh for ${ns}.${key}`,
      );
    }
  });

  test('GlobalStatusBar.tsx and globalStatusBarHelpers.ts contain zero CJK characters and zero concrete AI agent names', () => {
    for (const [name, content] of [
      ['GlobalStatusBar.tsx', src],
      ['globalStatusBarHelpers.ts', helperSrc],
    ]) {
      assert.equal(CJK_RE.test(content), false, `${name} must contain zero Chinese characters`);
      assert.equal(CONCRETE_AGENT_RE.test(content), false, `${name} must contain zero concrete AI agent names`);
    }
  });
});

describe('global-status-bar.css contracts', () => {
  const css = readSrc('styles/global-status-bar.css');
  const tokensCss = readSrc('styles/tokens.css');

  test('has balanced braces, 32px fixed height, left-attached flex: 1 1 0 custom slot, mobile hide media query, and flush slot rules', () => {
    assertBalancedCssBraces(css, 'global-status-bar.css');
    assert.match(css, /\.global-statusbar\s*\{[\s\S]*?height:\s*32px;/);
    assert.match(css, /\.global-statusbar\s*\{[\s\S]*?min-height:\s*32px;/);
    assert.match(css, /\.global-statusbar\s*\{[\s\S]*?flex-shrink:\s*0;/);
    assert.match(css, /\.global-statusbar\s*\{[\s\S]*?width:\s*100%;/);
    assert.match(css, /\.gsb-center\s*\{[\s\S]*?flex:\s*1\s+1\s+0;[\s\S]*?justify-content:\s*flex-start;/);
    assert.doesNotMatch(css, /\.gsb-center\s*\{[\s\S]*?flex:\s*1\s+1\s+auto;/);
    assert.match(css, /@media\s*\(min-width:\s*761px\)\s*\{\s*\.toasts\s*\{\s*bottom:\s*calc\(42px\s*\+\s*env\(safe-area-inset-bottom\)\);\s*\}\s*\}/);
    assert.match(css, /@media\s*\(max-width:\s*760px\)\s*\{\s*\.global-statusbar\s*\{\s*display:\s*none;\s*\}\s*\}/);
    assert.match(css, /\.gsb-left\b/);
    assert.match(css, /\.gsb-right\b/);
    assert.match(css, /\.gsb-btn\b/);
    assert.match(css, /\.gsb-sep\b/);
    assert.match(css, /\.global-statusbar\s+\.status-line\.status-line-slot\b/);
    assert.match(css, /\.global-statusbar\s+\.status-line\.status-line-slot::before\b/);
    // Guard against line-height: 1 clipping glyph descenders (g, y, p, q) on overflow: hidden text
    assert.match(css, /\.global-statusbar\s*\{[\s\S]*?line-height:\s*1\.4;/);
    assert.match(css, /\.gsb-text\s*\{[\s\S]*?line-height:\s*1\.4;/);
    assert.doesNotMatch(css, /line-height:\s*1;/, 'global-status-bar.css must not use line-height: 1 (clips descenders under overflow: hidden)');
  });

  test('uses only existing semantic CSS tokens with zero dark-mode parity blocks, CJK text, or concrete agent names', () => {
    const definedTokens = collectDefinedCssTokens(tokensCss);
    for (const m of stripCssComments(css).matchAll(/var\(\s*(--[a-z0-9-]+)\s*(?:,|\))/gi)) {
      assert.ok(definedTokens.has(m[1]), `global-status-bar.css references undefined CSS token ${m[1]}`);
    }
    assert.doesNotMatch(css, /prefers-color-scheme:\s*dark/, 'Use semantic tokens from tokens.css instead of custom dark blocks');
    assert.doesNotMatch(css, /data-theme='dark'|data-theme="dark"/, 'Use semantic tokens from tokens.css instead of custom dark blocks');
    assert.equal(CJK_RE.test(css), false, 'global-status-bar.css must contain zero Chinese characters');
    assert.equal(CONCRETE_AGENT_RE.test(css), false, 'global-status-bar.css must contain zero concrete AI agent names');
  });
});

describe('side-pane header usage/context consolidation and desktop composer alignment', () => {
  test('formatSideHeaderUsage combines compact usage metric with rounded context% cleanly', () => {
    const zero = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 };
    assert.equal(formatSideHeaderUsage(undefined, null), '');
    assert.equal(formatSideHeaderUsage(zero, null), '');
    assert.equal(formatSideHeaderUsage(zero, 0), '0%');
    assert.equal(formatSideHeaderUsage(zero, 18.4), '18%');
    assert.equal(formatSideHeaderUsage({ ...zero, inputTokens: 10_000, outputTokens: 2_300 }, 18), '12.3k · 18%');
    assert.equal(formatSideHeaderUsage({ ...zero, costUsd: 0.084 }, 25), '$0.084 · 25%');
    assert.equal(formatSideHeaderUsage({ ...zero, credits: 1.5 }, 12), '1.5c · 12%');
    assert.equal(formatSideHeaderUsage({ ...zero, inputTokens: 640 }, null), '640');
    assert.equal(formatSideHeaderUsage(zero, Number.NaN), '');
  });

  test('SideChatTab, ReviewTab, and NoteAiSidePane move desktop status into header usage triggers without bottom double status bar', () => {
    const sideSrc = readSrc('components/SideChatTab.tsx');
    const revSrc = readSrc('components/ReviewTab.tsx');
    const noteSideSrc = readSrc('components/notes/NoteAiSidePane.tsx');
    const reviewCss = readSrc('styles/review-git.css');

    // SideChatTab gates bottom StatusLine strictly to mobileViewport and formats header usage with context%
    assert.match(sideSrc, /fmtCompactUsageWithContext\(info\.usage,\s*info\.contextPercent\)/);
    assert.match(sideSrc, /\{mobileViewport\s*&&\s*\(\s*<StatusLine\b[\s\S]*?compact/);

    // ReviewTab exposes header usage+context button opening UsageDialog and gates bottom StatusLine to mobileViewport
    assert.match(revSrc, /fmtCompactUsageWithContext\(info\.usage,\s*info\.contextPercent\)/);
    assert.match(revSrc, /className="wp-side-meta-btn wp-side-usage-btn"/);
    assert.match(revSrc, /<UsageDialog\s+hostId=\{hostId\}\s+info=\{info\}\s+onClose=\{\(\)\s*=>\s*setUsageOpen\(false\)\}\s*\/>/);
    assert.match(revSrc, /\{mobileViewport\s*&&\s*<StatusLine\s+hostId=\{hostId\}\s+info=\{info\}\s+events=\{data\.events\}\s+compact\s*\/>\}/);

    // NoteAiSidePane folds context% into header usage button and mounts zero inline StatusLine below its composer
    assert.match(noteSideSrc, /fmtCompactUsageWithContext\(activeInfo\.usage,\s*activeInfo\.contextPercent\)/);
    assert.equal(noteSideSrc.includes('<StatusLine'), false, 'NoteAiSidePane must not mount duplicate desktop StatusLine below composer');

    // Wider max-width on .wp-side-usage-btn prevents truncating combined usage + context% labels
    assert.match(reviewCss, /\.wp-side-usage-btn\s*\{[\s\S]*?max-width:\s*148px;/);
  });
});
