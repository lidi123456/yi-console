import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  afterSubmitWorktreeChoice,
  buildSessionByDir,
  formatWorktreeTail,
  hasValidCommit,
  inferGitHintFromSessions,
  mergeWorktreeDetails,
  overlayStaleWorktreeDetails,
  partitionBaseBranches,
  partitionExistingWorktrees,
  resolveWorktreeChoice,
} from '../src/worktreePickerModel.ts';

function makeSession(overrides) {
  return {
    id: 's-1',
    tool: 'claude',
    mode: 'structured',
    cwd: '/repo',
    title: 'Session',
    status: 'idle',
    externalId: null,
    createdAt: 1000,
    updatedAt: 1000,
    ...overrides,
  };
}

describe('worktreePickerModel', () => {
  test('resolveWorktreeChoice defaults to new worktree from currentBranch on main repo', () => {
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: null,
        curLinkedWt: null,
        currentBranch: 'main',
      }),
      { kind: 'new', base: 'main' },
    );

    // Linked worktree attaches directly unless overridden
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: null,
        curLinkedWt: { path: '/wt/feat', branch: 'feat/x' },
        currentBranch: 'main',
      }),
      { kind: 'existing', path: '/wt/feat', branch: 'feat/x' },
    );

    // Non-git falls back to main
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: false,
        userPick: null,
        curLinkedWt: null,
        currentBranch: 'main',
      }),
      { kind: 'main' },
    );

    // User pick wins over default
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: { kind: 'main' },
        curLinkedWt: null,
        currentBranch: 'main',
      }),
      { kind: 'main' },
    );
  });

  test('inferGitHintFromSessions detects linked worktree and main repo hints', () => {
    const sessions = [
      makeSession({
        id: 's1',
        cwd: '/home/user/.yi-console/worktrees/repo-1/s-1',
        updatedAt: 2000,
        worktree: { repoRoot: '/home/user/repo', branch: 'yi/fix-bug', baseBranch: 'main' },
      }),
      makeSession({
        id: 's2',
        cwd: '/home/user/.yi-console/worktrees/repo-1/s-2',
        updatedAt: 5000,
        worktree: { repoRoot: '/home/user/repo', branch: 'yi/newer', baseBranch: 'develop' },
      }),
    ];

    assert.deepEqual(inferGitHintFromSessions('/home/user/repo/', sessions), {
      repo: '/home/user/repo',
      currentBranch: 'develop',
      linkedWt: null,
    });

    assert.deepEqual(inferGitHintFromSessions('/home/user/.yi-console/worktrees/repo-1/s-1', sessions), {
      repo: '/home/user/repo',
      currentBranch: 'yi/fix-bug',
      linkedWt: {
        path: '/home/user/.yi-console/worktrees/repo-1/s-1',
        branch: 'yi/fix-bug',
      },
    });

    assert.equal(inferGitHintFromSessions('/home/user/other', sessions), null);
  });

  test('partitionBaseBranches keeps currentBranch first and separates occupied temp branches', () => {
    const existingWorktrees = [
      {
        path: '/home/u/.yi-console/worktrees/yi-console/s-1',
        head: 'abc',
        branch: 'yi/web-cookie',
        detached: false,
        isMain: false,
        isCurrent: false,
        bare: false,
        prunable: false,
      },
      {
        path: '/data/custom-wt/amber-fox',
        head: 'bcd',
        branch: 'tmp/amber-fox',
        detached: false,
        isMain: false,
        isCurrent: false,
        bare: false,
        prunable: false,
      },
      {
        path: '/data/git/yi-console-p2',
        head: 'def',
        branch: 'feat/p2-turn-checkpoints',
        detached: false,
        isMain: false,
        isCurrent: false,
        bare: false,
        prunable: false,
      },
    ];

    // Before branches load (Tier 1 only), currentBranch still appears as primary[0]
    const beforeBranches = partitionBaseBranches({
      branches: [],
      currentBranch: 'main',
      defaultBranch: 'main',
      existingWorktrees,
      query: '',
    });
    assert.deepEqual(
      beforeBranches.primary.map((b) => b.name),
      ['main'],
    );

    // After branches load: occupied tmp/* and legacy yi/* move to tempOccupied (even under custom root paths),
    // while external feature branches stay in primary
    const loaded = partitionBaseBranches({
      branches: [
        { name: 'yi/web-cookie', current: false },
        { name: 'tmp/amber-fox', current: false },
        { name: 'feat/bots', current: false },
        { name: 'feat/p2-turn-checkpoints', current: false },
        { name: 'main', current: true },
      ],
      currentBranch: 'main',
      defaultBranch: 'main',
      existingWorktrees,
      query: '',
    });
    assert.deepEqual(
      loaded.primary.map((b) => b.name),
      ['main', 'feat/bots', 'feat/p2-turn-checkpoints'],
    );
    assert.deepEqual(
      loaded.tempOccupied.map((b) => b.name),
      ['yi/web-cookie', 'tmp/amber-fox'],
    );
    assert.equal(loaded.totalCount, 5);

    // Query filters across both groups
    const filtered = partitionBaseBranches({
      branches: [
        { name: 'yi/web-cookie', current: false },
        { name: 'feat/bots', current: false },
        { name: 'main', current: true },
      ],
      currentBranch: 'main',
      defaultBranch: 'main',
      existingWorktrees,
      query: 'COOKIE',
    });
    assert.equal(filtered.primary.length, 0);
    assert.deepEqual(
      filtered.tempOccupied.map((b) => b.name),
      ['yi/web-cookie'],
    );
  });

  test('partitionExistingWorktrees ranks running > idle > dirty > clean and isolates merged', () => {
    const sessions = [
      makeSession({ id: 's1', cwd: '/wt/running', title: 'Active task', status: 'running', updatedAt: 10 }),
      makeSession({ id: 's2', cwd: '/wt/idle', title: 'Paused chat', status: 'idle', updatedAt: 20 }),
    ];
    const sessionByDir = buildSessionByDir(sessions);

    const wts = [
      { path: '/repo', head: 'h0', branch: 'main', detached: false, isMain: true, isCurrent: true, bare: false, prunable: false },
      { path: '/wt/clean', head: 'h1', branch: 'alpha-clean', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false, dirtyCount: 0 },
      { path: '/wt/dirty', head: 'h2', branch: 'zeta-dirty', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false, dirtyCount: 3 },
      { path: '/wt/idle', head: 'h3', branch: 'beta-idle', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false },
      { path: '/wt/running', head: 'h4', branch: 'gamma-run', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false },
      { path: '/wt/merged', head: 'h5', branch: 'old-merged', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false, merged: true, dirtyCount: 0 },
      { path: '/wt/merged-dirty', head: 'h5b', branch: 'wip-uncommitted', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false, merged: true, dirtyCount: 1 },
      { path: '/wt/gone', head: 'h6', branch: 'gone-wt', detached: false, isMain: false, isCurrent: false, bare: false, prunable: true },
    ];

    const res = partitionExistingWorktrees({ existingWorktrees: wts, sessionByDir, query: '' });
    assert.deepEqual(
      res.active.map((w) => w.branch),
      ['gamma-run', 'beta-idle', 'wip-uncommitted', 'zeta-dirty', 'alpha-clean'],
    );
    assert.deepEqual(
      res.merged.map((w) => w.branch),
      ['old-merged', 'gone-wt'],
    );
    assert.equal(res.totalCount, 7);

    // Search matches bound session title too
    const byTitle = partitionExistingWorktrees({ existingWorktrees: wts, sessionByDir, query: 'Paused' });
    assert.deepEqual(
      byTitle.active.map((w) => w.branch),
      ['beta-idle'],
    );
    assert.equal(byTitle.merged.length, 0);
  });

  test('formatWorktreeTail collapses managed worktrees paths and keeps repo folder names', () => {
    assert.equal(formatWorktreeTail('/root/.yi-console/worktrees/yi-console-9a291419/s-afd9c1bd'), '…/s-afd9c1bd');
    assert.equal(formatWorktreeTail('C:\\Users\\di3.li\\.yi-console\\worktrees\\repo-1\\s-1234'), '…/s-1234');
    assert.equal(formatWorktreeTail('/data/git/yi-console-p2'), 'yi-console-p2');
  });

  test('mergeWorktreeDetails preserves cached details when head and branch match', () => {
    const prev = [
      {
        path: '/wt/a',
        head: '111',
        branch: 'feat/a',
        detached: false,
        isMain: false,
        isCurrent: false,
        bare: false,
        prunable: false,
        dirtyCount: 4,
        ahead: 2,
        merged: false,
      },
      {
        path: '/wt/b',
        head: '222',
        branch: 'feat/b',
        detached: false,
        isMain: false,
        isCurrent: false,
        bare: false,
        prunable: false,
        dirtyCount: 1,
        merged: true,
      },
    ];
    const fresh = [
      { path: '/wt/a', head: '111', branch: 'feat/a', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false },
      { path: '/wt/b', head: '333', branch: 'feat/b', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false },
    ];
    const merged = mergeWorktreeDetails(fresh, prev);
    assert.equal(merged[0].dirtyCount, 4);
    assert.equal(merged[0].ahead, 2);
    assert.equal(merged[0].merged, false);
    assert.equal(merged[1].dirtyCount, undefined);
    assert.equal(merged[1].merged, undefined);
  });

  test('afterSubmitWorktreeChoice preserves explicit main/existing/new mode and clears only one-off custom branch', () => {
    assert.equal(afterSubmitWorktreeChoice(null), null);
    assert.deepEqual(afterSubmitWorktreeChoice({ kind: 'main' }), { kind: 'main' });
    assert.deepEqual(
      afterSubmitWorktreeChoice({ kind: 'existing', path: '/wt/a', branch: 'yi/a' }),
      { kind: 'existing', path: '/wt/a', branch: 'yi/a' },
    );
    assert.deepEqual(afterSubmitWorktreeChoice({ kind: 'new', base: 'feat/bots' }), { kind: 'new', base: 'feat/bots' });
    assert.deepEqual(
      afterSubmitWorktreeChoice({ kind: 'new', base: 'main', branch: 'feat/one-off' }),
      { kind: 'new', base: 'main' },
    );
  });

  test('hasValidCommit rejects empty and all-zero unborn object ids', () => {
    assert.equal(hasValidCommit(null), false);
    assert.equal(hasValidCommit(undefined), false);
    assert.equal(hasValidCommit(''), false);
    assert.equal(hasValidCommit('0000000000000000000000000000000000000000'), false);
    assert.equal(hasValidCommit('a1b2c3d4e5f6'), true);
  });

  test('resolveWorktreeChoice handles handoff (defaultToMain), unborn repos, and detached HEAD', () => {
    // Handoff from main directory stays in main directory by default so uncommitted edits stay visible
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: null,
        curLinkedWt: null,
        currentBranch: 'main',
        defaultToMain: true,
      }),
      { kind: 'main' },
    );

    // Handoff from a linked worktree stays attached to that worktree by default
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: null,
        curLinkedWt: { path: '/wt/feat', branch: 'feat/x' },
        currentBranch: 'main',
        defaultToMain: true,
      }),
      { kind: 'existing', path: '/wt/feat', branch: 'feat/x' },
    );

    // Explicit user pick still overrides defaultToMain
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: { kind: 'new', base: 'main' },
        curLinkedWt: null,
        currentBranch: 'main',
        defaultToMain: true,
      }),
      { kind: 'new', base: 'main' },
    );

    // Unborn repository (no commits yet) falls back to main directory
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: null,
        curLinkedWt: null,
        currentBranch: 'main',
        hasCommits: false,
      }),
      { kind: 'main' },
    );

    // Detached HEAD uses 'HEAD' rather than falling back to defaultBranch
    assert.deepEqual(
      resolveWorktreeChoice({
        isGitRepo: true,
        userPick: null,
        curLinkedWt: null,
        currentBranch: 'HEAD',
        hasCommits: true,
      }),
      { kind: 'new', base: 'HEAD' },
    );
  });

  test('partitionBaseBranches keeps detached HEAD first with defaultBranch explicit and skips unborn branches', () => {
    const detached = partitionBaseBranches({
      branches: [
        { name: 'feat/other', current: false },
        { name: 'main', current: false },
      ],
      currentBranch: 'HEAD',
      defaultBranch: 'main',
      existingWorktrees: [],
      query: '',
      detachedHead: true,
      detachedSha: 'a1b2c3d',
      hasCommits: true,
    });
    assert.deepEqual(
      detached.primary.map((b) => b.name),
      ['HEAD', 'main', 'feat/other'],
    );

    const bySha = partitionBaseBranches({
      branches: [
        { name: 'feat/other', current: false },
        { name: 'main', current: false },
      ],
      currentBranch: 'HEAD',
      defaultBranch: 'main',
      existingWorktrees: [],
      query: 'a1b2',
      detachedHead: true,
      detachedSha: 'a1b2c3d',
      hasCommits: true,
    });
    assert.deepEqual(
      bySha.primary.map((b) => b.name),
      ['HEAD'],
    );

    const unborn = partitionBaseBranches({
      branches: [],
      currentBranch: 'main',
      defaultBranch: 'main',
      existingWorktrees: [],
      query: '',
      hasCommits: false,
    });
    assert.deepEqual(unborn.primary, []);
  });

  test('overlayStaleWorktreeDetails updates matching entries without rolling back newer list or branch renames', () => {
    const current = [
      { path: '/wt/unchanged', head: '111', branch: 'feat/unchanged', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false },
      { path: '/wt/renamed', head: '222', branch: 'feat/new-name', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false },
      { path: '/wt/added', head: '333', branch: 'feat/added', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false },
    ];
    const staleDetails = [
      { path: '/wt/unchanged', head: '111', branch: 'feat/unchanged', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false, dirtyCount: 2, ahead: 1, merged: false },
      { path: '/wt/renamed', head: '222', branch: 'feat/old-name', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false, dirtyCount: 5, merged: true },
      { path: '/wt/removed', head: '444', branch: 'feat/removed', detached: false, isMain: false, isCurrent: false, bare: false, prunable: false, dirtyCount: 1 },
    ];

    const overlaid = overlayStaleWorktreeDetails(current, staleDetails);
    assert.deepEqual(
      overlaid.map((w) => [w.path, w.branch]),
      [
        ['/wt/unchanged', 'feat/unchanged'],
        ['/wt/renamed', 'feat/new-name'],
        ['/wt/added', 'feat/added'],
      ],
    );
    assert.equal(overlaid[0].dirtyCount, 2);
    assert.equal(overlaid[0].ahead, 1);
    assert.equal(overlaid[1].dirtyCount, undefined);
    assert.equal(overlaid[1].merged, undefined);
    assert.equal(overlaid[2].dirtyCount, undefined);
  });
});
