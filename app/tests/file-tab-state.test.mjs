import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  convertDiffTabToNormal,
  decidePostCloseAction,
  hasOtherTabForDiskPath,
  pickNextFallbackTab,
  renameOpenTabInPlace,
  replaceTabPath,
  resolveFallbackTab,
  stripVerbatimPath,
  upsertOpenTab,
} from '../src/fileTabState.ts';
import {
  diffTabPath,
  isCommitTabKey,
  isDiffTab,
  isDiskBackedTabKey,
  openFileFromFsRead,
  stripDiffTabPrefix,
} from '../src/fileTabPredicates.ts';

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('fileTabState path canonicalization', () => {
  test('stripVerbatimPath and openFileFromFsRead normalize Windows verbatim prefixes', () => {
    assert.equal(stripVerbatimPath('\\\\?\\D:\\repo\\src\\a.ts'), 'D:\\repo\\src\\a.ts');
    assert.equal(stripVerbatimPath('/home/user/a.ts'), '/home/user/a.ts');

    const text = openFileFromFsRead(
      { path: '\\\\?\\C:\\repo\\codex.rs', content: 'fn main() {}', binary: false, truncated: false, size: 12, modified: 1 },
      1,
    );
    assert.equal(text.path, 'C:\\repo\\codex.rs');

    const bin = openFileFromFsRead(
      { path: '\\\\?\\C:\\repo\\a.bin', content: '', binary: true, truncated: false, size: 4, modified: 2 },
      2,
    );
    assert.equal(bin.path, 'C:\\repo\\a.bin');
  });

  test('upsertOpenTab keeps tabs synchronized with daemon-expanded file.path', () => {
    // Tilde path requested, daemon returns expanded absolute path
    const tabs1 = upsertOpenTab([], '/home/gcpadmin/repo/codex.rs', '~/repo/codex.rs');
    assert.deepEqual(tabs1, ['/home/gcpadmin/repo/codex.rs']);

    // Existing unexpanded tab entry is replaced in place without duplicates
    const tabs2 = upsertOpenTab(['~/repo/codex.rs', '/home/gcpadmin/repo/other.rs'], '/home/gcpadmin/repo/codex.rs', '~/repo/codex.rs');
    assert.deepEqual(tabs2, ['/home/gcpadmin/repo/codex.rs', '/home/gcpadmin/repo/other.rs']);

    // Deduplicates when both spellings existed
    const tabs3 = upsertOpenTab(
      ['~/repo/codex.rs', '/home/gcpadmin/repo/codex.rs'],
      '/home/gcpadmin/repo/codex.rs',
      '~/repo/codex.rs',
    );
    assert.deepEqual(tabs3, ['/home/gcpadmin/repo/codex.rs']);

    // Respects maxTabs cap while keeping newly opened tab
    const capped = upsertOpenTab(['a', 'b', 'c'], 'd', 'd', 3);
    assert.deepEqual(capped, ['b', 'c', 'd']);
  });

  test('replaceTabPath does not resurrect a tab that was already closed', () => {
    assert.deepEqual(replaceTabPath(['/repo/a.ts'], 'untitled:Untitled-1', '/repo/saved.ts'), ['/repo/a.ts']);
    assert.deepEqual(replaceTabPath(['untitled:Untitled-1', '/repo/a.ts'], 'untitled:Untitled-1', '/repo/saved.ts'), [
      '/repo/saved.ts',
      '/repo/a.ts',
    ]);
    assert.deepEqual(replaceTabPath(['untitled:Untitled-1', '/repo/saved.ts'], 'untitled:Untitled-1', '/repo/saved.ts'), [
      '/repo/saved.ts',
    ]);
  });

  test('renameOpenTabInPlace renames open web tabs and refuses to resurrect closed ones', () => {
    assert.equal(renameOpenTabInPlace(['/repo/a.ts'], 'web:https://a.test', 'web:https://b.test'), null);
    assert.equal(renameOpenTabInPlace(['web:https://a.test'], 'web:https://a.test', 'web:https://a.test'), null);
    assert.deepEqual(
      renameOpenTabInPlace(['/repo/a.ts', 'web:https://a.test', '/repo/b.ts'], 'web:https://a.test', 'web:https://b.test'),
      ['/repo/a.ts', 'web:https://b.test', '/repo/b.ts'],
    );
    // Deduplicates if destination URL already existed in another tab
    assert.deepEqual(
      renameOpenTabInPlace(['web:https://b.test', 'web:https://a.test'], 'web:https://a.test', 'web:https://b.test'),
      ['web:https://b.test'],
    );
  });
});

