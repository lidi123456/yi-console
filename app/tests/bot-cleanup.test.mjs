import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import {
  adoptedUserSessionId,
  blockingPendingInteractionTaskIds,
  classifyEndedTaskCleanup,
  collectDeletableBotSessionIds,
  collectProtectedActiveSessionIds,
  createPendingDeleteTracker,
  hasBotCreatedWorktree,
  hasUncleanedAdoptedUserSession,
  hasUncleanedPriorSessions,
  isKnownKeptWorktree,
  isTerminalTaskState,
  selectCleanupConfirmCopy,
  selectCleanupEndedToast,
  selectDeleteEndedConfirmCopy,
  selectDeleteTaskConfirmCopy,
  selectDeleteTaskToast,
  shouldEagerlyEvictBatchDeletedSessions,
  shouldEagerlyEvictSingleDeletedSessions,
  summarizeCleanableEnded,
  summarizeEndedTasks,
} from '../src/botCleanup.ts';

const __dir = dirname(fileURLToPath(import.meta.url));
const enBots = JSON.parse(readFileSync(join(__dir, '../src/locales/en/bots.json'), 'utf8'));
const zhBots = JSON.parse(readFileSync(join(__dir, '../src/locales/zh/bots.json'), 'utf8'));

function interpolate(template, params = {}) {
  return template.replace(/\{\{(\w+)\}\}/g, (_, k) => {
    assert.ok(Object.prototype.hasOwnProperty.call(params, k), `missing placeholder {{${k}}} in template: ${template}`);
    return String(params[k]);
  });
}

function makeTask(overrides = {}) {
  return {
    id: 't_1',
    botId: 'bot_1',
    host: 'local',
    sessionId: null,
    state: 'done',
    title: 'Sample task',
    eventIds: [],
    threads: [],
    cwd: '/tmp/repo',
    workspace: '/tmp/repo',
    worktree: null,
    spec: {},
    lastReport: null,
    hold: false,
    manual: false,
    createdAt: 1000,
    startedAt: 1100,
    endedAt: 2000,
    cleanedAt: null,
    ...overrides,
  };
}

function makeCleanupResult(overrides = {}) {
  return {
    ok: true,
    botId: 'bot_1',
    dryRun: false,
    matched: 0,
    cleaned: 0,
    sessionsDeleted: 0,
    sessionsUnbound: 0,
    worktreesRemoved: 0,
    worktreesKept: 0,
    keptWorktrees: [],
    skipped: [],
    failed: [],
    hasMore: false,
    remaining: 0,
    ...overrides,
  };
}

