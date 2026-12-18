import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  AGENT_MRU_KEY,
  AGENT_MRU_MAX,
  getAgentMru,
  partitionManagementCatalog,
  partitionOverflowAgents,
  queryAgentCatalog,
  recordAgentUse,
  resolveHostAgentCatalog,
} from '../src/agentCatalog.ts';
import { defaultCapabilitiesFor, offlineBuiltinAgentIds } from '../src/types.ts';

function makeAgent(id, overrides = {}) {
  return {
    id,
    displayName: overrides.displayName ?? id.toUpperCase(),
    custom: overrides.custom ?? id.startsWith('acp:'),
    enabled: overrides.enabled ?? true,
    available: overrides.available ?? true,
    path: overrides.path ?? `/usr/local/bin/${id}`,
    version: overrides.version ?? '1.0.0',
    color: overrides.color ?? '#2563eb',
    accountCount: overrides.accountCount ?? 0,
    activeAccountLabel: overrides.activeAccountLabel ?? null,
    capabilities: {
      ...defaultCapabilitiesFor(id.startsWith('acp:') ? 'acp' : id),
      ...(overrides.capabilities ?? {}),
    },
  };
}

function withMockStorage(fn) {
  const prev = globalThis.localStorage;
  const store = new Map();
  globalThis.localStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => {
      store.set(k, String(v));
    },
    removeItem: (k) => {
      store.delete(k);
    },
    clear: () => store.clear(),
  };
  try {
    return fn(store);
  } finally {
    if (prev === undefined) delete globalThis.localStorage;
    else globalThis.localStorage = prev;
  }
}

