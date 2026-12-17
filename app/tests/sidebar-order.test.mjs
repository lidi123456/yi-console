import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  EMPTY_SIDEBAR_ORDER,
  applyOptimisticScopeOrder,
  buildDirectoryVisualItems,
  buildFullDirOrderKeys,
  buildOrderedDirGroups,
  buildRecentDirGroups,
  buildRecentOrderSnapshot,
  createSidebarOrderSync,
  isSidebarOrderEmpty,
  moveDirectorySubsetByStep,
  moveDirectoryVisualItemByStep,
  moveIdByStep,
  normDirKey,
  normalizeSidebarOrder,
  reorderDirectorySubset,
  reorderDirectoryVisualItems,
  reorderFlatIds,
  reorderSubsequenceSlots,
  sortSessionsByOrder,
} from '../src/sidebarOrder.ts';

const ZERO_USAGE = {
  inputTokens: 0,
  outputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  costUsd: 0,
  credits: 0,
};

function makeSession(overrides = {}) {
  return {
    id: 's1',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/repo/alpha',
    title: 'Sample session',
    status: 'idle',
    externalId: null,
    createdAt: 1_700_000_000_000,
    updatedAt: 1_700_000_010_000,
    lastSeq: 4,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
    ...overrides,
  };
}

describe('sidebarOrder pure helpers', () => {
  test('normDirKey normalizes slashes, trailing separators, root path, and Windows Unicode drive casing', () => {
    assert.equal(normDirKey('/repo/alpha/'), '/repo/alpha');
    assert.equal(normDirKey('  /repo/alpha///  '), '/repo/alpha');
    assert.equal(normDirKey('/'), '/');
    assert.equal(normDirKey('C:\\Work\\Repo\\'), 'c:/work/repo');
    assert.equal(normDirKey('C:\\Work\\Café\\Übung\\'), 'c:/work/café/übung');
    assert.equal(normDirKey('d:/Work/Repo'), 'd:/work/repo');
    assert.equal(normDirKey(''), '');
  });

  test('sortSessionsByOrder defaults to createdAt DESC and stays immune to updatedAt changes', () => {
    const s1 = makeSession({ id: 's1', createdAt: 100, updatedAt: 9999 });
    const s2 = makeSession({ id: 's2', createdAt: 300, updatedAt: 400 });
    const s3 = makeSession({ id: 's3', createdAt: 200, updatedAt: 500 });

    assert.deepEqual(
      sortSessionsByOrder([s1, s2, s3], undefined).map((s) => s.id),
      ['s2', 's3', 's1'],
    );

    // Custom order locks positions regardless of updatedAt spikes; unlisted new session goes to top.
    const s4 = makeSession({ id: 's4', createdAt: 400, updatedAt: 400 });
    assert.deepEqual(
      sortSessionsByOrder([s1, s2, s3, s4], ['s1', 's3', 's2']).map((s) => s.id),
      ['s4', 's1', 's3', 's2'],
    );
  });

  test('buildOrderedDirGroups stabilizes directory order on new sessions and respects manual dir order', () => {
    const a1 = makeSession({ id: 'a1', cwd: '/repo/a', createdAt: 100, updatedAt: 100 });
    const a2 = makeSession({ id: 'a2', cwd: '/repo/a', createdAt: 500, updatedAt: 9999 });
    const b1 = makeSession({ id: 'b1', cwd: '/repo/b', createdAt: 200, updatedAt: 200 });
    const c1 = makeSession({ id: 'c1', cwd: 'C:\\Repo\\C', createdAt: 300, updatedAt: 300 });
    const side = makeSession({ id: 'side', cwd: '/repo/b', createdAt: 900, parentId: 'b1', sideChat: true });
    const web = makeSession({ id: 'web', cwd: '/repo/web', tool: 'browser', createdAt: 999 });

    // Default dir order uses min(createdAt) DESC: c (300) -> b (200) -> a (100),
    // even though a has newer session a2 (500) and highest updatedAt (9999).
    const all = [a1, a2, b1, c1, side, web];
    const vis = [a1, a2, b1, c1];
    const groupsDefault = buildOrderedDirGroups(all, vis, EMPTY_SIDEBAR_ORDER);
    assert.deepEqual(
      groupsDefault.map((g) => g.dirKey),
      ['c:/repo/c', '/repo/b', '/repo/a'],
    );
    assert.deepEqual(
      groupsDefault[2].list.map((s) => s.id),
      ['a2', 'a1'],
    );

    // Manual dir order places /repo/a first; brand new dir /repo/d appears above manually ordered dirs.
    const d1 = makeSession({ id: 'd1', cwd: '/repo/d', createdAt: 600, updatedAt: 600 });
    const order = normalizeSidebarOrder({
      rev: 2,
      dirs: ['/repo/a/', 'c:/repo/c', '/repo/b'],
      groups: { '/repo/a': ['a1', 'a2'] },
    });
    const groupsCustom = buildOrderedDirGroups([...all, d1], [...vis, d1], order);
    assert.deepEqual(
      groupsCustom.map((g) => g.dirKey),
      ['/repo/d', '/repo/a', 'c:/repo/c', '/repo/b'],
    );
    assert.deepEqual(
      groupsCustom[1].list.map((s) => s.id),
      ['a1', 'a2'],
    );
    assert.deepEqual(buildFullDirOrderKeys([...all, d1], order), ['/repo/d', '/repo/a', 'c:/repo/c', '/repo/b']);
  });

  test('pinning and unpinning preserves the exact slot inside the directory session list', () => {
    const s1 = makeSession({ id: 's1', cwd: '/repo/a', createdAt: 100 });
    const s2 = makeSession({ id: 's2', cwd: '/repo/a', createdAt: 200, pinned: true });
    const s3 = makeSession({ id: 's3', cwd: '/repo/a', createdAt: 300 });
    const s4 = makeSession({ id: 's4', cwd: '/repo/a', createdAt: 400 });

    const order = normalizeSidebarOrder({
      rev: 1,
      pinned: ['s2'],
      groups: { '/repo/a': ['s1', 's2', 's3', 's4'] },
    });

    // While s2 is pinned, visible directory items are [s1, s3, s4], but fullIds retains [s1, s2, s3, s4].
    const [group] = buildOrderedDirGroups([s1, s2, s3, s4], [s1, s3, s4], order);
    assert.deepEqual(group.list.map((s) => s.id), ['s1', 's3', 's4']);
    assert.deepEqual(group.fullIds, ['s1', 's2', 's3', 's4']);

    // Drag s4 before s1 while s2 is pinned -> s2 stays at slot 1!
    const visuals = buildDirectoryVisualItems(group.list);
    const nextDirIds = reorderDirectoryVisualItems(group.fullIds, visuals, 's4', 's1', 'before');
    assert.deepEqual(nextDirIds, ['s4', 's2', 's1', 's3']);

    // Unpin s2 -> s2 reappears right in slot 1 (between s4 and s1).
    const s2Unpinned = { ...s2, pinned: false };
    const orderAfter = applyOptimisticScopeOrder(order, { scope: 'dir', dir: '/repo/a', ids: nextDirIds });
    const [restored] = buildOrderedDirGroups([s1, s2Unpinned, s3, s4], [s1, s2Unpinned, s3, s4], orderAfter);
    assert.deepEqual(restored.list.map((s) => s.id), ['s4', 's2', 's1', 's3']);
  });

  test('worktree card derives position from topmost member and moves as a unit or reorders internally', () => {
    const wt = { branch: 'feat/auth', repoRoot: '/repo/a' };
    const m1 = makeSession({ id: 'm1', cwd: '/wt/auth', createdAt: 500, worktree: wt });
    const a = makeSession({ id: 'a', cwd: '/repo/a', createdAt: 400 });
    const old = makeSession({ id: 'old1', cwd: '/repo/a', createdAt: 350 });
    const m2 = makeSession({ id: 'm2', cwd: '/wt/auth', createdAt: 300, worktree: wt });
    const b = makeSession({ id: 'b', cwd: '/repo/a', createdAt: 200 });

    const fullIds = ['m1', 'a', 'old1', 'm2', 'b'];
    const recent = [m1, a, m2, b];
    const visuals = buildDirectoryVisualItems(recent);
    assert.equal(visuals.length, 3);
    assert.equal(visuals[0].kind, 'worktree');
    assert.deepEqual(visuals[0].memberIds, ['m1', 'm2']);
    assert.equal(visuals[1].key, 'a');
    assert.equal(visuals[2].key, 'b');

    // Drag entire worktree card after `b` -> card members move together after `b`, while `old1` keeps slot 2.
    const movedCard = reorderDirectoryVisualItems(fullIds, visuals, visuals[0].key, 'b', 'after');
    assert.deepEqual(movedCard, ['a', 'b', 'old1', 'm1', 'm2']);

    // Drag m2 before m1 inside the card -> card's topmost slot (index 0) and non-members (`a`, `old1`, `b`) never move!
    const swappedInside = reorderDirectorySubset(fullIds, ['m1', 'm2'], 'm2', 'm1', 'before');
    assert.deepEqual(swappedInside, ['m2', 'a', 'old1', 'm1', 'b']);

    // Step-move card down via touch menu.
    const steppedCard = moveDirectoryVisualItemByStep(fullIds, visuals, visuals[0].key, 'down');
    assert.deepEqual(steppedCard, ['a', 'm1', 'old1', 'm2', 'b']);

    // Step-move member inside card up via touch menu.
    const steppedMember = moveDirectorySubsetByStep(fullIds, ['m1', 'm2'], 'm2', 'up');
    assert.deepEqual(steppedMember, ['m2', 'a', 'old1', 'm1', 'b']);
  });

  test('reordering expanded old sessions never disturbs unfolded recent sessions', () => {
    const fullIds = ['r1', 'o1', 'r2', 'o2', 'o3'];
    const next = reorderDirectorySubset(fullIds, ['o1', 'o2', 'o3'], 'o3', 'o1', 'before');
    assert.deepEqual(next, ['r1', 'o3', 'r2', 'o1', 'o2']);
    assert.deepEqual(reorderSubsequenceSlots(fullIds, ['r1', 'r2'], ['r2', 'r1']), ['r2', 'o1', 'r1', 'o2', 'o3']);
  });

  test('flat reorder, step moves, and optimistic scope updates handle no-ops and resets cleanly', () => {
    assert.equal(reorderFlatIds(['a', 'b', 'c'], 'a', 'b', 'before'), null);
    assert.deepEqual(reorderFlatIds(['a', 'b', 'c'], 'c', 'a', 'before'), ['c', 'a', 'b']);
    assert.deepEqual(reorderFlatIds(['a', 'b', 'c'], 'a', 'b', 'after'), ['b', 'a', 'c']);

    assert.equal(moveIdByStep(['a', 'b', 'c'], 'a', 'up'), null);
    assert.equal(moveIdByStep(['a', 'b', 'c'], 'c', 'down'), null);
    assert.deepEqual(moveIdByStep(['a', 'b', 'c'], 'c', 'top'), ['c', 'a', 'b']);
    assert.deepEqual(moveIdByStep(['a', 'b', 'c'], 'b', 'up'), ['b', 'a', 'c']);
    assert.deepEqual(moveIdByStep(['a', 'b', 'c'], 'a', 'down'), ['b', 'a', 'c']);

    assert.equal(isSidebarOrderEmpty(EMPTY_SIDEBAR_ORDER), true);
    const o1 = applyOptimisticScopeOrder(EMPTY_SIDEBAR_ORDER, { scope: 'pinned', ids: ['p2', 'p1'] });
    assert.equal(isSidebarOrderEmpty(o1), false);
    const o2 = applyOptimisticScopeOrder(o1, { scope: 'dir', dir: 'C:\\Work\\A\\', ids: ['s2', 's1'] });
    assert.deepEqual(o2.groups['c:/work/a'], ['s2', 's1']);
    const o3 = applyOptimisticScopeOrder(o2, { scope: 'dir', dir: 'c:/work/a', reset: true });
    assert.equal(o3.groups['c:/work/a'], undefined);
    assert.deepEqual(o3.pinned, ['p2', 'p1']);
    const o4 = applyOptimisticScopeOrder(o3, { scope: 'all', reset: true });
    assert.equal(isSidebarOrderEmpty(o4), true);

    const withFlat = applyOptimisticScopeOrder(o4, { scope: 'flat', ids: ['c', 'a', 'b'] });
    assert.deepEqual(withFlat.flat, ['c', 'a', 'b']);
    assert.equal(isSidebarOrderEmpty(withFlat), false);
    assert.equal(isSidebarOrderEmpty(applyOptimisticScopeOrder(withFlat, { scope: 'flat', reset: true })), true);
  });

  test('buildRecentDirGroups sorts directories by max(updatedAt) DESC and sessions by updatedAt DESC', () => {
    const aOld = makeSession({ id: 'a-old', cwd: '/repo/alpha', createdAt: 100, updatedAt: 900 });
    const aNew = makeSession({ id: 'a-new', cwd: '/repo/alpha/', createdAt: 500, updatedAt: 200 });
    const bMid = makeSession({ id: 'b-mid', cwd: '/repo/beta', createdAt: 800, updatedAt: 700 });

    const groups = buildRecentDirGroups([aNew, bMid, aOld]);
    assert.deepEqual(
      groups.map((g) => g.dirKey),
      ['/repo/alpha', '/repo/beta'],
      'directory with most recently active session sorts first',
    );
    assert.deepEqual(
      groups[0].list.map((s) => s.id),
      ['a-old', 'a-new'],
      'sessions inside directory sort by updatedAt DESC',
    );
  });

  test('buildRecentOrderSnapshot freezes exact recent visual order across all scopes with zero jump on switch', () => {
    const pOld = makeSession({ id: 'p-old', cwd: '/repo/pinned-only', pinned: true, createdAt: 100, updatedAt: 950 });
    const pNew = makeSession({ id: 'p-new', cwd: '/repo/alpha', pinned: true, createdAt: 400, updatedAt: 500 });
    const a1 = makeSession({ id: 'a1', cwd: '/repo/alpha', createdAt: 100, updatedAt: 900 });
    const a2 = makeSession({ id: 'a2', cwd: '/repo/alpha', createdAt: 800, updatedAt: 300 });
    const b1 = makeSession({ id: 'b1', cwd: '/repo/beta', createdAt: 900, updatedAt: 600 });
    const web1 = makeSession({ id: 'w1', tool: 'browser', cwd: '', createdAt: 200, updatedAt: 850 });
    const side = makeSession({ id: 'side', cwd: '/repo/alpha', parentId: 'a1', sideChat: true, createdAt: 999, updatedAt: 999 });

    const all = [a2, b1, pNew, pOld, a1, web1, side];
    const snap = buildRecentOrderSnapshot(all);

    assert.deepEqual(snap.pinned, ['p-old', 'p-new']);
    assert.deepEqual(snap.browsers, ['w1']);
    assert.deepEqual(snap.flat, ['p-old', 'a1', 'w1', 'b1', 'p-new', 'a2']);
    assert.deepEqual(snap.dirs, ['/repo/alpha', '/repo/beta', '/repo/pinned-only']);
    assert.deepEqual(snap.groups['/repo/alpha'], ['a1', 'p-new', 'a2']);
    assert.deepEqual(snap.groups['/repo/beta'], ['b1']);

    // Applying the snapshot in Fixed Order yields identical directory and session order to Recent Activity.
    const unpinnedNonBrowser = all.filter((s) => !s.sideChat && !s.pinned && s.tool !== 'browser');
    const recentGroups = buildRecentDirGroups(unpinnedNonBrowser);
    const fixedGroups = buildOrderedDirGroups(all, unpinnedNonBrowser, snap);
    assert.deepEqual(
      fixedGroups.map((g) => g.dirKey),
      recentGroups.map((g) => g.dirKey),
    );
    assert.deepEqual(
      fixedGroups.map((g) => g.list.map((s) => s.id)),
      recentGroups.map((g) => g.list.map((s) => s.id)),
    );
  });
});