describe('botCleanup classification and summarization', () => {
  test('non-terminal task states always classify as clean even with sessions or worktrees', () => {
    for (const state of ['queued', 'working', 'needsYou', 'reviewing', 'ready', 'blocked']) {
      assert.equal(
        classifyEndedTaskCleanup(
          makeTask({
            state,
            sessionId: 's_live',
            worktree: { path: '/wt/live', branch: 'yi/live', repo: '/repo' },
            spec: { priorSessions: [{ sessionId: 's_prior', mode: 'repo', cwd: '/repo', endedAt: 1 }] },
          }),
        ),
        'clean',
        `non-terminal state ${state} must classify as clean`,
      );
    }
  });

  test('classifies regular, adopted, legacy, kept-worktree, and error tasks into A/B/C states', () => {
    // Class A: live session
    assert.equal(classifyEndedTaskCleanup(makeTask({ sessionId: 's_1' })), 'actionable');

    // Class A: unchecked Bot worktree with no session
    assert.equal(
      classifyEndedTaskCleanup(
        makeTask({ worktree: { path: '/wt/a', branch: 'yi/a', repo: '/repo' } }),
      ),
      'actionable',
    );

    // Class A: transient worktree error (not known dirty/unmerged)
    assert.equal(
      classifyEndedTaskCleanup(
        makeTask({ worktree: { path: '/wt/err', branch: 'yi/err', repo: '/repo', error: 'git failed' } }),
      ),
      'actionable',
    );

    // Class B: sessions cleaned, only known dirty or unmerged Bot worktree remains
    assert.equal(
      classifyEndedTaskCleanup(
        makeTask({
          cleanedAt: 3000,
          worktree: { path: '/wt/dirty', branch: 'yi/dirty', repo: '/repo', dirty: true },
        }),
      ),
      'keptWorktreeOnly',
    );
    assert.equal(
      classifyEndedTaskCleanup(
        makeTask({
          cleanedAt: 3000,
          worktree: { path: '/wt/unmerged', branch: 'yi/unmerged', repo: '/repo', unmerged: true },
        }),
      ),
      'keptWorktreeOnly',
    );
    assert.equal(isKnownKeptWorktree({ path: '/wt/d', branch: 'b', dirty: true }), true);
    assert.equal(isKnownKeptWorktree({ path: '/wt/u', branch: 'b', unmerged: true }), true);
    assert.equal(isKnownKeptWorktree({ path: '/wt/e', branch: 'b', error: 'io' }), false);

    // Class C: clean ended task
    assert.equal(classifyEndedTaskCleanup(makeTask({ cleanedAt: 3000 })), 'clean');
    assert.equal(classifyEndedTaskCleanup(makeTask()), 'clean');

    // Pure adopted task with user SessionWorktree (no `path` field)
    const pureAdopted = makeTask({
      sessionId: 's_user',
      worktree: { repoRoot: '/repo', branch: 'feat/user' },
      spec: { adopted: true, adoptedSessionId: 's_user' },
    });
    assert.equal(hasBotCreatedWorktree(pureAdopted), false);
    assert.equal(adoptedUserSessionId(pureAdopted), 's_user');
    assert.equal(classifyEndedTaskCleanup(pureAdopted), 'actionable');

    // Pure adopted task after cleanup -> Class C
    const pureAdoptedCleaned = makeTask({
      sessionId: null,
      worktree: null,
      cleanedAt: 4000,
      spec: { adopted: true, adoptedSessionId: 's_user' },
    });
    assert.equal(classifyEndedTaskCleanup(pureAdoptedCleaned), 'clean');

    // Adopted task with user SessionWorktree (no path) even when priorSessions is non-empty -> still NOT Bot worktree!
    const adoptedNoPathWithPriors = makeTask({
      sessionId: 's_bot2',
      worktree: { repoRoot: '/repo', branch: 'feat/user' },
      spec: {
        adopted: true,
        adoptedSessionId: 's_user',
        priorSessions: [{ sessionId: 's_user', mode: 'repo', cwd: '/repo', endedAt: 1 }],
      },
    });
    assert.equal(hasBotCreatedWorktree(adoptedNoPathWithPriors), false);
    assert.equal(classifyEndedTaskCleanup(adoptedNoPathWithPriors), 'actionable');

    // Upgraded adopted task with real Bot worktree path
    const adoptedUpgraded = makeTask({
      sessionId: 's_bot2',
      worktree: { path: '/wt/up', branch: 'yi/up', repo: '/repo', botCreated: true },
      spec: {
        adopted: true,
        adoptedSessionId: 's_user',
        priorSessions: [{ sessionId: 's_user', mode: 'repo', cwd: '/repo', endedAt: 1 }],
      },
    });
    assert.equal(hasBotCreatedWorktree(adoptedUpgraded), true);
    assert.equal(classifyEndedTaskCleanup(adoptedUpgraded), 'actionable');

    // Legacy cleaned row (`cleanedAt != null && !sessionId`) ignores old priorSessions without `cleaned` flag
    const legacyRow = makeTask({
      sessionId: null,
      cleanedAt: 5000,
      spec: {
        priorSessions: [{ sessionId: 's_old', mode: 'repo', cwd: '/repo', endedAt: 1 }],
      },
    });
    assert.equal(hasUncleanedPriorSessions(legacyRow), false);
    assert.equal(classifyEndedTaskCleanup(legacyRow), 'clean');

    // Uncleaned priorSessions when `cleanedAt == null` -> Class A
    const uncleanedPrior = makeTask({
      sessionId: null,
      cleanedAt: null,
      spec: {
        priorSessions: [{ sessionId: 's_old', mode: 'repo', cwd: '/repo', endedAt: 1 }],
      },
    });
    assert.equal(hasUncleanedPriorSessions(uncleanedPrior), true);
    assert.equal(classifyEndedTaskCleanup(uncleanedPrior), 'actionable');

    // Marked cleaned priorSessions -> Class C
    const cleanedPrior = makeTask({
      sessionId: null,
      cleanedAt: null,
      spec: {
        priorSessions: [{ sessionId: 's_old', mode: 'repo', cwd: '/repo', endedAt: 1, cleaned: true }],
      },
    });
    assert.equal(hasUncleanedPriorSessions(cleanedPrior), false);
    assert.equal(classifyEndedTaskCleanup(cleanedPrior), 'clean');
  });

  test('summarizeCleanableEnded counts only Class A for zero-ghost-button and excludes adopted user worktrees', () => {
    const tasks = [
      // 1 pure adopted with user worktree (no path)
      makeTask({
        id: 't_adopt',
        sessionId: 's_user',
        worktree: { repoRoot: '/repo', branch: 'feat/user' },
        spec: { adopted: true, adoptedSessionId: 's_user' },
      }),
      // 3 Bot tasks with unchecked Bot worktrees
      makeTask({ id: 't_w1', sessionId: 's_w1', worktree: { path: '/wt/1', branch: 'yi/1', repo: '/repo' } }),
      makeTask({ id: 't_w2', sessionId: 's_w2', worktree: { path: '/wt/2', branch: 'yi/2', repo: '/repo' } }),
      makeTask({ id: 't_w3', sessionId: 's_w3', worktree: { path: '/wt/3', branch: 'yi/3', repo: '/repo' } }),
      // 9 Bot tasks without worktrees
      ...Array.from({ length: 9 }, (_, i) => makeTask({ id: `t_s${i}`, sessionId: `s_${i}` })),
      // 2 Class B kept-worktree-only tasks (must NOT inflate cleanableCount or worktreeCount)
      makeTask({
        id: 't_b1',
        cleanedAt: 9000,
        worktree: { path: '/wt/dirty', branch: 'yi/d', repo: '/repo', dirty: true },
      }),
      makeTask({
        id: 't_b2',
        cleanedAt: 9000,
        worktree: { path: '/wt/unmerged', branch: 'yi/u', repo: '/repo', unmerged: true },
      }),
      // 1 Class C already-clean task
      makeTask({ id: 't_c1', cleanedAt: 9000 }),
    ];

    const summary = summarizeCleanableEnded(tasks);
    assert.deepEqual(summary, {
      cleanableCount: 13,
      keptWorktreeOnlyCount: 2,
      sessionCount: 12,
      adoptedSessionCount: 1,
      worktreeCount: 3,
    });

    // After all Class A are cleaned, only Class B and Class C remain -> cleanableCount === 0 (zero ghost button!)
    const afterSummary = summarizeCleanableEnded(tasks.slice(-3));
    assert.equal(afterSummary.cleanableCount, 0);
    assert.equal(afterSummary.keptWorktreeOnlyCount, 2);
  });
});

