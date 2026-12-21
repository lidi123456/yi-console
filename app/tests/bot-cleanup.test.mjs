import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  adoptedUserSessionId,
  classifyEndedTaskCleanup,
  hasBotCreatedWorktree,
  hasUncleanedPriorSessions,
  isKnownKeptWorktree,
  selectCleanupConfirmCopy,
  selectCleanupEndedToast,
  summarizeCleanableEnded,
} from '../src/botCleanup.ts';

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