describe('createSidebarOrderSync concurrency, monotonicity, and rollback', () => {
  function deferred() {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  }

  test('ri-1: external notification and refresh during queued local write do not overwrite expectedRev', async () => {
    const ui = { h1: { rev: 3, pinned: ['p1', 'p2'], dirs: [], browsers: [], groups: {} } };
    const sent = [];
    const conflicts = [];
    let getCalls = 0;
    const setGate = deferred();

    const sync = createSidebarOrderSync({
      rpcGet: async () => {
        getCalls++;
        return { rev: 4, pinned: ['p2', 'p1'], dirs: ['/remote'], browsers: [], groups: {} };
      },
      rpcSet: async (_hostId, params) => {
        sent.push(params);
        await setGate.promise;
        if (params.expectedRev !== 4) {
          throw { code: -32001, key: 'sidebar.orderConflict', message: 'conflict' };
        }
        return { rev: 5, pinned: params.ids ?? [], dirs: [], browsers: [], groups: {} };
      },
      getUiOrder: (h) => ui[h] ?? EMPTY_SIDEBAR_ORDER,
      setUiOrder: (h, o) => {
        ui[h] = o;
      },
      readLocal: () => null,
      writeLocal: () => {},
      clearLocal: () => {},
      isUnknownMethod: () => false,
      isConflict: (e) => e?.code === -32001,
      onConflict: (e) => conflicts.push(e),
      onError: () => {},
    });

    // Seed confirmed server state at rev 3 via initial notification.
    sync.onNotification('h1', { rev: 3, pinned: ['p1', 'p2'], dirs: [], browsers: [], groups: {} });

    // Queue write 1 and write 2 while write 1 is blocked on setGate.
    const w1 = sync.update('h1', { scope: 'pinned', ids: ['p2', 'p1'] });
    const w2 = sync.update('h1', { scope: 'dirs', ids: ['/local'] });

    // External notification AND a non-forced refresh arrive with rev 4 while writes are pending.
    sync.onNotification('h1', { rev: 4, pinned: ['p2', 'p1'], dirs: ['/remote'], browsers: [], groups: {} });
    await sync.refresh('h1');

    setGate.resolve();
    const [ok1, ok2] = await Promise.all([w1, w2]);

    assert.equal(sent.length, 1, 'second write must be cancelled after write 1 hits conflict');
    assert.equal(sent[0].expectedRev, 3, 'write 1 must use its captured base rev 3, not externally observed rev 4');
    assert.equal(ok1, false);
    assert.equal(ok2, false);
    assert.equal(conflicts.length, 1);
    assert.ok(getCalls >= 2, 'conflict recovery forces refresh');
    assert.deepEqual(ui.h1.dirs, ['/remote'], 'UI rolls back to authoritative server order after conflict');
    assert.equal(ui.h1.rev, 4);
  });

  test('ri-2: stale slow refresh cannot regress rev, and disconnect clears observed rev for DB reset', async () => {
    const ui = { h1: EMPTY_SIDEBAR_ORDER };
    const slowGet = deferred();
    let getIdx = 0;

    const sync = createSidebarOrderSync({
      rpcGet: async () => {
        getIdx++;
        if (getIdx === 1) return slowGet.promise;
        if (getIdx === 2) return { rev: 5, pinned: ['p9'], dirs: [], browsers: [], groups: {} };
        return { rev: 0, pinned: [], dirs: [], browsers: [], groups: {} };
      },
      rpcSet: async () => EMPTY_SIDEBAR_ORDER,
      getUiOrder: (h) => ui[h] ?? EMPTY_SIDEBAR_ORDER,
      setUiOrder: (h, o) => {
        ui[h] = o;
      },
      readLocal: () => null,
      writeLocal: () => {},
      clearLocal: () => {},
      isUnknownMethod: () => false,
      isConflict: () => false,
      onConflict: () => {},
      onError: () => {},
    });

    const r1 = sync.refresh('h1');
    const r2 = sync.refresh('h1');
    await r2;
    assert.equal(ui.h1.rev, 5);

    // Slow earlier refresh resolves with rev 1 -> must be ignored!
    slowGet.resolve({ rev: 1, pinned: ['old'], dirs: [], browsers: [], groups: {} });
    await r1;
    assert.equal(ui.h1.rev, 5);
    assert.deepEqual(ui.h1.pinned, ['p9']);

    // Disconnect clears observedRev and loaded state so a daemon DB reset back to rev 0 is accepted on reconnect.
    assert.equal(sync.hasLoaded('h1'), true);
    sync.onDisconnect('h1');
    assert.equal(sync.hasLoaded('h1'), false);
    sync.onNotification('h1', { rev: 0, pinned: [], dirs: ['/fresh'], browsers: [], groups: {} });
    assert.equal(sync.hasLoaded('h1'), true);
    assert.equal(ui.h1.rev, 0);
    assert.deepEqual(ui.h1.dirs, ['/fresh']);
  });

  test('ri-3: offline write failure rolls back to confirmedOrder snapshot and returns false', async () => {
    const ui = { h1: EMPTY_SIDEBAR_ORDER };
    const errors = [];
    let offline = false;

    const sync = createSidebarOrderSync({
      rpcGet: async () => {
        if (offline) throw new Error('network down');
        return { rev: 2, pinned: ['p1', 'p2'], dirs: ['/a', '/b'], browsers: [], groups: {} };
      },
      rpcSet: async (_h, params) => {
        if (offline) throw new Error('network down');
        return { rev: (params.expectedRev ?? 0) + 1, pinned: params.ids ?? [], dirs: ['/a', '/b'], browsers: [], groups: {} };
      },
      getUiOrder: (h) => ui[h] ?? EMPTY_SIDEBAR_ORDER,
      setUiOrder: (h, o) => {
        ui[h] = o;
      },
      readLocal: () => null,
      writeLocal: () => {},
      clearLocal: () => {},
      isUnknownMethod: () => false,
      isConflict: () => false,
      onConflict: () => {},
      onError: (e) => errors.push(e),
    });

    assert.equal(await sync.refresh('h1'), true);
    assert.deepEqual(ui.h1.pinned, ['p1', 'p2']);

    // Successful rapid consecutive writes advance writeBaseRev cleanly and return true.
    const okFast1 = sync.update('h1', { scope: 'pinned', ids: ['p2', 'p1'] });
    const okFast2 = sync.update('h1', { scope: 'pinned', ids: ['p1', 'p2'] });
    assert.deepEqual(await Promise.all([okFast1, okFast2]), [true, true]);
    assert.equal(ui.h1.rev, 4);

    // Go offline: both rpcSet and forced recovery rpcGet fail -> UI rolls back to confirmedOrder and returns false.
    offline = true;
    const okReset = await sync.update('h1', { scope: 'all', reset: true });
    assert.equal(okReset, false);
    assert.equal(errors.length, 1);
    assert.deepEqual(ui.h1.pinned, ['p1', 'p2'], 'optimistic reset must roll back when daemon and refresh fail');
    assert.deepEqual(ui.h1.dirs, ['/a', '/b']);
  });

  test('ri1-0: queue drain applies newer confirmedOrder when higher-rev notification arrived during rpcSet', async () => {
    const ui = { h1: EMPTY_SIDEBAR_ORDER };
    const setGate = deferred();

    const sync = createSidebarOrderSync({
      rpcGet: async () => EMPTY_SIDEBAR_ORDER,
      rpcSet: async () => {
        await setGate.promise;
        return { rev: 4, pinned: ['p2', 'p1'], dirs: ['/a'], browsers: [], groups: {} };
      },
      getUiOrder: (h) => ui[h] ?? EMPTY_SIDEBAR_ORDER,
      setUiOrder: (h, o) => {
        ui[h] = o;
      },
      readLocal: () => null,
      writeLocal: () => {},
      clearLocal: () => {},
      isUnknownMethod: () => false,
      isConflict: () => false,
      onConflict: () => {},
      onError: () => {},
    });

    sync.onNotification('h1', { rev: 3, pinned: ['p1', 'p2'], dirs: ['/a'], browsers: [], groups: {} });
    const w1 = sync.update('h1', { scope: 'pinned', ids: ['p2', 'p1'] });

    // While rpcSet (rev 4) is still in flight, a newer external rev 5 notification arrives.
    sync.onNotification('h1', { rev: 5, pinned: ['p2', 'p1'], dirs: ['/remote'], browsers: [], groups: {} });
    assert.deepEqual(ui.h1.dirs, ['/a'], 'UI keeps local optimistic view while write is still pending');

    // rpcSet finishes with older rev 4 -> draining queue must apply confirmedOrder (rev 5), not regress UI to rev 4.
    setGate.resolve();
    assert.equal(await w1, true);
    assert.equal(ui.h1.rev, 5);
    assert.deepEqual(ui.h1.dirs, ['/remote']);
  });

  test('ri1-1: disconnect rolls back optimistic UI for pending/queued writes and catch keeps epoch monotonic', async () => {
    const ui = { h1: EMPTY_SIDEBAR_ORDER };
    const gate1 = deferred();
    const w1Started = deferred();
    const setCalls = [];
    let failNextGet = false;

    const sync = createSidebarOrderSync({
      rpcGet: async () => {
        if (failNextGet) throw new Error('offline');
        return { rev: 1, pinned: ['p1', 'p2'], dirs: ['/a'], browsers: [], groups: {} };
      },
      rpcSet: async (_h, params) => {
        setCalls.push(params);
        if (setCalls.length === 1) {
          w1Started.resolve();
          await gate1.promise;
          return { rev: 2, pinned: ['p2', 'p1'], dirs: ['/a'], browsers: [], groups: {} };
        }
        return { rev: 99, pinned: [], dirs: ['/should-not-send'], browsers: [], groups: {} };
      },
      getUiOrder: (h) => ui[h] ?? EMPTY_SIDEBAR_ORDER,
      setUiOrder: (h, o) => {
        ui[h] = o;
      },
      readLocal: () => null,
      writeLocal: () => {},
      clearLocal: () => {},
      isUnknownMethod: () => false,
      isConflict: () => false,
      onConflict: () => {},
      onError: () => {},
    });

    assert.equal(await sync.refresh('h1'), true);

    // Case A: Write 1 in flight, Write 2 queued; disconnect rolls back UI immediately, then Write 1 settles (rev 2)
    // and Write 2 skips cleanly without leaving Write 2's optimistic dir change behind.
    const w1 = sync.update('h1', { scope: 'pinned', ids: ['p2', 'p1'] });
    const w2 = sync.update('h1', { scope: 'dirs', ids: ['/unsaved'] });
    assert.deepEqual(ui.h1.dirs, ['/unsaved']);
    await w1Started.promise;

    sync.onDisconnect('h1');
    assert.deepEqual(ui.h1.pinned, ['p1', 'p2'], 'disconnect rolls back unpersisted optimistic UI to confirmedOrder');
    assert.deepEqual(ui.h1.dirs, ['/a']);

    gate1.resolve();
    assert.deepEqual(await Promise.all([w1, w2]), [true, false]);
    assert.equal(setCalls.length, 1, 'queued write 2 must be skipped after disconnect');
    assert.equal(ui.h1.rev, 2);
    assert.deepEqual(ui.h1.pinned, ['p2', 'p1']);
    assert.deepEqual(ui.h1.dirs, ['/a']);

    // Case B: Queued write cancelled by disconnect before rpcSet starts rolls back optimistic UI immediately.
    const w3 = sync.update('h1', { scope: 'dirs', ids: ['/unsaved-2'] });
    assert.deepEqual(ui.h1.dirs, ['/unsaved-2']);
    sync.onDisconnect('h1');
    assert.deepEqual(ui.h1.dirs, ['/a']);
    assert.equal(await w3, false);
    assert.equal(setCalls.length, 1);

    // Case C: Monotonic epoch in catch — two disconnects while an older write is in flight must not allow
    // the failing write's catch block to regress epoch back onto an invalidated intermediate write's epoch.
    const f1Started = deferred();
    const gateFail = deferred();
    const monoCalls = [];
    const monoErrors = [];
    failNextGet = true;
    const monoUi = { h2: EMPTY_SIDEBAR_ORDER };
    const monoSync = createSidebarOrderSync({
      rpcGet: async () => {
        if (failNextGet) throw new Error('offline');
        return { rev: 1, pinned: ['p1'], dirs: ['/base'], browsers: [], groups: {} };
      },
      rpcSet: async (_h, params) => {
        monoCalls.push(params);
        if (monoCalls.length === 1) {
          f1Started.resolve();
          await gateFail.promise;
        }
        return { rev: 2, pinned: ['p1'], dirs: params.ids ?? [], browsers: [], groups: {} };
      },
      getUiOrder: (h) => monoUi[h] ?? EMPTY_SIDEBAR_ORDER,
      setUiOrder: (h, o) => {
        monoUi[h] = o;
      },
      readLocal: () => null,
      writeLocal: () => {},
      clearLocal: () => {},
      isUnknownMethod: () => false,
      isConflict: () => false,
      onConflict: () => {},
      onError: (e) => monoErrors.push(e),
    });

    monoSync.onNotification('h2', { rev: 1, pinned: ['p1'], dirs: ['/base'], browsers: [], groups: {} });
    const f1 = monoSync.update('h2', { scope: 'dirs', ids: ['/first'] }); // myEpoch = 0
    await f1Started.promise;
    monoSync.onDisconnect('h2'); // epoch -> 1
    const f2 = monoSync.update('h2', { scope: 'dirs', ids: ['/second'] }); // myEpoch = 1 (queued behind f1)
    monoSync.onDisconnect('h2'); // epoch -> 2 (must invalidate f2)

    gateFail.reject(new Error('socket closed')); // f1 catch runs: must NOT reset epoch back to 0 + 1 = 1!
    assert.deepEqual(await Promise.all([f1, f2]), [false, false]);
    assert.equal(monoErrors.length, 1, 'f1 actually reached catch block');
    assert.equal(monoCalls.length, 1, 'f2 must stay invalidated after second disconnect and f1 failure');
    assert.deepEqual(monoUi.h2.dirs, ['/base']);
  });

  test('ri-0: older daemon without flat scope degrades flat order locally without error toast or jump', async () => {
    const ui = { h1: EMPTY_SIDEBAR_ORDER };
    const errors = [];
    const rpcCalls = [];
    let localFlat = null;
    let daemonSupportsFlat = false;
    let daemonState = { rev: 0, pinned: [], dirs: [], browsers: [], groups: {} };

    const makeSync = () =>
      createSidebarOrderSync({
        rpcGet: async () => ({ ...daemonState }),
        rpcSet: async (_h, params) => {
          rpcCalls.push(params);
          if (params.scope === 'flat' && !daemonSupportsFlat) {
            throw new Error("unknown variant `flat`, expected one of `pinned`, `dirs`, `browsers`, `dir`, `all`");
          }
          if (params.scope === 'all' && params.reset) {
            daemonState = daemonSupportsFlat
              ? { rev: daemonState.rev + 1, pinned: [], dirs: [], browsers: [], flat: [], groups: {} }
              : { rev: daemonState.rev + 1, pinned: [], dirs: [], browsers: [], groups: {} };
            return { ...daemonState };
          }
          if (params.scope === 'all' && params.order) {
            // Simulate older daemon silently stripping unknown `flat` field while keeping dirs/groups/pinned.
            daemonState = {
              rev: daemonState.rev + 1,
              pinned: [...params.order.pinned],
              dirs: [...params.order.dirs],
              browsers: [...params.order.browsers],
              ...(daemonSupportsFlat ? { flat: [...params.order.flat] } : {}),
              groups: { ...params.order.groups },
            };
            return { ...daemonState };
          }
          if (params.scope === 'flat') {
            daemonState = { ...daemonState, rev: daemonState.rev + 1, flat: [...(params.ids ?? [])] };
            return { ...daemonState };
          }
          if (params.scope === 'dirs') {
            daemonState = { ...daemonState, rev: daemonState.rev + 1, dirs: [...(params.ids ?? [])] };
            return { ...daemonState };
          }
          return { ...daemonState };
        },
        getUiOrder: (h) => ui[h] ?? EMPTY_SIDEBAR_ORDER,
        setUiOrder: (h, o) => {
          ui[h] = o;
        },
        readLocal: () => null,
        writeLocal: () => {},
        clearLocal: () => {},
        readLocalFlat: () => localFlat,
        writeLocalFlat: (_h, rec) => {
          localFlat = { ids: [...rec.ids], baseRev: rec.baseRev };
        },
        clearLocalFlat: () => {
          localFlat = null;
        },
        isUnknownMethod: () => false,
        isConflict: () => false,
        onConflict: () => {},
        onError: (e) => errors.push(e),
      });

    // 1) Initial snapshot (`scope: 'all'`) against older daemon strips `flat` in response -> degraded locally with zero jump.
    const sync1 = makeSync();
    assert.equal(await sync1.refresh('h1'), true);
    const snap = {
      rev: 0,
      pinned: ['p1'],
      dirs: ['/a', '/b'],
      browsers: [],
      flat: ['p1', 's2', 's1'],
      groups: { '/a': ['s2', 's1'] },
    };
    assert.equal(await sync1.update('h1', { scope: 'all', order: snap }), true);
    assert.equal(errors.length, 0);
    assert.deepEqual(ui.h1.flat, ['p1', 's2', 's1'], 'UI retains flat snapshot when older daemon strips flat');
    assert.deepEqual(localFlat, { ids: ['p1', 's2', 's1'], baseRev: 1 });

    // 2) Subsequent flat drag short-circuits locally without hitting rpcSet or throwing.
    const callsBeforeFlat = rpcCalls.length;
    assert.equal(await sync1.update('h1', { scope: 'flat', ids: ['p1', 's1', 's2'] }), true);
    assert.equal(rpcCalls.length, callsBeforeFlat, 'legacyFlat skips doomed rpcSet(flat) calls');
    assert.deepEqual(ui.h1.flat, ['p1', 's1', 's2']);
    assert.deepEqual(localFlat, { ids: ['p1', 's1', 's2'], baseRev: 1 });

    // 3) Simulate fresh reload against the same older daemon (in-memory legacyFlat is empty):
    //    refresh merges localFlat; dragging flat triggers unknown variant error -> cleanly caught & degraded locally.
    const sync2 = makeSync();
    assert.equal(await sync2.refresh('h1'), true);
    assert.deepEqual(ui.h1.flat, ['p1', 's1', 's2'], 'refresh preserves localFlat across reload on older daemon');
    assert.equal(await sync2.update('h1', { scope: 'flat', ids: ['s2', 's1', 'p1'] }), true);
    assert.equal(errors.length, 0, 'unknown variant `flat` must not trigger errorToast');
    assert.deepEqual(ui.h1.flat, ['s2', 's1', 'p1']);
    assert.deepEqual(localFlat, { ids: ['s2', 's1', 'p1'], baseRev: 1 });

    // 4) Non-flat write on older daemon preserves degraded localFlat instead of wiping it to [].
    assert.equal(await sync2.update('h1', { scope: 'dirs', ids: ['/b', '/a'] }), true);
    assert.deepEqual(ui.h1.dirs, ['/b', '/a']);
    assert.deepEqual(ui.h1.flat, ['s2', 's1', 'p1']);

    // 5) Reset all clears localFlat as well.
    assert.equal(await sync2.update('h1', { scope: 'all', reset: true }), true);
    assert.deepEqual(ui.h1.flat, []);
    assert.equal(localFlat, null);

    // 6) After daemon upgrades to support `flat`, reconnect clears legacyFlat and persists flat on daemon.
    daemonSupportsFlat = true;
    sync2.onDisconnect('h1');
    assert.equal(await sync2.refresh('h1'), true);
    assert.equal(await sync2.update('h1', { scope: 'flat', ids: ['s1', 's2'] }), true);
    assert.deepEqual(daemonState.flat, ['s1', 's2']);
    assert.equal(localFlat, null);
  });

  test('ri1-0: localFlat survives reload on empty rev>0 older daemon and clears on online/offline remote reset', async () => {
    const ui = { h1: EMPTY_SIDEBAR_ORDER };
    const errors = [];
    let localFlat = null;
    // Older daemon that was previously reset (rev=3, empty) and has no `flat` scope.
    let daemonState = { rev: 3, pinned: [], dirs: [], browsers: [], groups: {} };

    const makeSync = () =>
      createSidebarOrderSync({
        rpcGet: async () => ({ ...daemonState }),
        rpcSet: async (_h, params) => {
          if (params.scope === 'flat') {
            throw new Error("unknown variant `flat`, expected one of `pinned`, `dirs`, `browsers`, `dir`, `all`");
          }
          if (params.scope === 'dirs') {
            daemonState = { ...daemonState, rev: daemonState.rev + 1, dirs: params.reset ? [] : [...(params.ids ?? [])] };
            return { ...daemonState };
          }
          return { ...daemonState };
        },
        getUiOrder: (h) => ui[h] ?? EMPTY_SIDEBAR_ORDER,
        setUiOrder: (h, o) => {
          ui[h] = o;
        },
        readLocal: () => null,
        writeLocal: () => {},
        clearLocal: () => {},
        readLocalFlat: () => localFlat,
        writeLocalFlat: (_h, rec) => {
          localFlat = { ids: [...rec.ids], baseRev: rec.baseRev };
        },
        clearLocalFlat: () => {
          localFlat = null;
        },
        isUnknownMethod: () => false,
        isConflict: () => false,
        onConflict: () => {},
        onError: (e) => errors.push(e),
      });

    // 1) Save local flat order while older daemon is empty at rev=3 -> baseRev=3 recorded.
    const sync1 = makeSync();
    assert.equal(await sync1.refresh('h1'), true);
    assert.equal(await sync1.update('h1', { scope: 'flat', ids: ['s2', 's1'] }), true);
    assert.equal(errors.length, 0);
    assert.deepEqual(localFlat, { ids: ['s2', 's1'], baseRev: 3 });

    // 2) Reload/reconnect (fresh controller, legacyFlat empty, prevObs=-1) while daemon is still rev=3 & empty ->
    //    must NOT wipe localFlat!
    const syncReloaded = makeSync();
    assert.equal(await syncReloaded.refresh('h1'), true);
    assert.deepEqual(ui.h1.flat, ['s2', 's1'], 'reload on rev>0 empty older daemon must retain localFlat');
    assert.deepEqual(localFlat, { ids: ['s2', 's1'], baseRev: 3 });

    // 3) Single non-all scope reset (e.g. dirs set then dirs reset -> daemon empty at rev=5) preserves localFlat across reload.
    assert.equal(await syncReloaded.update('h1', { scope: 'dirs', ids: ['/a'] }), true);
    assert.equal(await syncReloaded.update('h1', { scope: 'dirs', reset: true }), true);
    assert.deepEqual(ui.h1.flat, ['s2', 's1']);
    assert.deepEqual(localFlat, { ids: ['s2', 's1'], baseRev: 5 });
    const syncAfterDirReset = makeSync();
    assert.equal(await syncAfterDirReset.refresh('h1'), true);
    assert.deepEqual(ui.h1.flat, ['s2', 's1']);

    // 4) Online remote reset while legacyFlat is active: onNotification(rev=6, empty) MUST clear localFlat & UI!
    assert.equal(await syncAfterDirReset.update('h1', { scope: 'flat', ids: ['s1', 's2'] }), true);
    assert.deepEqual(localFlat, { ids: ['s1', 's2'], baseRev: 5 });
    daemonState = { rev: 6, pinned: [], dirs: [], browsers: [], groups: {} };
    syncAfterDirReset.onNotification('h1', daemonState);
    assert.deepEqual(ui.h1.flat, [], 'online remote reset clears flat UI even while legacyFlat is active');
    assert.equal(localFlat, null, 'online remote reset clears persisted localFlat');

    // 5) Offline remote reset + reload: localFlat saved at baseRev=6, another device resets to rev=7 while offline ->
    //    reconnecting sees order.rev (7) > baseRev (6) and clears localFlat cleanly.
    localFlat = { ids: ['s3', 's1'], baseRev: 6 };
    daemonState = { rev: 7, pinned: [], dirs: [], browsers: [], groups: {} };
    const syncAfterOfflineReset = makeSync();
    assert.equal(await syncAfterOfflineReset.refresh('h1'), true);
    assert.deepEqual(ui.h1.flat, [], 'offline remote reset (rev > baseRev) clears stale localFlat on reconnect');
    assert.equal(localFlat, null);

    // 6) Legacy raw string[] format in localStorage (no baseRev) survives reload and clears on live remote reset.
    localFlat = ['s9', 's8'];
    const syncLegacyFmt = makeSync();
    assert.equal(await syncLegacyFmt.refresh('h1'), true);
    assert.deepEqual(ui.h1.flat, ['s9', 's8']);
    daemonState = { rev: 8, pinned: [], dirs: [], browsers: [], groups: {} };
    syncLegacyFmt.onNotification('h1', daemonState);
    assert.deepEqual(ui.h1.flat, []);
    assert.equal(localFlat, null);
  });
});
