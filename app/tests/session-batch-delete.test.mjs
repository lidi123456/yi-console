import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  createModalReqStore,
  executeBatchDelete,
  executeBatchDeleteWithFallback,
  findOrphanedWorkspaceTerminals,
  formatSessionUsageBadge,
  getProtectionReasons,
  hasManagedWorktreeCandidates,
  isFoldedOldSession,
  isSessionBusy,
  planBatchDeleteLanes,
  recheckBeforeDelete,
  resolveWorktreeCleanupStatus,
  selectDeletable,
  summarizeReclaimableWorktrees,
} from '../src/sessionBatchDelete.ts';

const DAY_MS = 86_400_000;
const NOW = 1_750_000_000_000;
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
    tool: 'codex',
    mode: 'structured',
    cwd: '/repo/yi-console',
    title: 'Sample session',
    status: 'exited',
    externalId: null,
    createdAt: NOW - 5 * DAY_MS,
    updatedAt: NOW - 5 * DAY_MS,
    lastSeq: 10,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
    ...overrides,
  };
}

describe('sessionBatchDelete rules & protections', () => {
  test('isFoldedOldSession matches sidebar OldList criteria and excludes protected / unread / active-side sessions', () => {
    const oldExited = makeSession({ id: 'old-ok', status: 'exited', updatedAt: NOW - 4 * DAY_MS });
    const oldErr = makeSession({ id: 'old-err', status: 'error', updatedAt: NOW - 4 * DAY_MS });
    const freshExited = makeSession({ id: 'fresh', status: 'exited', updatedAt: NOW - 1 * DAY_MS });
    const pinnedOld = makeSession({ id: 'pin', status: 'exited', pinned: true, updatedAt: NOW - 10 * DAY_MS });
    const queuedOld = makeSession({
      id: 'q',
      status: 'exited',
      queued: [{ id: 'm1', text: 'later', images: [], queuedAt: NOW }],
      updatedAt: NOW - 10 * DAY_MS,
    });
    const autoResumeOld = makeSession({
      id: 'ar',
      status: 'exited',
      autoResume: { at: NOW + 60_000, reason: 'limit' },
      updatedAt: NOW - 10 * DAY_MS,
    });
    const interruptedOld = makeSession({
      id: 'int',
      status: 'exited',
      restartInterrupted: true,
      updatedAt: NOW - 10 * DAY_MS,
    });

    assert.equal(isFoldedOldSession(oldExited, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: false }), true);
    assert.equal(isFoldedOldSession(oldErr, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: false }), true);
    assert.equal(isFoldedOldSession(oldExited, { staleDays: 0, now: NOW, unseen: false, hasActiveSide: false }), false);
    assert.equal(isFoldedOldSession(freshExited, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: false }), false);
    assert.equal(isFoldedOldSession(pinnedOld, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: false }), false);
    assert.equal(isFoldedOldSession(queuedOld, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: false }), false);
    assert.equal(isFoldedOldSession(autoResumeOld, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: false }), false);
    assert.equal(isFoldedOldSession(interruptedOld, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: false }), false);
    assert.equal(isFoldedOldSession(oldExited, { staleDays: 3, now: NOW, unseen: true, hasActiveSide: false }), false);
    assert.equal(isFoldedOldSession(oldExited, { staleDays: 3, now: NOW, unseen: false, hasActiveSide: true }), false);
  });

  test('selectDeletable(exited) includes exited + error and excludes all protected categories and browser sessions', () => {
    const cwd = '/repo/yi-console';
    const sessions = [
      makeSession({ id: 'ok-exited', cwd, status: 'exited', updatedAt: NOW - 1 * DAY_MS }),
      makeSession({ id: 'ok-error', cwd, status: 'error', updatedAt: NOW - 4 * DAY_MS }),
      makeSession({ id: 'idle-alive', cwd, status: 'idle', updatedAt: NOW - 4 * DAY_MS }),
      makeSession({ id: 'pinned', cwd, status: 'exited', pinned: true }),
      makeSession({ id: 'running', cwd, status: 'running' }),
      makeSession({ id: 'waiting', cwd, status: 'waiting-permission', pendingPermissions: 1 }),
      makeSession({ id: 'unread', cwd, status: 'exited', turn: { startedAt: NOW - 2000, endedAt: NOW - 1000 } }),
      makeSession({ id: 'queued', cwd, status: 'exited', queued: [{ id: 'q1', text: 'hi', images: [], queuedAt: NOW }] }),
      makeSession({ id: 'auto-res', cwd, status: 'exited', autoResume: { at: NOW + 60_000, reason: 'limit' } }),
      makeSession({ id: 'restarted', cwd, status: 'exited', restartInterrupted: true }),
      makeSession({ id: 'has-side', cwd, status: 'exited' }),
      makeSession({ id: 'side-child', cwd, parentId: 'has-side', sideChat: true, status: 'running' }),
      makeSession({ id: 'browser', cwd, tool: 'browser', status: 'exited' }),
      makeSession({ id: 'other-dir', cwd: '/repo/other', status: 'exited' }),
    ];

    const ctx = {
      staleDays: 3,
      now: NOW,
      isUnseen: (s) => s.id === 'unread',
      activeSessionId: null,
    };

    const exited = selectDeletable(sessions, cwd, 'exited', ctx);
    assert.deepEqual(
      exited.candidates.map((s) => s.id),
      ['ok-exited', 'ok-error'],
    );
    assert.deepEqual(exited.defaultSelectedIds, ['ok-exited', 'ok-error']);
    assert.equal(exited.protectedCount, 8);
    assert.equal(exited.dirTotal, 11);

    const foldedOld = selectDeletable(sessions, cwd, 'foldedOld', ctx);
    assert.deepEqual(
      foldedOld.candidates.map((s) => s.id),
      ['ok-error'],
    );

    const all = selectDeletable(sessions, cwd, 'all', ctx);
    assert.equal(all.candidates.length, 11);
    assert.equal(all.candidates.some((s) => s.id === 'browser'), false);
    assert.equal(all.candidates[0].id, 'pinned');
    assert.deepEqual(new Set(all.defaultSelectedIds), new Set(['ok-exited', 'ok-error', 'idle-alive']));
    assert.equal(all.defaultSelectedIds.includes('pinned'), false);
    assert.equal(all.defaultSelectedIds.includes('running'), false);
    assert.equal(all.defaultSelectedIds.includes('unread'), false);
  });

  test('getProtectionReasons reports exact labels for every protected state', () => {
    const s = makeSession({
      pinned: true,
      status: 'running',
      pendingPermissions: 2,
      restartInterrupted: true,
      autoResume: { at: NOW + 1000, reason: 'limit' },
      queued: [{ id: 'q', text: 'x', images: [], queuedAt: NOW }],
    });
    const reasons = getProtectionReasons(s, {
      now: NOW,
      isUnseen: () => false,
      sides: [makeSession({ id: 'sc', parentId: s.id, sideChat: true, status: 'running' })],
    });
    assert.deepEqual(reasons, [
      'pinned',
      'waiting-permission',
      'running',
      'restart-interrupted',
      'auto-resume',
      'queued',
      'active-side',
    ]);
  });

  test('backgroundTasks marks idle sessions and side chats as busy/protected and triggers mid-flight skip', () => {
    const idleWithBg = makeSession({
      id: 'bg-main',
      status: 'idle',
      backgroundTasks: [{ id: 't1', kind: 'command', label: 'npm test', startedAt: NOW - 5000 }],
    });
    const parentWithBgSide = makeSession({ id: 'parent-bg', status: 'exited', updatedAt: NOW - 5 * DAY_MS });
    const bgSide = makeSession({
      id: 'side-bg',
      parentId: 'parent-bg',
      sideChat: true,
      status: 'idle',
      backgroundTasks: [{ id: 't2', kind: 'agent', label: 'research', startedAt: NOW - 2000 }],
    });
    const normalIdle = makeSession({ id: 'normal-idle', status: 'idle' });

    assert.equal(isSessionBusy(idleWithBg), true);
    assert.equal(isSessionBusy(normalIdle), false);
    assert.deepEqual(
      getProtectionReasons(idleWithBg, { now: NOW, isUnseen: () => false }),
      ['running'],
    );
    assert.deepEqual(
      getProtectionReasons(parentWithBgSide, { now: NOW, isUnseen: () => false, sides: [bgSide] }),
      ['active-side'],
    );

    const allSel = selectDeletable([idleWithBg, parentWithBgSide, bgSide, normalIdle], '/repo/yi-console', 'all', {
      staleDays: 3,
      now: NOW,
      isUnseen: () => false,
    });
    assert.deepEqual(allSel.defaultSelectedIds, ['normal-idle']);
    assert.equal(allSel.protectedCount, 2);

    // Mid-flight background task started after modal opened -> auto-skipped by recheckBeforeDelete
    const rechecked = recheckBeforeDelete(['bg-main', 'normal-idle'], new Set(), [idleWithBg, normalIdle]);
    assert.deepEqual(
      rechecked.toDelete.map((s) => s.id),
      ['normal-idle'],
    );
    assert.deepEqual(rechecked.skippedBusyIds, ['bg-main']);
  });

  test('createModalReqStore bumps snapshot reference on open and close so useSyncExternalStore always unmounts', () => {
    const store = createModalReqStore();
    let notifications = 0;
    const unsub = store.subscribe(() => {
      notifications++;
    });

    const s0 = store.getSnapshot();
    assert.equal(s0.req, null);
    assert.equal(s0.version, 0);

    // Closing while already closed is a no-op
    store.close();
    assert.equal(store.getSnapshot(), s0);
    assert.equal(notifications, 0);

    // Open emits a fresh snapshot
    store.open({ id: 'first' });
    const s1 = store.getSnapshot();
    assert.notEqual(s1, s0);
    assert.deepEqual(s1.req, { id: 'first' });
    assert.equal(s1.version, 1);
    assert.equal(notifications, 1);

    // Close emits a fresh snapshot with incremented version and req: null
    store.close();
    const s2 = store.getSnapshot();
    assert.notEqual(s2, s1);
    assert.equal(s2.req, null);
    assert.equal(s2.version, 2);
    assert.equal(notifications, 2);

    // Re-opening allocates a brand-new version key
    store.open({ id: 'second' });
    const s3 = store.getSnapshot();
    assert.deepEqual(s3.req, { id: 'second' });
    assert.equal(s3.version, 3);
    unsub();
  });
});