describe('botCleanup confirm and toast spec selectors', () => {
  test('selectCleanupConfirmCopy covers all 4 discriminated union variants', () => {
    assert.deepEqual(
      selectCleanupConfirmCopy({
        cleanableCount: 13,
        keptWorktreeOnlyCount: 0,
        sessionCount: 12,
        adoptedSessionCount: 1,
        worktreeCount: 3,
      }),
      { key: 'cleanEndedConfirmSessionsAndWorktrees', params: { tasks: 13, sessions: 12, worktrees: 3 } },
    );

    assert.deepEqual(
      selectCleanupConfirmCopy({
        cleanableCount: 5,
        keptWorktreeOnlyCount: 0,
        sessionCount: 4,
        adoptedSessionCount: 1,
        worktreeCount: 0,
      }),
      { key: 'cleanEndedConfirmSessionsOnly', params: { tasks: 5, sessions: 4 } },
    );

    assert.deepEqual(
      selectCleanupConfirmCopy({
        cleanableCount: 2,
        keptWorktreeOnlyCount: 0,
        sessionCount: 0,
        adoptedSessionCount: 0,
        worktreeCount: 2,
      }),
      { key: 'cleanEndedConfirmWorktreesOnly', params: { worktrees: 2 } },
    );

    assert.deepEqual(
      selectCleanupConfirmCopy({
        cleanableCount: 3,
        keptWorktreeOnlyCount: 0,
        sessionCount: 0,
        adoptedSessionCount: 3,
        worktreeCount: 0,
      }),
      { key: 'cleanEndedConfirmAdoptedOnly', params: { tasks: 3 } },
    );
  });

  test('selectCleanupEndedToast covers all 12 branches with strict sessionsDeleted semantics', () => {
    // 1. failed > 0 && kept === 0
    assert.deepEqual(
      selectCleanupEndedToast(
        makeCleanupResult({ cleaned: 3, failed: [{ taskId: 't_1', error: 'boom' }], worktreesKept: 0 }),
      ),
      { kind: 'error', key: 'cleanEndedDoneWithFailed', params: { cleaned: 3, failed: 1 } },
    );

    // 2. failed > 0 && kept > 0
    assert.deepEqual(
      selectCleanupEndedToast(
        makeCleanupResult({ cleaned: 3, failed: [{ taskId: 't_1', error: 'boom' }], worktreesKept: 2 }),
      ),
      { kind: 'error', key: 'cleanEndedDoneWithFailedAndKept', params: { cleaned: 3, failed: 1, kept: 2 } },
    );

    // 3. cleaned === 0 && kept > 0
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 0, worktreesKept: 2 })),
      { kind: 'info', key: 'cleanEndedOnlyKeptWorktrees', params: { kept: 2 } },
    );

    // 4. cleaned === 0 && kept === 0
    assert.deepEqual(selectCleanupEndedToast(makeCleanupResult({ cleaned: 0 })), {
      kind: 'info',
      key: 'cleanEndedNothing',
    });

    // 5. hasMore && remaining > 0 && kept === 0
    assert.deepEqual(
      selectCleanupEndedToast(
        makeCleanupResult({ cleaned: 500, sessionsDeleted: 498, sessionsUnbound: 2, hasMore: true, remaining: 25 }),
      ),
      { kind: 'info', key: 'cleanEndedDoneMore', params: { cleaned: 500, sessions: 498, remaining: 25 } },
    );

    // 6. hasMore && remaining > 0 && kept > 0
    assert.deepEqual(
      selectCleanupEndedToast(
        makeCleanupResult({
          cleaned: 500,
          sessionsDeleted: 495,
          worktreesKept: 3,
          hasMore: true,
          remaining: 10,
        }),
      ),
      { kind: 'info', key: 'cleanEndedDoneMoreWithKept', params: { cleaned: 500, sessions: 495, kept: 3, remaining: 10 } },
    );

    // 7. sessionsDeleted === 0 && sessionsUnbound > 0
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 2, sessionsDeleted: 0, sessionsUnbound: 2 })),
      { kind: 'info', key: 'cleanEndedDoneUnbound', params: { cleaned: 2, unbound: 2 } },
    );

    // 8. sessionsDeleted === 0 && worktreesRemoved > 0
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 2, sessionsDeleted: 0, worktreesRemoved: 2 })),
      { kind: 'info', key: 'cleanEndedDoneWorktreesOnly', params: { worktrees: 2 } },
    );

    // 9. worktreesRemoved > 0 && kept > 0 (full — uses sessionsDeleted, not sessionsUnbound)
    assert.deepEqual(
      selectCleanupEndedToast(
        makeCleanupResult({
          cleaned: 13,
          sessionsDeleted: 12,
          sessionsUnbound: 1,
          worktreesRemoved: 1,
          worktreesKept: 2,
        }),
      ),
      { kind: 'info', key: 'cleanEndedDoneFull', params: { cleaned: 13, sessions: 12, worktrees: 1, kept: 2 } },
    );

    // 10. worktreesRemoved > 0 && kept === 0
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 4, sessionsDeleted: 4, worktreesRemoved: 2 })),
      { kind: 'info', key: 'cleanEndedDoneWithWorktrees', params: { cleaned: 4, sessions: 4, worktrees: 2 } },
    );

    // 11. worktreesRemoved === 0 && kept > 0
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 4, sessionsDeleted: 4, worktreesKept: 1 })),
      { kind: 'info', key: 'cleanEndedDoneWithKept', params: { cleaned: 4, sessions: 4, kept: 1 } },
    );

    // 12. sessions only
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 4, sessionsDeleted: 3, sessionsUnbound: 1 })),
      { kind: 'info', key: 'cleanEndedDone', params: { cleaned: 4, sessions: 3 } },
    );
  });
});

