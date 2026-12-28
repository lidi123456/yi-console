import assert from 'node:assert/strict';
import { beforeEach, describe, test } from 'node:test';
import {
  clearNotesStatusBar,
  clearSessionStatusBar,
  filterDedupedStatusLineItems,
  getGitChangedVersion,
  getNotesStatusBar,
  getSessionGitChanged,
  getSessionStatusBar,
  gitChangedKey,
  resetGlobalStatusBarStateForTests,
  setNotesStatusBar,
  setSessionGitChanged,
  setSessionStatusBar,
  subscribeGitChanged,
  subscribeNotesStatusBar,
  subscribeSessionStatusBar,
} from '../src/globalStatusBarState.ts';

function fakeSessionBridge(hostId, sessionId) {
  return {
    hostId,
    hostName: hostId,
    hostConnected: true,
    sessionId,
    info: {
      id: sessionId,
      tool: 'acp',
      agent: 'demo-agent',
      mode: 'structured',
      title: 'Demo',
      cwd: '/repo/demo',
      status: 'idle',
      createdAt: 1,
      updatedAt: 1,
      lastSeq: 0,
      pendingPermissions: 0,
      usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
    },
    events: [],
    toolLabel: 'Demo Agent',
    canSwitchAuth: true,
    activeAccountLabel: 'user@example.com',
    branch: 'feat/demo',
    cwdShort: '/repo/demo',
    isTerminalMode: false,
    isFilesOnly: false,
    isBrowserOnly: false,
  };
}