describe('fileTabState post-close reconciliation', () => {
  test('emptying all tabs always clears active content even if activePath differs from the closed tab', () => {
    // Reproduces the exact bug: active tab B was closed (fallback loading A), then user closes A
    // while activePath is still B -> remainingTabs is [] -> MUST clear active file and cancel A's load.
    assert.deepEqual(
      decidePostCloseAction({
        remainingTabs: [],
        activePath: '/repo/other.rs',
        pendingPath: '/repo/codex.rs',
        closedPaths: new Set(['/repo/codex.rs']),
        preferredIndex: 0,
      }),
      { kind: 'clear' },
    );

    // Also covers closing the sole tab when activePath drifted
    assert.deepEqual(
      decidePostCloseAction({
        remainingTabs: [],
        activePath: '/home/u/codex.rs',
        pendingPath: null,
        closedPaths: new Set(['~/codex.rs']),
        preferredIndex: 0,
      }),
      { kind: 'clear' },
    );
  });

  test('closing a background tab preserves active tab unless it was the pending open target', () => {
    assert.deepEqual(
      decidePostCloseAction({
        remainingTabs: ['/repo/a.rs', '/repo/b.rs'],
        activePath: '/repo/b.rs',
        pendingPath: null,
        closedPaths: new Set(['/repo/c.rs']),
        preferredIndex: 2,
      }),
      { kind: 'keep' },
    );

    // User clicked C (still loading), then closed C while B is still active -> cancel C's load
    assert.deepEqual(
      decidePostCloseAction({
        remainingTabs: ['/repo/a.rs', '/repo/b.rs'],
        activePath: '/repo/b.rs',
        pendingPath: '/repo/c.rs',
        closedPaths: new Set(['/repo/c.rs']),
        preferredIndex: 2,
      }),
      { kind: 'cancel-pending' },
    );
  });

  test('closing the pending fallback target switches to the next surviving tab instead of stranding the closed active file', () => {
    // Tabs were [A, B, C], active C closed -> loading B; user closes B before B finishes -> activate A
    assert.deepEqual(
      decidePostCloseAction({
        remainingTabs: ['/repo/a.rs'],
        activePath: '/repo/c.rs',
        pendingPath: '/repo/b.rs',
        closedPaths: new Set(['/repo/b.rs']),
        preferredIndex: 1,
      }),
      { kind: 'activate', target: '/repo/a.rs' },
    );

    // Tabs were [A, B, C], active C closed -> loading B; user closes unrelated A -> keep B's in-flight load
    assert.deepEqual(
      decidePostCloseAction({
        remainingTabs: ['/repo/b.rs'],
        activePath: '/repo/c.rs',
        pendingPath: '/repo/b.rs',
        closedPaths: new Set(['/repo/a.rs']),
        preferredIndex: 0,
      }),
      { kind: 'keep' },
    );
  });

  test('keepTabs honors explicit preferredPath when switching away from closed active tab', () => {
    assert.deepEqual(
      decidePostCloseAction({
        remainingTabs: ['/repo/a.rs', '/repo/b.rs'],
        activePath: '/repo/c.rs',
        pendingPath: '/repo/b.rs',
        closedPaths: new Set(['/repo/c.rs']),
        preferredIndex: 0,
        preferredPath: '/repo/a.rs',
      }),
      { kind: 'activate', target: '/repo/a.rs' },
    );
  });

  test('pickNextFallbackTab radiates outward from preferredIndex skipping tried tabs', () => {
    assert.equal(pickNextFallbackTab(['a', 'b', 'c', 'd'], 2, new Set()), 'c');
    assert.equal(pickNextFallbackTab(['a', 'b', 'c', 'd'], 2, new Set(['c'])), 'b');
    assert.equal(pickNextFallbackTab(['a', 'b', 'c', 'd'], 2, new Set(['c', 'b'])), 'd');
    assert.equal(pickNextFallbackTab(['a', 'b', 'c', 'd'], 2, new Set(['c', 'b', 'd'])), 'a');
    assert.equal(pickNextFallbackTab(['a', 'b', 'c', 'd'], 2, new Set(['a', 'b', 'c', 'd'])), null);
    assert.equal(pickNextFallbackTab([], 0, new Set()), null);
  });
});