describe('Requirement K permanent task record deletion helpers', () => {
  test('summarizeEndedTasks handles 90 legacy records, mixed, blocking pending interactions, and zero ghost button', () => {
    // 90 already-cleaned legacy records -> deletableCount === 90, actionableCount === 0
    const legacy90 = Array.from({ length: 90 }, (_, i) =>
      makeTask({ id: `t_leg_${i}`, state: i % 2 === 0 ? 'done' : 'stopped', cleanedAt: 5000 }),
    );
    const s90 = summarizeEndedTasks(legacy90, []);
    assert.deepEqual(s90, {
      totalEnded: 90,
      deletableCount: 90,
      actionableCount: 0,
      cleanRecordCount: 90,
      keptWorktreeOnlyCount: 0,
      pendingBlockedCount: 0,
      sessionCount: 0,
      adoptedSessionCount: 0,
      worktreeCount: 0,
    });
    assert.deepEqual(selectDeleteEndedConfirmCopy(s90), {
      key: 'deleteEndedConfirmRecordsOnly',
      params: { records: 90 },
    });

    // All Class B kept worktrees -> zero ghost button (deletableCount === 0)
    const onlyKept = [
      makeTask({
        id: 't_b1',
        cleanedAt: 5000,
        worktree: { path: '/wt/d', branch: 'yi/d', repo: '/r', dirty: true },
      }),
      makeTask({
        id: 't_b2',
        cleanedAt: 5000,
        worktree: { path: '/wt/u', branch: 'yi/u', repo: '/r', unmerged: true },
      }),
    ];
    const sKept = summarizeEndedTasks(onlyKept, []);
    assert.equal(sKept.deletableCount, 0);
    assert.equal(sKept.keptWorktreeOnlyCount, 2);

    // Blocking non-lifecycle pending interaction hides ghost button; stale lifecycle pending does NOT block
    const tBlocked = makeTask({ id: 't_blk', cleanedAt: 5000 });
    const tStaleLifecycle = makeTask({ id: 't_stale', cleanedAt: 5000 });
    const interactions = [
      { id: 'i1', botId: 'bot_1', taskId: 't_blk', kind: 'confirm', state: 'pending', title: '', summary: '', createdAt: 1 },
      { id: 'i2', botId: 'bot_1', taskId: 't_stale', kind: 'task_decision', state: 'pending', title: '', summary: '', createdAt: 1 },
      { id: 'i3', botId: 'bot_1', taskId: 't_stale', kind: 'upgrade_worktree', state: 'pending', title: '', summary: '', createdAt: 1 },
      { id: 'i4', botId: 'bot_1', taskId: 't_stale', kind: 'task_ready', state: 'pending', title: '', summary: '', createdAt: 1 },
      { id: 'i5', botId: 'bot_1', taskId: 't_other', kind: 'reply', state: 'resolved', title: '', summary: '', createdAt: 1 },
    ];
    const blockedSet = blockingPendingInteractionTaskIds(interactions);
    assert.deepEqual([...blockedSet], ['t_blk']);
    assert.equal(summarizeEndedTasks([tBlocked], interactions).deletableCount, 0);
    assert.equal(summarizeEndedTasks([tBlocked], interactions).pendingBlockedCount, 1);
    const sBoth = summarizeEndedTasks([tBlocked, tStaleLifecycle], interactions);
    assert.equal(sBoth.deletableCount, 1);
    assert.equal(sBoth.cleanRecordCount, 1);
    assert.equal(sBoth.pendingBlockedCount, 1);

    // 1 pure adopted + 90 clean records -> deleteEndedConfirmAdoptedAndRecords
    const pureAdopted = makeTask({
      id: 't_adopt_1',
      sessionId: 's_user_1',
      worktree: { repoRoot: '/repo', branch: 'feat/u' },
      spec: { adopted: true, adoptedSessionId: 's_user_1' },
    });
    assert.equal(hasUncleanedAdoptedUserSession(pureAdopted), true);
    const sAdoptMix = summarizeEndedTasks([pureAdopted, ...legacy90], []);
    assert.equal(sAdoptMix.deletableCount, 91);
    assert.equal(sAdoptMix.adoptedSessionCount, 1);
    assert.deepEqual(selectDeleteEndedConfirmCopy(sAdoptMix), {
      key: 'deleteEndedConfirmAdoptedAndRecords',
      params: { tasks: 91, adopted: 1 },
    });

    // Upgraded adopted task with dirty Bot worktree + uncleaned adopted prior session (no Bot session)
    const upgAdoptedDirty = makeTask({
      id: 't_upg_dirty',
      sessionId: null,
      cleanedAt: null,
      worktree: { path: '/wt/upg', branch: 'yi/upg', repo: '/repo', botCreated: true, dirty: true },
      spec: {
        adopted: true,
        adoptedSessionId: 's_user_u',
        priorSessions: [{ sessionId: 's_user_u', mode: 'repo', cwd: '/repo', endedAt: 1 }],
      },
    });
    assert.equal(hasUncleanedAdoptedUserSession(upgAdoptedDirty), true);
    const sUpgDirty = summarizeEndedTasks([upgAdoptedDirty], []);
    assert.equal(sUpgDirty.deletableCount, 1);
    assert.equal(sUpgDirty.adoptedSessionCount, 1);
    assert.equal(sUpgDirty.sessionCount, 0);
    assert.equal(sUpgDirty.worktreeCount, 0);
    assert.deepEqual(selectDeleteEndedConfirmCopy(sUpgDirty), {
      key: 'deleteEndedConfirmAdoptedOnly',
      params: { tasks: 1 },
    });
  });

  test('selectDeleteEndedConfirmCopy covers all 7 discriminated union variants', () => {
    const base = {
      totalEnded: 5,
      deletableCount: 5,
      actionableCount: 2,
      cleanRecordCount: 3,
      keptWorktreeOnlyCount: 0,
      pendingBlockedCount: 0,
      sessionCount: 0,
      adoptedSessionCount: 0,
      worktreeCount: 0,
    };

    assert.deepEqual(
      selectDeleteEndedConfirmCopy({ ...base, actionableCount: 0, cleanRecordCount: 5 }),
      { key: 'deleteEndedConfirmRecordsOnly', params: { records: 5 } },
    );
    assert.deepEqual(
      selectDeleteEndedConfirmCopy({ ...base, sessionCount: 2, worktreeCount: 1 }),
      { key: 'deleteEndedConfirmSessionsAndWorktrees', params: { tasks: 5, sessions: 2, worktrees: 1 } },
    );
    assert.deepEqual(
      selectDeleteEndedConfirmCopy({ ...base, sessionCount: 2 }),
      { key: 'deleteEndedConfirmSessionsOnly', params: { tasks: 5, sessions: 2 } },
    );
    assert.deepEqual(
      selectDeleteEndedConfirmCopy({ ...base, worktreeCount: 2 }),
      { key: 'deleteEndedConfirmWorktreesOnly', params: { tasks: 5, worktrees: 2 } },
    );
    assert.deepEqual(
      selectDeleteEndedConfirmCopy({ ...base, deletableCount: 2, actionableCount: 2, cleanRecordCount: 0, adoptedSessionCount: 2 }),
      { key: 'deleteEndedConfirmAdoptedOnly', params: { tasks: 2 } },
    );
    assert.deepEqual(
      selectDeleteEndedConfirmCopy({ ...base, adoptedSessionCount: 1 }),
      { key: 'deleteEndedConfirmAdoptedAndRecords', params: { tasks: 5, adopted: 1 } },
    );
    assert.deepEqual(
      selectDeleteEndedConfirmCopy(base),
      { key: 'deleteEndedConfirmGeneric', params: { tasks: 5 } },
    );
  });

  test('selectDeleteTaskConfirmCopy and selectDeleteTaskToast cover all single-task variants', () => {
    assert.deepEqual(selectDeleteTaskConfirmCopy(makeTask({ cleanedAt: 1000 })), {
      key: 'deleteTaskConfirmRecordOnly',
    });
    assert.deepEqual(selectDeleteTaskConfirmCopy(makeTask({ sessionId: 's_bot' })), {
      key: 'deleteTaskConfirmWithSession',
    });
    assert.deepEqual(
      selectDeleteTaskConfirmCopy(
        makeTask({
          sessionId: 's_bot',
          worktree: { path: '/wt/1', branch: 'yi/1', repo: '/repo' },
        }),
      ),
      { key: 'deleteTaskConfirmWithWorktree' },
    );
    assert.deepEqual(
      selectDeleteTaskConfirmCopy(
        makeTask({
          sessionId: 's_user',
          worktree: { repoRoot: '/repo', branch: 'feat/u' },
          spec: { adopted: true, adoptedSessionId: 's_user' },
        }),
      ),
      { key: 'deleteTaskConfirmAdopted' },
    );

    const baseDelRes = {
      ok: true,
      taskId: 't_1',
      deleted: true,
      keptReason: null,
      worktreePath: null,
      worktreeBranch: null,
      worktreeRemoved: false,
      sessionsDeleted: 0,
      sessionsUnbound: 0,
    };
    assert.deepEqual(selectDeleteTaskToast(baseDelRes, '/fallback'), { kind: 'info', key: 'deleteTaskDone' });
    assert.deepEqual(
      selectDeleteTaskToast({ ...baseDelRes, deleted: false, keptReason: 'dirty', worktreePath: '/wt/d' }),
      { kind: 'info', key: 'deleteTaskKeptDirty', params: { path: '/wt/d' } },
    );
    assert.deepEqual(
      selectDeleteTaskToast({ ...baseDelRes, deleted: false, keptReason: 'unmerged', worktreePath: '/wt/u' }),
      { kind: 'info', key: 'deleteTaskKeptUnmerged', params: { path: '/wt/u' } },
    );
    assert.deepEqual(
      selectDeleteTaskToast({ ...baseDelRes, deleted: false, keptReason: 'error' }, '/wt/err'),
      { kind: 'error', key: 'deleteTaskKeptWorktreeError', params: { path: '/wt/err' } },
    );
  });

  test('selectCleanupEndedToast covers all deleteRecords branches, J-gen upgrade detection, and never emits zero-count phrasing', () => {
    // J-generation old daemon detection (recordsDeleted === undefined)
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 0 }), { deleteRecordsRequested: true }),
      { kind: 'error', key: 'deleteEndedRequiresDaemonUpgrade' },
    );
    assert.deepEqual(
      selectCleanupEndedToast(makeCleanupResult({ cleaned: 4, sessionsDeleted: 4 }), { deleteRecordsRequested: true }),
      { kind: 'info', key: 'deleteEndedPartialRequiresUpgrade', params: { cleaned: 4 } },
    );

    const cases = [
      // failed > 0
      [{ deleteRecords: true, recordsDeleted: 3, cleaned: 3, failed: [{ taskId: 't1', error: 'e' }], worktreesKept: 2 }, 'deleteEndedDoneWithFailedAndKept'],
      [{ deleteRecords: true, recordsDeleted: 3, cleaned: 3, failed: [{ taskId: 't1', error: 'e' }], worktreesKept: 0 }, 'deleteEndedDoneWithFailed'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 0, failed: [{ taskId: 't1', error: 'e' }], worktreesKept: 2 }, 'deleteEndedFailedOnlyWithKept'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 0, failed: [{ taskId: 't1', error: 'e' }], worktreesKept: 0 }, 'deleteEndedFailedOnly'],
      // deleted === 0 && cleaned === 0
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 0, worktreesKept: 2 }, 'deleteEndedOnlyKeptWorktrees'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 0, worktreesKept: 0 }, 'deleteEndedNothing'],
      // hasMore && remaining > 0
      [{ deleteRecords: true, recordsDeleted: 500, cleaned: 500, worktreesKept: 2, hasMore: true, remaining: 15 }, 'deleteEndedDoneMoreWithKept'],
      [{ deleteRecords: true, recordsDeleted: 500, cleaned: 500, worktreesKept: 0, hasMore: true, remaining: 15 }, 'deleteEndedDoneMore'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 500, worktreesKept: 2, hasMore: true, remaining: 15 }, 'deleteEndedCleanedMoreWithKept'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 500, worktreesKept: 0, hasMore: true, remaining: 15 }, 'deleteEndedCleanedMore'],
      // deleted === 0 && cleaned > 0
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 2, sessionsDeleted: 2, worktreesKept: 2 }, 'deleteEndedCleanedOnlyKept'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 2, sessionsDeleted: 0, worktreesKept: 2 }, 'deleteEndedCleanedOnlyKeptNoSessions'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 2, sessionsDeleted: 2, worktreesKept: 0 }, 'deleteEndedCleanedOnly'],
      [{ deleteRecords: true, recordsDeleted: 0, cleaned: 2, sessionsDeleted: 0, worktreesKept: 0 }, 'deleteEndedCleanedOnlyGeneric'],
      // deleted > 0
      [{ deleteRecords: true, recordsDeleted: 5, cleaned: 5, sessionsDeleted: 4, worktreesRemoved: 2, worktreesKept: 1 }, 'deleteEndedDoneFull'],
      [{ deleteRecords: true, recordsDeleted: 5, cleaned: 5, sessionsDeleted: 0, worktreesRemoved: 2, worktreesKept: 1 }, 'deleteEndedDoneWorktreesAndKept'],
      [{ deleteRecords: true, recordsDeleted: 5, cleaned: 5, sessionsDeleted: 4, worktreesRemoved: 2, worktreesKept: 0 }, 'deleteEndedDoneWithWorktrees'],
      [{ deleteRecords: true, recordsDeleted: 5, cleaned: 5, sessionsDeleted: 0, worktreesRemoved: 2, worktreesKept: 0 }, 'deleteEndedDoneWorktreesOnly'],
      [{ deleteRecords: true, recordsDeleted: 5, cleaned: 5, sessionsDeleted: 4, worktreesRemoved: 0, worktreesKept: 1 }, 'deleteEndedDoneWithSessionsAndKept'],
      [{ deleteRecords: true, recordsDeleted: 5, cleaned: 5, sessionsDeleted: 0, worktreesRemoved: 0, worktreesKept: 1 }, 'deleteEndedDoneWithKept'],
      [{ deleteRecords: true, recordsDeleted: 5, cleaned: 5, sessionsDeleted: 4, worktreesRemoved: 0, worktreesKept: 0 }, 'deleteEndedDoneWithSessions'],
      [{ deleteRecords: true, recordsDeleted: 2, cleaned: 2, sessionsDeleted: 0, sessionsUnbound: 2 }, 'deleteEndedDoneUnbound'],
      [{ deleteRecords: true, recordsDeleted: 90, cleaned: 90, sessionsDeleted: 0, sessionsUnbound: 0 }, 'deleteEndedDoneRecordsOnly'],
    ];

    for (const [overrides, expectedKey] of cases) {
      const spec = selectCleanupEndedToast(makeCleanupResult(overrides), { deleteRecordsRequested: true });
      assert.equal(spec.key, expectedKey, `expected ${expectedKey} for ${JSON.stringify(overrides)}`);
      const params = 'params' in spec ? spec.params : {};
      for (const [k, v] of Object.entries(params)) {
        if (typeof v === 'number') {
          assert.ok(v > 0, `numeric param ${k} must be > 0 for ${expectedKey}`);
        }
      }
      const enText = interpolate(enBots[spec.key], params);
      const zhText = interpolate(zhBots[spec.key], params);
      assert.doesNotMatch(enText, /Deleted 0|0 session\(s\)|0 worktree\(s\)|\{\{/);
      assert.doesNotMatch(zhText, /\b0\b|\{\{/);
    }
  });

  test('collectDeletableBotSessionIds excludes adopted, bot main, blocked, and active sessions', () => {
    const allTasks = [
      makeTask({ id: 't_active', state: 'working', sessionId: 's_shared_active' }),
      makeTask({ id: 't_ok', state: 'done', sessionId: 's_bot_1', spec: { priorSessions: [{ sessionId: 's_bot_prior', mode: 'repo', cwd: '/r', endedAt: 1 }] } }),
      makeTask({ id: 't_main_clash', state: 'done', sessionId: 's_bot_main' }),
      makeTask({ id: 't_shared', state: 'done', sessionId: 's_shared_active' }),
      makeTask({ id: 't_blocked', state: 'done', sessionId: 's_blocked_sess' }),
      makeTask({
        id: 't_adopted',
        state: 'done',
        sessionId: 's_bot_2',
        spec: {
          adopted: true,
          adoptedSessionId: 's_user_orig',
          priorSessions: [
            { sessionId: 's_user_orig', mode: 'repo', cwd: '/r', endedAt: 1 },
            { sessionId: 's_bot_already_cleaned', mode: 'repo', cwd: '/r', endedAt: 2, cleaned: true },
          ],
        },
      }),
    ];

    const protectedSids = collectProtectedActiveSessionIds(allTasks);
    assert.deepEqual([...protectedSids], ['s_shared_active']);

    const deletable = collectDeletableBotSessionIds(allTasks, {
      botMainSessionId: 's_bot_main',
      blockedTaskIds: new Set(['t_blocked']),
      protectedSessionIds: protectedSids,
    });
    assert.deepEqual(deletable, ['s_bot_1', 's_bot_prior', 's_bot_2']);
  });

  test('createPendingDeleteTracker ref-counts overlapping calls and makes unmark idempotent', () => {
    const tracker = createPendingDeleteTracker();
    const unmarkBatch = tracker.mark(['local::s1', 'local::s2', 'local::s1']); // duplicate in same call counts once
    const unmarkSingle = tracker.mark(['local::s1']);

    assert.equal(tracker.has('local::s1'), true);
    assert.equal(tracker.has('local::s2'), true);
    assert.equal(tracker.size(), 2);

    // Single delete finishes early (e.g. BUSY): s1 MUST stay protected until batch finishes
    unmarkSingle();
    assert.equal(tracker.has('local::s1'), true);
    // Double release is idempotent (must NOT decrement batch's refcount)
    unmarkSingle();
    assert.equal(tracker.has('local::s1'), true);
    assert.equal(tracker.has('local::s2'), true);

    unmarkBatch();
    assert.equal(tracker.has('local::s1'), false);
    assert.equal(tracker.has('local::s2'), false);
    assert.equal(tracker.size(), 0);
  });

  test('isTerminalTaskState enforces explicit terminal whitelist fail-closed', () => {
    for (const st of ['done', 'failed', 'stopped']) {
      assert.equal(isTerminalTaskState(st), true, `${st} must be terminal`);
    }
    for (const st of ['queued', 'working', 'needsYou', 'reviewing', 'ready', 'blocked', 'unknown', '']) {
      assert.equal(isTerminalTaskState(st), false, `${st} must NOT be terminal`);
    }
  });

  test('shouldEagerlyEvictBatchDeletedSessions blocks stale/partial/zero-delete mis-eviction and allows exact full match', () => {
    const fullMatch = makeCleanupResult({
      deleteRecords: true,
      matched: 2,
      cleaned: 2,
      recordsDeleted: 2,
      sessionsDeleted: 2,
    });
    assert.equal(shouldEagerlyEvictBatchDeletedSessions(fullMatch, 2, 2), true);
    assert.equal(shouldEagerlyEvictBatchDeletedSessions(fullMatch, 2, 1), true);

    // Zero sessions deleted (e.g. task restarted or newly pending-blocked while confirm dialog was open) -> MUST refuse
    assert.equal(
      shouldEagerlyEvictBatchDeletedSessions(
        makeCleanupResult({ deleteRecords: true, matched: 0, cleaned: 0, recordsDeleted: 0, sessionsDeleted: 0 }),
        1,
        1,
      ),
      false,
    );
    assert.equal(
      shouldEagerlyEvictBatchDeletedSessions(
        makeCleanupResult({ deleteRecords: true, matched: 2, cleaned: 2, recordsDeleted: 2, sessionsDeleted: 0 }),
        1,
        1,
      ),
      false,
    );

    // Partial session deletion (sessionsDeleted < liveDeletableCount; another task silently excluded by auto-scan) -> MUST refuse
    assert.equal(
      shouldEagerlyEvictBatchDeletedSessions(
        makeCleanupResult({ deleteRecords: true, matched: 1, cleaned: 1, recordsDeleted: 1, sessionsDeleted: 1 }),
        2,
        2,
      ),
      false,
    );

    // Zero records deleted -> MUST refuse
    assert.equal(
      shouldEagerlyEvictBatchDeletedSessions(
        makeCleanupResult({ deleteRecords: true, matched: 1, cleaned: 1, recordsDeleted: 0, sessionsDeleted: 1 }),
        1,
        1,
      ),
      false,
    );

    // Non-delete mode, failed, hasMore, worktreesKept, skipped, or empty deletable list -> MUST refuse
    assert.equal(shouldEagerlyEvictBatchDeletedSessions({ ...fullMatch, deleteRecords: false }, 2, 2), false);
    assert.equal(
      shouldEagerlyEvictBatchDeletedSessions({ ...fullMatch, failed: [{ taskId: 't_1', error: 'err' }] }, 2, 2),
      false,
    );
    assert.equal(shouldEagerlyEvictBatchDeletedSessions({ ...fullMatch, hasMore: true, remaining: 5 }, 2, 2), false);
    assert.equal(shouldEagerlyEvictBatchDeletedSessions({ ...fullMatch, worktreesKept: 1 }, 2, 2), false);
    assert.equal(
      shouldEagerlyEvictBatchDeletedSessions(
        { ...fullMatch, skipped: [{ taskId: 't_1', reason: 'notEnded' }] },
        2,
        2,
      ),
      false,
    );
    assert.equal(shouldEagerlyEvictBatchDeletedSessions(fullMatch, 0, 0), false);
  });

  test('shouldEagerlyEvictSingleDeletedSessions refuses cross-Bot protected session mis-eviction when sessionsDeleted is 0 or partial', () => {
    const base = {
      ok: true,
      taskId: 't_1',
      deleted: true,
      keptReason: null,
      worktreePath: null,
      worktreeBranch: null,
      worktreeRemoved: false,
      sessionsDeleted: 1,
      sessionsUnbound: 0,
    };

    // Exact match: record and live session both deleted
    assert.equal(shouldEagerlyEvictSingleDeletedSessions(base, 1, 1), true);
    // Session deleted while dirty worktree kept (deleted: false, sessionsDeleted: 1) -> safe to evict deleted session
    assert.equal(
      shouldEagerlyEvictSingleDeletedSessions({ ...base, deleted: false, keptReason: 'dirty' }, 1, 1),
      true,
    );
    // Cross-Bot protected session: record deleted (deleted: true), but daemon skipped session.delete (sessionsDeleted: 0) -> MUST refuse
    assert.equal(
      shouldEagerlyEvictSingleDeletedSessions({ ...base, deleted: true, sessionsDeleted: 0 }, 1, 1),
      false,
    );
    // Partial deletion when task had 2 live sessions (e.g. one protected by another Bot) -> MUST refuse
    assert.equal(
      shouldEagerlyEvictSingleDeletedSessions({ ...base, deleted: true, sessionsDeleted: 1 }, 2, 2),
      false,
    );
    // Empty deletable list -> MUST refuse
    assert.equal(shouldEagerlyEvictSingleDeletedSessions(base, 0, 0), false);
  });
});