describe('sessionBatchDelete worktree cleanup & usage formatting', () => {
  test('hasManagedWorktreeCandidates only returns true for daemon-managed non-collab worktrees', () => {
    const plain = makeSession({ id: 'p' });
    const attached = makeSession({
      id: 'att',
      worktree: { repoRoot: '/repo/app', branch: 'feat/ext', attached: true },
    });
    const collab = makeSession({
      id: 'col',
      worktree: { repoRoot: '/repo/app', branch: 'feat/w', attached: false },
      collab: { role: 'worker' },
    });
    const managed = makeSession({
      id: 'mgd',
      cwd: '/wt/app/feat-a',
      worktree: { repoRoot: '/repo/app', branch: 'yi/feat-a', attached: false },
    });

    assert.equal(hasManagedWorktreeCandidates([plain, attached, collab]), false);
    assert.equal(hasManagedWorktreeCandidates([plain, managed]), true);
  });

  test('resolveWorktreeCleanupStatus uses cleanAndMerged + boundSessionIds rather than entry.reclaimable', () => {
    const s1 = makeSession({
      id: 'w1',
      cwd: '/wt/app/feat-a',
      worktree: { repoRoot: '/repo/app', branch: 'yi/feat-a', attached: false },
    });
    const s2 = makeSession({
      id: 'w2',
      cwd: '/wt/app/feat-a',
      worktree: { repoRoot: '/repo/app', branch: 'yi/feat-a', attached: false },
    });
    const sDirty = makeSession({
      id: 'w3',
      cwd: '/wt/app/feat-dirty',
      worktree: { repoRoot: '/repo/app', branch: 'feat/dirty', attached: false },
    });

    const entries = [
      {
        path: '/wt/app/feat-a',
        repoRoot: '/repo/app',
        branch: 'yi/feat-a',
        sizeBytes: 10_000_000,
        cleanAndMerged: true,
        reclaimable: false, // always false while bound sessions exist!
        sessionCount: 2,
        boundSessionIds: ['w1', 'w2'],
      },
      {
        path: '/wt/app/feat-dirty',
        repoRoot: '/repo/app',
        branch: 'feat/dirty',
        sizeBytes: 5_000_000,
        cleanAndMerged: false,
        reclaimable: false,
        sessionCount: 1,
        boundSessionIds: ['w3'],
      },
    ];

    // Only 1 of 2 sessions selected -> worktree stays
    const partial = resolveWorktreeCleanupStatus(s1, new Set(['w1']), entries, false, [s1, s2, sDirty]);
    assert.deepEqual(partial, { kind: 'shared-kept', branch: 'feat-a', remainingCount: 1 });

    // Both sessions selected -> merged worktree will auto-reclaim
    const full = resolveWorktreeCleanupStatus(s1, new Set(['w1', 'w2', 'w3']), entries, false, [s1, s2, sDirty]);
    assert.deepEqual(full, { kind: 'will-reclaim', branch: 'feat-a', sizeBytes: 10_000_000 });

    // Dirty worktree -> kept
    const dirty = resolveWorktreeCleanupStatus(sDirty, new Set(['w1', 'w2', 'w3']), entries, false, [s1, s2, sDirty]);
    assert.deepEqual(dirty, { kind: 'unmerged-kept', branch: 'feat/dirty', sizeBytes: 5_000_000 });

    // Summary deduplicates shared worktree bytes/count
    const summary = summarizeReclaimableWorktrees([s1, s2, sDirty], new Set(['w1', 'w2', 'w3']), entries, [s1, s2, sDirty]);
    assert.deepEqual(summary, { count: 1, bytes: 10_000_000 });

    // Stale boundSessionIds filtering: if sibling w2 was already removed (e.g. partial retry or external delete),
    // selecting only w1 must report will-reclaim rather than false shared-kept
    const afterSiblingGone = resolveWorktreeCleanupStatus(s1, new Set(['w1']), entries, false, [s1, sDirty]);
    assert.deepEqual(afterSiblingGone, { kind: 'will-reclaim', branch: 'feat-a', sizeBytes: 10_000_000 });

    // Conversely, if a new live session w4 joined the same worktree after the initial probe, keep the worktree
    const sNewSibling = makeSession({
      id: 'w4',
      cwd: '/wt/app/feat-a',
      worktree: { repoRoot: '/repo/app', branch: 'yi/feat-a', attached: false },
    });
    const withNewSibling = resolveWorktreeCleanupStatus(
      s1,
      new Set(['w1', 'w2']),
      entries,
      false,
      [s1, s2, sDirty, sNewSibling],
    );
    assert.deepEqual(withNewSibling, { kind: 'shared-kept', branch: 'feat-a', remainingCount: 1 });
  });

  test('formatSessionUsageBadge formats tokens, falls back to credits, and omits zero usage', () => {
    assert.equal(formatSessionUsageBadge(makeSession()), null);
    assert.deepEqual(
      formatSessionUsageBadge(makeSession({ usage: { ...ZERO_USAGE, inputTokens: 10_000, outputTokens: 2_400 } })),
      { kind: 'tokens', value: '12.4k' },
    );
    assert.deepEqual(
      formatSessionUsageBadge(makeSession({ usage: { ...ZERO_USAGE, credits: 3.5 } })),
      { kind: 'credits', value: '3.5' },
    );
  });
});