describe('resolveFallbackTab async race scenarios', () => {
  test('rapidly closing active tab B then remaining tab A while A is loading leaves tabs=[] and file=null', async () => {
    let tabs = ['/repo/codex.rs', '/repo/other.rs'];
    let activeFile = '/repo/other.rs';
    let pendingPath = null;
    let openSeq = 0;

    const loads = new Map();
    const loadTab = (path) => {
      const d = deferred();
      loads.set(path, d);
      return d.promise;
    };

    const closeTabSim = async (path) => {
      const idx = tabs.indexOf(path);
      tabs = tabs.filter((t) => t !== path);
      const action = decidePostCloseAction({
        remainingTabs: tabs,
        activePath: activeFile,
        pendingPath,
        closedPaths: new Set([path]),
        preferredIndex: idx >= 0 ? idx : tabs.length - 1,
      });
      if (action.kind === 'keep') return;
      if (action.kind === 'cancel-pending') {
        openSeq++;
        pendingPath = null;
        return;
      }
      if (action.kind === 'clear') {
        openSeq++;
        pendingPath = null;
        activeFile = null;
        return;
      }
      const seq = ++openSeq;
      const outcome = await resolveFallbackTab({
        getTabs: () => tabs,
        isStale: () => openSeq !== seq,
        preferredIndex: idx,
        preferredPath: action.target,
        onAttempt: (p) => {
          pendingPath = p;
        },
        load: loadTab,
      });
      if (openSeq === seq) pendingPath = null;
      if (outcome.status === 'stale') return;
      activeFile = outcome.status === 'loaded' ? outcome.value : null;
    };

    // 1. User closes active tab other.rs -> fallback starts loading codex.rs over network
    const closeB = closeTabSim('/repo/other.rs');
    assert.deepEqual(tabs, ['/repo/codex.rs']);
    assert.equal(pendingPath, '/repo/codex.rs');
    assert.ok(loads.has('/repo/codex.rs'));

    // 2. Before codex.rs finishes loading, user closes codex.rs (the last tab!)
    await closeTabSim('/repo/codex.rs');
    assert.deepEqual(tabs, []);
    assert.equal(activeFile, null);
    assert.equal(pendingPath, null);

    // 3. Delayed network response for codex.rs arrives -> MUST NOT resurrect codex.rs
    loads.get('/repo/codex.rs').resolve('/repo/codex.rs');
    await closeB;

    assert.deepEqual(tabs, []);
    assert.equal(activeFile, null);
  });

  test('closing 3 tabs rapidly [A, B, C] from right to left never leaves stale content', async () => {
    let tabs = ['A', 'B', 'C'];
    let activeFile = 'C';
    let pendingPath = null;
    let openSeq = 0;
    const loads = new Map();

    const closeTabSim = async (path) => {
      const idx = tabs.indexOf(path);
      tabs = tabs.filter((t) => t !== path);
      const action = decidePostCloseAction({
        remainingTabs: tabs,
        activePath: activeFile,
        pendingPath,
        closedPaths: new Set([path]),
        preferredIndex: idx >= 0 ? idx : tabs.length - 1,
      });
      if (action.kind === 'keep') return;
      if (action.kind === 'clear') {
        openSeq++;
        pendingPath = null;
        activeFile = null;
        return;
      }
      if (action.kind === 'cancel-pending') {
        openSeq++;
        pendingPath = null;
        return;
      }
      const seq = ++openSeq;
      const outcome = await resolveFallbackTab({
        getTabs: () => tabs,
        isStale: () => openSeq !== seq,
        preferredIndex: idx,
        preferredPath: action.target,
        onAttempt: (p) => {
          pendingPath = p;
        },
        load: (p) => {
          const d = deferred();
          loads.set(p, d);
          return d.promise;
        },
      });
      if (openSeq === seq) pendingPath = null;
      if (outcome.status === 'stale') return;
      activeFile = outcome.status === 'loaded' ? outcome.value : null;
    };

    const pC = closeTabSim('C'); // loads B
    assert.equal(pendingPath, 'B');
    const pB = closeTabSim('B'); // cancels B, loads A
    assert.equal(pendingPath, 'A');
    await closeTabSim('A'); // cancels A, clears activeFile
    assert.deepEqual(tabs, []);
    assert.equal(activeFile, null);

    // Resolve both in-flight loads out of order
    loads.get('A').resolve('A');
    loads.get('B').resolve('B');
    await Promise.all([pC, pB]);

    assert.deepEqual(tabs, []);
    assert.equal(activeFile, null);
  });

  test('fallback skips unreadable tabs and falls through to the next readable surviving tab or clears when none succeed', async () => {
    const tabs = ['good.rs', 'broken.rs'];
    const attempted = [];
    const outcome = await resolveFallbackTab({
      getTabs: () => tabs,
      isStale: () => false,
      preferredIndex: 1,
      onAttempt: (p) => attempted.push(p),
      load: async (p) => (p === 'broken.rs' ? null : `loaded:${p}`),
    });
    assert.deepEqual(attempted, ['broken.rs', 'good.rs']);
    assert.deepEqual(outcome, { status: 'loaded', requestedPath: 'good.rs', value: 'loaded:good.rs' });

    const allBroken = await resolveFallbackTab({
      getTabs: () => ['bad1.rs', 'bad2.rs'],
      isStale: () => false,
      preferredIndex: 1,
      load: async () => null,
    });
    assert.deepEqual(allBroken, { status: 'empty' });
  });

  test('fallback continues to another surviving tab if its target is removed mid-flight without bumping seq', async () => {
    // Mirrors the external side-chat deletion fallback where isStale only checks fileRef
    let tabs = ['A', 'B'];
    const dB = deferred();
    const dA = deferred();
    const run = resolveFallbackTab({
      getTabs: () => tabs,
      isStale: () => false,
      preferredIndex: 1,
      load: (p) => (p === 'B' ? dB.promise : dA.promise),
    });

    // User closes B while B is loading, leaving A open
    tabs = ['A'];
    dB.resolve('loaded:B');
    // Allow microtask for B to settle and loop to request A
    await Promise.resolve();
    await Promise.resolve();
    dA.resolve('loaded:A');

    const outcome = await run;
    assert.deepEqual(outcome, { status: 'loaded', requestedPath: 'A', value: 'loaded:A' });
  });
});