describe('globalStatusBarState foundation', () => {
  beforeEach(() => {
    resetGlobalStatusBarStateForTests();
  });

  test('session bridge clear guards ownership so unmounting old session cannot clear active session', () => {
    let calls = 0;
    const unsub = subscribeSessionStatusBar(() => {
      calls++;
    });
    const s1 = fakeSessionBridge('h1', 's1');
    const s2 = fakeSessionBridge('h1', 's2');

    setSessionStatusBar(s1);
    assert.equal(getSessionStatusBar()?.sessionId, 's1');
    setSessionStatusBar(s2);
    assert.equal(getSessionStatusBar()?.sessionId, 's2');

    // Old session unmounts late -> must NOT wipe s2
    clearSessionStatusBar('h1', 's1');
    assert.equal(getSessionStatusBar()?.sessionId, 's2');

    // Active session unmounts -> clears cleanly
    clearSessionStatusBar('h1', 's2');
    assert.equal(getSessionStatusBar(), null);
    assert.equal(calls, 3);
    unsub();
  });

  test('notes bridge publishes and clears with optional ownerKey guard', () => {
    let calls = 0;
    const unsub = subscribeNotesStatusBar(() => {
      calls++;
    });
    setNotesStatusBar({ ownerKey: 'local:v1', vaultName: 'default', relPath: 'plan.md', metaText: 'Markdown · 420 chars' });
    assert.deepEqual(getNotesStatusBar(), {
      ownerKey: 'local:v1',
      vaultName: 'default',
      relPath: 'plan.md',
      metaText: 'Markdown · 420 chars',
    });
    // Switch vault before old vault unmounts
    setNotesStatusBar({ ownerKey: 'local:v2', vaultName: 'work', relPath: 'spec.md' });
    clearNotesStatusBar('local:v1');
    assert.equal(getNotesStatusBar()?.ownerKey, 'local:v2');

    // Matching ownerKey clears cleanly
    clearNotesStatusBar('local:v2');
    assert.equal(getNotesStatusBar(), null);

    // Unconditional clear still works for 0-arg callers
    setNotesStatusBar({ vaultName: 'default', relPath: 'a.md' });
    clearNotesStatusBar();
    assert.equal(getNotesStatusBar(), null);
    clearNotesStatusBar();
    assert.equal(calls, 5);
    unsub();
  });

  test('passive gitChangedCache normalizes paths, refreshes LRU recency, handles 0/invalid counts, and bounds size', () => {
    let ticks = 0;
    const unsub = subscribeGitChanged(() => {
      ticks++;
    });

    assert.equal(gitChangedKey('h1', '/data/repo/'), gitChangedKey('h1', '/data/repo'));
    assert.equal(gitChangedKey('h1', 'C:\\Repo\\'), gitChangedKey('h1', 'c:/repo'));
    setSessionGitChanged('h1', '/data/repo/', 4);
    assert.equal(getSessionGitChanged('h1', '/data/repo'), 4);
    const v1 = getGitChangedVersion();

    // Writing same value should not notify subscribers
    setSessionGitChanged('h1', '/data/repo', 4);
    assert.equal(getGitChangedVersion(), v1);
    assert.equal(ticks, 1);

    // Count 0 is a valid clean-repo value, while negative/NaN/null delete the entry
    setSessionGitChanged('h1', 'C:\\Repo\\', 0);
    assert.equal(getSessionGitChanged('h1', 'c:/repo'), 0);
    setSessionGitChanged('h1', 'c:/repo', -1);
    assert.equal(getSessionGitChanged('h1', 'c:/repo'), null);
    setSessionGitChanged('h1', 'c:/repo', 3);
    setSessionGitChanged('h1', 'c:/repo', Number.NaN);
    assert.equal(getSessionGitChanged('h1', 'c:/repo'), null);
    setSessionGitChanged('h1', '/data/repo', null);
    assert.equal(getSessionGitChanged('h1', '/data/repo'), null);

    // LRU cap + recency refresh on identical write: insert 200 keys, re-touch p-0 with same value, then add p-200
    for (let i = 0; i < 200; i++) {
      setSessionGitChanged('h1', `/repo/p-${i}`, i);
    }
    const vBeforeRefresh = getGitChangedVersion();
    const ticksBeforeRefresh = ticks;
    setSessionGitChanged('h1', '/repo/p-0', 0);
    assert.equal(getGitChangedVersion(), vBeforeRefresh);
    assert.equal(ticks, ticksBeforeRefresh);

    setSessionGitChanged('h1', '/repo/p-200', 200);
    assert.equal(getSessionGitChanged('h1', '/repo/p-0'), 0);
    assert.equal(getSessionGitChanged('h1', '/repo/p-1'), null);
    assert.equal(getSessionGitChanged('h1', '/repo/p-200'), 200);

    // reset notifies gitChangedListeners without incrementing version
    const ticksBeforeReset = ticks;
    resetGlobalStatusBarStateForTests();
    assert.equal(getGitChangedVersion(), 0);
    assert.equal(ticks, ticksBeforeReset + 1);
    unsub();
  });

  test('filterDedupedStatusLineItems keeps non-pinned user fields and yields to custom template', () => {
    const pinnedAll = {
      pinnedAccount: true,
      pinnedBranch: true,
      pinnedUsage: true,
      pinnedModel: true,
      pinnedDir: true,
    };

    const filtered = filterDedupedStatusLineItems(
      { items: ['tool', 'model', 'context', 'branch', 'tokens', 'dir', 'cwd', 'cost', 'lastTurn', 'account', 'quota', 'status'], template: '' },
      pinnedAll,
    );
    assert.deepEqual(filtered, ['lastTurn', 'quota', 'status']);

    // When branch/account/dir are NOT pinned, keep them while still skipping 'tool' and pinned usage/cost
    const partial = filterDedupedStatusLineItems(
      { items: ['tool', 'account', 'branch', 'dir', 'cwd', 'cost', 'status'], template: '' },
      { pinnedAccount: false, pinnedBranch: false, pinnedUsage: true, pinnedModel: true, pinnedDir: false },
    );
    assert.deepEqual(partial, ['account', 'branch', 'dir', 'cwd', 'status']);

    // Custom template returns [] because caller renders the verbatim template instead of built-in items
    const withTemplate = filterDedupedStatusLineItems(
      { items: ['cost', 'quota'], template: '{model} | {cost}' },
      pinnedAll,
    );
    assert.deepEqual(withTemplate, []);
  });
});