describe('sessionBatchDelete worktree-safe scheduling & recheck', () => {
  test('planBatchDeleteLanes serializes same-worktree sessions and holds activeSessionId last', () => {
    const a1 = makeSession({
      id: 'a1',
      cwd: '/wt/repo/a',
      worktree: { repoRoot: '/repo', branch: 'feat/a' },
    });
    const a2 = makeSession({
      id: 'a2',
      cwd: '/wt/repo/a/',
      worktree: { repoRoot: '/repo', branch: 'feat/a' },
    });
    const b1 = makeSession({
      id: 'b1',
      cwd: '/wt/repo/b',
      worktree: { repoRoot: '/repo', branch: 'feat/b' },
    });
    const plain = makeSession({ id: 'p1', cwd: '/repo' });

    const plan = planBatchDeleteLanes([a1, a2, b1, plain], 'a2');
    assert.equal(plan.activeLast?.id, 'a2');
    assert.equal(plan.lanes.length, 3);

    const plan2 = planBatchDeleteLanes([a1, a2, b1, plain], 'p1');
    assert.equal(plan2.activeLast?.id, 'p1');
    const wtALane = plan2.lanes.find((l) => l.some((x) => x.id === 'a1'));
    assert.deepEqual(
      wtALane?.map((x) => x.id),
      ['a1', 'a2'],
    );
  });

  test('executeBatchDelete never runs same-worktree deletions concurrently and runs active session strictly last', async () => {
    const wtA1 = makeSession({ id: 'wtA1', cwd: '/wt/a', worktree: { repoRoot: '/repo', branch: 'a' } });
    const wtA2 = makeSession({ id: 'wtA2', cwd: '/wt/a', worktree: { repoRoot: '/repo', branch: 'a' } });
    const wtA3Active = makeSession({ id: 'wtA3', cwd: '/wt/a', worktree: { repoRoot: '/repo', branch: 'a' } });
    const wtB1 = makeSession({ id: 'wtB1', cwd: '/wt/b', worktree: { repoRoot: '/repo', branch: 'b' } });
    const plain1 = makeSession({ id: 'p1', cwd: '/repo' });
    const fail1 = makeSession({ id: 'fail1', cwd: '/repo' });

    let inFlightTotal = 0;
    let maxInFlightTotal = 0;
    const inFlightByWt = new Map();
    let maxInFlightWtA = 0;
    const events = [];

    const res = await executeBatchDelete({
      targets: [wtA1, wtA2, wtA3Active, wtB1, plain1, fail1],
      activeSessionId: 'wtA3',
      concurrency: 4,
      deleteOne: async (s) => {
        events.push(`start:${s.id}`);
        inFlightTotal++;
        maxInFlightTotal = Math.max(maxInFlightTotal, inFlightTotal);
        if (s.worktree) {
          const cur = (inFlightByWt.get(s.cwd) ?? 0) + 1;
          inFlightByWt.set(s.cwd, cur);
          if (s.cwd === '/wt/a') maxInFlightWtA = Math.max(maxInFlightWtA, cur);
        }
        await new Promise((r) => setTimeout(r, 15));
        inFlightTotal--;
        if (s.worktree) {
          inFlightByWt.set(s.cwd, (inFlightByWt.get(s.cwd) ?? 1) - 1);
        }
        events.push(`end:${s.id}`);
        if (s.id === 'fail1') throw new Error('simulated failure');
      },
    });

    assert.equal(maxInFlightWtA, 1, 'sessions in the same worktree must never delete concurrently');
    assert.ok(maxInFlightTotal > 1, 'independent lanes should run concurrently');
    assert.equal(events.at(-2), 'start:wtA3', 'active session must start strictly after all other lanes finish');
    assert.equal(events.at(-1), 'end:wtA3');
    assert.deepEqual(new Set(res.deletedIds), new Set(['wtA1', 'wtA2', 'wtA3', 'wtB1', 'p1']));
    assert.deepEqual(res.failedIds, ['fail1']);
  });

  test('recheckBeforeDelete auto-skips sessions that turned busy mid-flight while preserving explicitly chosen busy ones', () => {
    const latest = [
      makeSession({ id: 'still-exited', status: 'exited' }),
      makeSession({ id: 'turned-running', status: 'running' }),
      makeSession({ id: 'was-busy-explicit', status: 'running' }),
    ];
    const res = recheckBeforeDelete(
      ['still-exited', 'turned-running', 'was-busy-explicit', 'already-gone'],
      new Set(['was-busy-explicit']),
      latest,
    );
    assert.deepEqual(
      res.toDelete.map((s) => s.id),
      ['still-exited', 'was-busy-explicit'],
    );
    assert.deepEqual(res.skippedBusyIds, ['turned-running']);
    assert.deepEqual(res.alreadyGoneIds, ['already-gone']);
  });

  test('findOrphanedWorkspaceTerminals only reaps terminals whose directory lost all owning sessions', () => {
    const mainSession = makeSession({ id: 'main1', cwd: '/repo/app' });
    const wtSession = makeSession({
      id: 'wt1',
      cwd: '/wt/app/feat-a',
      worktree: { repoRoot: '/repo/app', branch: 'feat/a' },
    });
    const mainTerm = makeSession({ id: 'term-main', tool: 'shell', mode: 'terminal', cwd: '/repo/app', workspaceDir: '/repo/app' });
    const wtTerm = makeSession({ id: 'term-wt', tool: 'shell', mode: 'terminal', cwd: '/wt/app/feat-a', workspaceDir: '/wt/app/feat-a' });

    const all = [mainSession, wtSession, mainTerm, wtTerm];
    // Deleting only wt1 should reap term-wt and leave term-main intact
    const orphaned1 = findOrphanedWorkspaceTerminals(all, [wtSession], '/repo/app');
    assert.deepEqual(
      orphaned1.map((s) => s.id),
      ['term-wt'],
    );

    // Deleting both main1 and wt1 reaps both shared terminals
    const orphaned2 = findOrphanedWorkspaceTerminals(all, [mainSession, wtSession], '/repo/app');
    assert.deepEqual(
      orphaned2.map((s) => s.id),
      ['term-main', 'term-wt'],
    );

    // A browser session sharing the same cwd must NOT prevent reaping an orphaned workspace terminal
    const browserSameCwd = makeSession({ id: 'web1', tool: 'browser', cwd: '/repo/app' });
    const orphanedWithBrowser = findOrphanedWorkspaceTerminals(
      [mainSession, mainTerm, browserSameCwd],
      [mainSession],
      '/repo/app',
    );
    assert.deepEqual(
      orphanedWithBrowser.map((s) => s.id),
      ['term-main'],
    );
  });

  test('executeBatchDeleteWithFallback uses single batchDelete with activeLast ordering and falls back on unknown method', async () => {
    const a1 = makeSession({ id: 'a1', cwd: '/wt/a', worktree: { repoRoot: '/repo', branch: 'a' } });
    const a2 = makeSession({ id: 'a2', cwd: '/wt/a', worktree: { repoRoot: '/repo', branch: 'a' } });
    const active = makeSession({ id: 'act', cwd: '/repo' });

    // 1. Supported daemon: single batchDelete call, active session placed last, missing treated as cleaned
    const batchCalls = [];
    const singleCalls = [];
    const okRes = await executeBatchDeleteWithFallback({
      targets: [active, a1, a2],
      activeSessionId: 'act',
      batchDelete: async (ids) => {
        batchCalls.push(ids);
        return { deleted: ['a1', 'act'], missing: ['a2'], failed: [] };
      },
      deleteOne: async (s) => {
        singleCalls.push(s.id);
      },
      isUnsupported: () => false,
    });
    assert.deepEqual(batchCalls, [['a1', 'a2', 'act']]);
    assert.deepEqual(singleCalls, []);
    assert.deepEqual(okRes.deletedIds, ['a1', 'a2', 'act']);
    assert.deepEqual(okRes.failedIds, []);

    // 2. Older daemon (unknown method): seamlessly falls back to worktree-safe session.delete
    const fallbackOrder = [];
    const fbRes = await executeBatchDeleteWithFallback({
      targets: [active, a1, a2],
      activeSessionId: 'act',
      batchDelete: async () => {
        throw new Error('Method not found: session.batchDelete');
      },
      deleteOne: async (s) => {
        fallbackOrder.push(s.id);
      },
      isUnsupported: (e) => String(e).includes('Method not found'),
    });
    assert.equal(fallbackOrder.at(-1), 'act');
    assert.deepEqual(new Set(fbRes.deletedIds), new Set(['a1', 'a2', 'act']));
    assert.deepEqual(fbRes.failedIds, []);

    // 3. Single target skips batchDelete probe and calls deleteOne directly
    let batchCalledForSingle = false;
    const oneRes = await executeBatchDeleteWithFallback({
      targets: [a1],
      batchDelete: async () => {
        batchCalledForSingle = true;
        return { deleted: ['a1'], missing: [], failed: [] };
      },
      deleteOne: async () => {},
      isUnsupported: () => false,
    });
    assert.equal(batchCalledForSingle, false);
    assert.deepEqual(oneRes.deletedIds, ['a1']);

    // 4. Chunking splits large batches sequentially while keeping worktree lanes contiguous and activeLast at the end
    const b1 = makeSession({ id: 'b1', cwd: '/wt/b', worktree: { repoRoot: '/repo', branch: 'b' } });
    const p1 = makeSession({ id: 'p1', cwd: '/repo' });
    const chunkCalls = [];
    const chunkRes = await executeBatchDeleteWithFallback({
      targets: [active, a1, a2, b1, p1],
      activeSessionId: 'act',
      chunkSize: 2,
      batchDelete: async (ids) => {
        chunkCalls.push(ids);
        return { deleted: ids, missing: [], failed: [] };
      },
      deleteOne: async () => {},
      isUnsupported: () => false,
    });
    assert.deepEqual(chunkCalls, [['a1', 'a2'], ['b1', 'p1'], ['act']]);
    assert.deepEqual(chunkRes.deletedIds, ['a1', 'a2', 'b1', 'p1', 'act']);
    assert.deepEqual(chunkRes.failedIds, []);

    // 5. Partial progress preservation: if chunk 2 throws after chunk 1 succeeded, return deleted chunk 1 + remaining as failed
    let chunkIdx = 0;
    const partialRes = await executeBatchDeleteWithFallback({
      targets: [active, a1, a2, b1, p1],
      activeSessionId: 'act',
      chunkSize: 2,
      batchDelete: async (ids) => {
        chunkIdx++;
        if (chunkIdx === 1) return { deleted: ids, missing: [], failed: [] };
        throw new Error('Request timed out: session.batchDelete');
      },
      deleteOne: async () => {},
      isUnsupported: () => false,
    });
    assert.deepEqual(partialRes.deletedIds, ['a1', 'a2']);
    assert.deepEqual(partialRes.failedIds, ['b1', 'p1', 'act']);
    assert.ok(String(partialRes.firstError).includes('timed out'));
  });
});