describe('independent diff tabs and shared draft helpers', () => {
  test('diffTabPath, isDiffTab, stripDiffTabPrefix, and isDiskBackedTabKey classify tab keys cleanly', () => {
    assert.equal(isDiffTab('diff:/repo/src/a.ts'), true);
    assert.equal(isDiffTab('/repo/src/a.ts'), false);
    assert.equal(isDiffTab('diff:'), false);
    assert.equal(diffTabPath('/repo/src/a.ts'), 'diff:/repo/src/a.ts');
    assert.equal(diffTabPath('diff:/repo/src/a.ts'), 'diff:/repo/src/a.ts');
    assert.equal(diffTabPath('\\\\?\\D:\\repo\\a.ts'), 'diff:D:\\repo\\a.ts');
    assert.equal(stripDiffTabPrefix('diff:\\\\?\\D:\\repo\\a.ts'), 'D:\\repo\\a.ts');
    assert.equal(stripDiffTabPrefix('/repo/src/a.ts'), '/repo/src/a.ts');

    assert.equal(isCommitTabKey('git:abc1234:src/a.ts'), true);
    assert.equal(isCommitTabKey('git:abc1234..def5678:src/a.ts'), true);
    assert.equal(isCommitTabKey('diff:/repo/src/a.ts'), false);

    assert.equal(isDiskBackedTabKey('/repo/src/a.ts'), true);
    assert.equal(isDiskBackedTabKey('diff:/repo/src/a.ts'), true);
    assert.equal(isDiskBackedTabKey('git:abc1234:src/a.ts'), false);
    assert.equal(isDiskBackedTabKey('side:s1'), false);
    assert.equal(isDiskBackedTabKey('review:r1'), false);
    assert.equal(isDiskBackedTabKey('web:https://example.com'), false);
    assert.equal(isDiskBackedTabKey('aiweb:s1'), false);
    assert.equal(isDiskBackedTabKey('untitled:Untitled-1'), false);
  });

  test('hasOtherTabForDiskPath detects surviving sibling normal/diff tabs across Windows casing', () => {
    const tabs = ['D:\\Repo\\a.ts', 'diff:d:/repo/a.ts', '/repo/b.ts'];
    assert.equal(hasOtherTabForDiskPath(tabs, new Set(['diff:d:/repo/a.ts']), 'D:\\Repo\\a.ts'), true);
    assert.equal(hasOtherTabForDiskPath(tabs, new Set(['D:\\Repo\\a.ts']), 'd:/repo/a.ts'), true);
    assert.equal(
      hasOtherTabForDiskPath(tabs, new Set(['D:\\Repo\\a.ts', 'diff:d:/repo/a.ts']), 'D:\\Repo\\a.ts'),
      false,
    );
    assert.equal(hasOtherTabForDiskPath(tabs, new Set(['/repo/b.ts']), '/repo/b.ts'), false);
  });

  test('convertDiffTabToNormal replaces in place or deduplicates into existing normal tab', () => {
    // Only diff tab open -> converts in place to normal tab
    assert.deepEqual(
      convertDiffTabToNormal(['/repo/x.ts', 'diff:/repo/a.ts', '/repo/y.ts'], 'diff:/repo/a.ts'),
      { tabs: ['/repo/x.ts', '/repo/a.ts', '/repo/y.ts'], targetPath: '/repo/a.ts' },
    );

    // Both normal and diff tabs open -> drops diff tab and focuses existing normal tab (preserving Windows spelling)
    assert.deepEqual(
      convertDiffTabToNormal(['D:\\Repo\\A.ts', '/repo/x.ts', 'diff:d:/repo/a.ts'], 'diff:d:/repo/a.ts'),
      { tabs: ['D:\\Repo\\A.ts', '/repo/x.ts'], targetPath: 'D:\\Repo\\A.ts' },
    );
  });
});
