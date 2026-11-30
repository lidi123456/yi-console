import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  filterHistoryEntries,
  formatFileSize,
  groupHistoryByProject,
  mergeHistoryWithLiveSessions,
} from '../src/historyModel.ts';

function mkEntry(over = {}) {
  return {
    tool: 'codex',
    id: 'ext-1',
    cwd: '/data/git/yi-console',
    title: 'Fix scan speed',
    updatedAt: 1_700_000_000_000,
    messageCount: 10,
    readable: true,
    importedSessionId: null,
    projectRoot: '/data/git/yi-console',
    branch: 'main',
    fileSize: 4096,
    noise: false,
    ...over,
  };
}

describe('historyCache grouping and filtering', () => {
  test('mergeHistoryWithLiveSessions attaches and clears importedSessionId live', () => {
    const entries = [
      mkEntry({ id: 'ext-1', importedSessionId: null }),
      mkEntry({ id: 'ext-2', importedSessionId: 'deleted-sid' }),
    ];
    const merged = mergeHistoryWithLiveSessions(entries, [
      {
        id: 'sid-1',
        tool: 'codex',
        mode: 'structured',
        cwd: '/data/git/yi-console',
        title: 'Live',
        status: 'exited',
        externalId: 'ext-1',
        createdAt: 1,
        updatedAt: 1,
        lastSeq: 0,
        pendingPermissions: 0,
        usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0 },
        queued: [],
        backgroundTasks: [],
        sideChat: false,
      },
    ]);
    assert.equal(merged[0].importedSessionId, 'sid-1');
    assert.equal(merged[1].importedSessionId, null);

    // Re-bound / cleared Yi session (same id, different externalId) must clear stale binding
    const cleared = mergeHistoryWithLiveSessions(
      [mkEntry({ id: 'ext-1', importedSessionId: 'sid-1' })],
      [
        {
          id: 'sid-1',
          tool: 'codex',
          mode: 'structured',
          cwd: '/data/git/yi-console',
          title: 'Cleared',
          status: 'exited',
          externalId: 'ext-new-after-clear',
          createdAt: 1,
          updatedAt: 1,
          lastSeq: 0,
          pendingPermissions: 0,
          usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0 },
          queued: [],
          backgroundTasks: [],
          sideChat: false,
        },
      ],
    );
    assert.equal(cleared[0].importedSessionId, null);

    // Unloaded host sessions (`undefined`) must preserve existing cache bindings without false clearing
    const preserved = mergeHistoryWithLiveSessions([mkEntry({ id: 'ext-1', importedSessionId: 'sid-1' })], undefined);
    assert.equal(preserved[0].importedSessionId, 'sid-1');
  });

  test('filterHistoryEntries hides imported by default and matches projectRoot for worktrees', () => {
    const now = 1_700_100_000_000;
    const entries = [
      mkEntry({ id: 'new-wt', cwd: '/home/.yi-console/worktrees/wt-1', projectRoot: '/data/git/yi-console', updatedAt: now - 1000 }),
      mkEntry({ id: 'already', importedSessionId: 's-1', updatedAt: now - 2000 }),
      mkEntry({ id: 'old', updatedAt: now - 40 * 86_400_000 }),
    ];
    const res30 = filterHistoryEntries(entries, {
      dir: '/data/git/yi-console',
      hideImported: true,
      range: '30d',
      now,
    });
    assert.equal(res30.importedHidden, 1);
    assert.deepEqual(
      res30.filtered.map((e) => e.id),
      ['new-wt'],
    );

    const resShown = filterHistoryEntries(entries, {
      dir: '/data/git/yi-console',
      hideImported: false,
      range: 'all',
      now,
    });
    assert.equal(resShown.filtered.length, 3);
  });

  test('groupHistoryByProject rolls linked worktrees under main repo root', () => {
    const entries = [
      mkEntry({ id: 'a', cwd: '/data/git/yi-console', projectRoot: '/data/git/yi-console', branch: 'main', updatedAt: 100 }),
      mkEntry({
        id: 'b',
        tool: 'claude',
        cwd: '/home/.yi-console/worktrees/yi-console/wt-1',
        projectRoot: '/data/git/yi-console',
        branch: 'feat/wt',
        updatedAt: 200,
      }),
      mkEntry({ id: 'c', cwd: '/data/git/other', projectRoot: '/data/git/other', branch: 'dev', updatedAt: 50 }),
    ];
    const groups = groupHistoryByProject(entries);
    assert.equal(groups.length, 2);
    assert.equal(groups[0].name, 'yi-console');
    assert.equal(groups[0].worktreeCount, 1);
    assert.equal(groups[0].branch, 'main');
    assert.equal(groups[0].entries.length, 2);
    assert.deepEqual(groups[0].tools, ['claude', 'codex']);
    assert.equal(groups[1].name, 'other');
  });

  test('formatFileSize formats MB and KB cleanly', () => {
    assert.equal(formatFileSize(42 * 1024 * 1024), '42 MB');
    assert.equal(formatFileSize(512 * 1024), '512 KB');
    assert.equal(formatFileSize(0), '');
  });
});