describe('agentCatalog pure module', () => {
  test('two-layer merge: v2 hello.agents merges with hello.tools workspace kinds', () => {
    const builtins = Array.from({ length: 15 }, (_, i) =>
      makeAgent(`builtin-${i}`, { displayName: `Agent ${i}`, available: i < 8 }),
    );
    const customs = Array.from({ length: 5 }, (_, i) =>
      makeAgent(`acp:custom-${i}`, {
        displayName: `Custom ${i}`,
        custom: true,
        available: i < 3,
        enabled: i !== 4,
        capabilities: { mcp: i !== 2 },
      }),
    );
    const hello = {
      agents: [...builtins, ...customs],
      tools: [
        { kind: 'shell', available: true, path: '/bin/zsh', version: '5.9', structured: false },
        { kind: 'files', available: true, path: null, version: null, structured: false },
        { kind: 'browser', available: false, path: null, version: null, structured: false },
      ],
    };

    const full = resolveHostAgentCatalog(hello, { includeWorkspace: true });
    assert.equal(full.filter((x) => x.category === 'ai').length, 20);
    assert.equal(full.filter((x) => x.category === 'workspace').length, 3);
    const shell = full.find((x) => x.id === 'shell');
    const files = full.find((x) => x.id === 'files');
    const browser = full.find((x) => x.id === 'browser');
    assert.equal(shell?.available, true);
    assert.equal(shell?.path, '/bin/zsh');
    assert.equal(shell?.version, '5.9');
    assert.equal(files?.available, true);
    assert.equal(browser?.available, false);

    // Built-in agents are always enabled under 1C even if input carries enabled: false.
    const forcedBuiltIn = resolveHostAgentCatalog(
      { agents: [makeAgent('builtin-x', { enabled: false, custom: false })] },
      { includeShellOnly: true },
    );
    assert.equal(forcedBuiltIn.find((x) => x.id === 'builtin-x')?.enabled, true);
    assert.equal(forcedBuiltIn.some((x) => x.id === 'files'), false);
  });

  test('two-layer merge: v1 / partial hello.tools + offlineFallback + draftAcpAgents overlay', () => {
    const partialHello = {
      tools: [
        { kind: 'claude', available: true, path: '/bin/claude', version: '2.1.3', structured: true, accountCount: 2, activeAccountLabel: 'work@co' },
        { kind: 'codex', available: true, path: '/bin/codex', version: '0.160.1', structured: true },
        { kind: 'shell', available: true, path: '/bin/zsh', version: '5.9', structured: false },
      ],
      acpAgents: [
        { id: 'live-acp', name: 'Live ACP Old', enabled: true, available: true, path: '/bin/live-acp', version: '0.5.0', color: '#10b981' },
      ],
    };

    const catalog = resolveHostAgentCatalog(partialHello, {
      offlineFallback: true,
      includeWorkspace: true,
      draftAcpAgents: [
        { id: 'live-acp', name: 'Live ACP Renamed', enabled: false, color: '#ef4444', passMcpServers: false },
        { id: 'brand-new', name: 'Unsaved ACP', enabled: true, passMcpServers: true },
        { id: 'v1-passthrough', name: 'V1 Live Passthrough', enabled: true, available: true, passMcpServers: true },
      ],
    });

    const expectedBuiltinCount = offlineBuiltinAgentIds().filter((id) => id !== 'acp').length;
    const builtins = catalog.filter((x) => x.category === 'ai' && !x.custom);
    assert.equal(builtins.length, expectedBuiltinCount);

    const claude = catalog.find((x) => x.id === 'claude');
    assert.equal(claude?.available, true);
    assert.equal(claude?.accountCount, 2);
    assert.equal(claude?.activeAccountLabel, 'work@co');

    const liveAcp = catalog.find((x) => x.id === 'acp:live-acp');
    assert.equal(liveAcp?.displayName, 'Live ACP Renamed');
    assert.equal(liveAcp?.enabled, false);
    assert.equal(liveAcp?.available, true, 'live availability must be preserved over draft');
    assert.equal(liveAcp?.capabilities.mcp, false);
    assert.equal(liveAcp?.isDraftOnly, false);

    const unsaved = catalog.find((x) => x.id === 'acp:brand-new');
    assert.equal(unsaved?.available, false);
    assert.equal(unsaved?.isDraftOnly, true);

    const v1Live = catalog.find((x) => x.id === 'acp:v1-passthrough');
    assert.equal(v1Live?.available, true);
    assert.equal(v1Live?.isDraftOnly, false, 'entries with explicit live available must not be marked draft-only');

    // Missing workspace kinds fall back to available: false when offlineFallback is true.
    assert.equal(catalog.find((x) => x.id === 'shell')?.available, true);
    assert.equal(catalog.find((x) => x.id === 'files')?.available, false);
    assert.equal(catalog.find((x) => x.id === 'browser')?.available, false);
  });

  test('offline host (hello == null) with offlineFallback produces built-in AI and unavailable workspace tools', () => {
    const items = resolveHostAgentCatalog(null, { offlineFallback: true, includeWorkspace: true });
    assert.ok(items.some((x) => x.category === 'ai'));
    assert.ok(items.every((x) => x.available === false));
    assert.deepEqual(
      items.filter((x) => x.category === 'workspace').map((x) => x.id),
      ['shell', 'files', 'browser'],
    );
  });

  test('capability predicates: structured, mcp, authMode, quota, isBot, and custom enabled', () => {
    const items = resolveHostAgentCatalog({
      agents: [
        makeAgent('a-full', { capabilities: { structured: true, mcp: true, authMode: 'accounts', quota: true } }),
        makeAgent('a-nomcp', { capabilities: { structured: true, mcp: false, authMode: 'none', quota: false } }),
        makeAgent('a-unavail', { available: false, capabilities: { structured: true, mcp: true } }),
        makeAgent('acp:mcp-on', { custom: true, enabled: true, available: true, capabilities: { structured: true, mcp: true } }),
        makeAgent('acp:mcp-off', { custom: true, enabled: true, available: true, capabilities: { structured: true, mcp: false } }),
        makeAgent('acp:disabled', { custom: true, enabled: false, available: true, capabilities: { structured: true, mcp: true } }),
      ],
    });

    const copilot = queryAgentCatalog(items, {
      requireAvailable: true,
      requireEnabled: true,
      requireStructured: true,
      requireMcp: true,
      category: 'ai',
    });
    assert.deepEqual(copilot.flat.map((x) => x.id), ['a-full', 'acp:mcp-on']);

    const bots = queryAgentCatalog(items, { isBot: true });
    assert.deepEqual(bots.flat.map((x) => x.id), ['a-full']);

    const auth = queryAgentCatalog(items, { requireAuth: true });
    assert.deepEqual(auth.flat.map((x) => x.id), ['a-full']);

    const quota = queryAgentCatalog(items, { requireQuota: true });
    assert.deepEqual(quota.flat.map((x) => x.id), ['a-full']);
  });

  test('MRU storage guards missing/throwing localStorage, caps at 20, skips workspace tools, and has no pins', () => {
    const prev = globalThis.localStorage;
    delete globalThis.localStorage;
    try {
      assert.deepEqual(getAgentMru(), []);
      assert.deepEqual(recordAgentUse('agent-a'), ['agent-a']);
    } finally {
      if (prev !== undefined) globalThis.localStorage = prev;
    }

    withMockStorage((store) => {
      assert.deepEqual(recordAgentUse('shell'), []);
      assert.deepEqual(recordAgentUse('files'), []);
      assert.deepEqual(recordAgentUse('browser'), []);
      assert.deepEqual(recordAgentUse(''), []);

      for (let i = 0; i < 25; i++) recordAgentUse(`agent-${i}`);
      const mru = getAgentMru();
      assert.equal(mru.length, AGENT_MRU_MAX);
      assert.equal(mru[0], 'agent-24');
      assert.equal(mru[19], 'agent-5');

      // Re-recording moves existing entry to front without duplicates.
      recordAgentUse('agent-10');
      const updated = getAgentMru();
      assert.equal(updated[0], 'agent-10');
      assert.equal(updated.filter((x) => x === 'agent-10').length, 1);

      assert.equal(store.has(AGENT_MRU_KEY), true);
      assert.equal(store.has('agent-pins'), false);
    });
  });

  test('queryAgentCatalog threshold (<=6 vs >6), MRU deduplication, and fuzzy search across displayName/id/slug', () => {
    const small = Array.from({ length: 6 }, (_, i) => makeAgent(`ag-${i}`, { displayName: `Alpha ${i}` }));
    const smallRes = queryAgentCatalog(resolveHostAgentCatalog({ agents: small }), {
      mru: ['ag-2', 'ag-4'],
    });
    assert.equal(smallRes.showSearch, false);
    assert.equal(smallRes.groups.some((g) => g.key === 'recent'), false);

    const large = resolveHostAgentCatalog(
      {
        agents: [
          ...Array.from({ length: 8 }, (_, i) => makeAgent(`ag-${i}`, { displayName: `Alpha ${i}` })),
          makeAgent('acp:cline-local', { displayName: 'Cline Local', custom: true }),
          makeAgent('acp:aider-pro', { displayName: 'Aider Pro', custom: true }),
        ],
        tools: [{ kind: 'shell', available: true, structured: false }],
      },
      { includeShellOnly: true },
    );
    const largeRes = queryAgentCatalog(large, {
      mru: ['acp:cline-local', 'ag-5', 'ag-2', 'ag-7', 'ag-1', 'nonexistent'],
    });
    assert.equal(largeRes.showSearch, true);
    const recentGroup = largeRes.groups.find((g) => g.key === 'recent');
    assert.deepEqual(
      recentGroup?.items.map((x) => x.id),
      ['acp:cline-local', 'ag-5', 'ag-2', 'ag-7'],
    );
    // Flat list must have zero duplicates across recent and main groups.
    const flatIds = largeRes.flat.map((x) => x.id);
    assert.equal(new Set(flatIds).size, flatIds.length);
    assert.equal(flatIds.length, large.length);

    // Fuzzy search matches ACP slug and displayName.
    const searchRes = queryAgentCatalog(large, { query: 'cline-loc' });
    assert.equal(searchRes.groups.length, 1);
    assert.equal(searchRes.groups[0].key, 'search');
    assert.equal(searchRes.flat[0]?.id, 'acp:cline-local');
  });

  test('partitionManagementCatalog folds uninstalled, promotes exceptions, and searches through folded items', () => {
    const items = resolveHostAgentCatalog({
      agents: [
        makeAgent('inst-1', { displayName: 'Installed One', available: true }),
        makeAgent('uninst-acc', { displayName: 'Ghost With Account', available: false, accountCount: 2 }),
        makeAgent('uninst-ovr', { displayName: 'Ghost With Override', available: false }),
        makeAgent('uninst-plain', { displayName: 'Plain Missing', available: false }),
      ],
    });

    const part = partitionManagementCatalog(items, {
      isPromoted: (item) => item.accountCount > 0 || item.id === 'uninst-ovr',
    });
    assert.equal(part.searching, false);
    assert.deepEqual(part.primary.map((x) => x.id), ['inst-1', 'uninst-acc', 'uninst-ovr']);
    assert.deepEqual(part.uninstalled.map((x) => x.id), ['uninst-plain']);

    const searched = partitionManagementCatalog(items, {
      query: 'plain',
      isPromoted: (item) => item.accountCount > 0,
    });
    assert.equal(searched.searching, true);
    assert.deepEqual(searched.primary.map((x) => x.id), ['uninst-plain']);
    assert.deepEqual(searched.uninstalled, []);
  });

  test('partitionOverflowAgents keeps active visible, pushes zero-count to overflow, freezes order, and handles 50 agents', () => {
    const items = Array.from({ length: 50 }, (_, i) => ({
      id: `tool-${i}`,
      count: i < 20 ? (i * 7) % 19 + 1 : 0,
      pending: i >= 45,
    }));

    // While scanning (freezeOrder: true), non-zero input order stays frozen and 0-count pending tools go to overflow.
    const frozen = partitionOverflowAgents(items, {
      maxVisible: 5,
      activeId: '',
      keepZeroCountInOverflow: true,
      freezeOrder: true,
    });
    assert.deepEqual(frozen.visible.map((x) => x.id), ['tool-0', 'tool-1', 'tool-2', 'tool-3', 'tool-4']);
    assert.equal(frozen.visible.length + frozen.overflow.length, 50);
    assert.equal(frozen.visible.some((x) => x.count === 0), false);

    // After scan (freezeOrder: false), highest counts surface and activeId never lands in overflow.
    const settled = partitionOverflowAgents(items, {
      maxVisible: 4,
      activeId: 'tool-33',
      keepZeroCountInOverflow: true,
      freezeOrder: false,
    });
    assert.equal(settled.visible.length, 4);
    assert.ok(settled.visible.some((x) => x.id === 'tool-33'), 'activeId must stay in visible strip');
    assert.equal(settled.overflow.some((x) => x.id === 'tool-33'), false);
    assert.equal(settled.visible.length + settled.overflow.length, 50);
  });
});
