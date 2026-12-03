import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  applyMarkSeen,
  applyMarkUnread,
  canToggleReadState,
  isChatRunningSession,
  isSessionUnread,
  isTerminalLiveSession,
  isTurnUnseen,
  pickGroupSummary,
  resolveMainStatus,
  SEEN_MAX,
  sessionStatusClass,
} from '../src/sidebarStatus.ts';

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
    cwd: '/repo/yi-console',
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

describe('sidebarStatus', () => {
  test('distinguishes chat running from live terminal sessions', () => {
    const chatRunning = makeSession({ status: 'running' });
    assert.equal(isChatRunningSession(chatRunning), true);
    assert.equal(isTerminalLiveSession(chatRunning), false);
    assert.equal(sessionStatusClass(chatRunning), 'busy');
    assert.deepEqual(resolveMainStatus(chatRunning, { unseen: false, active: false }), { kind: 'busy' });

    const termRunning = makeSession({ tool: 'claude', mode: 'terminal', status: 'running' });
    assert.equal(isChatRunningSession(termRunning), false);
    assert.equal(isTerminalLiveSession(termRunning), true);
    assert.equal(sessionStatusClass(termRunning), 'idle');
    assert.deepEqual(resolveMainStatus(termRunning, { unseen: true, active: false }), { kind: 'none' });

    const shellRunning = makeSession({ tool: 'shell', mode: 'terminal', status: 'running' });
    assert.equal(isTerminalLiveSession(shellRunning), true);
    assert.equal(sessionStatusClass(shellRunning), 'idle');
    assert.deepEqual(resolveMainStatus(shellRunning, { unseen: false, active: false }), { kind: 'none' });

    const termExited = makeSession({ tool: 'shell', mode: 'terminal', status: 'exited' });
    assert.equal(isTerminalLiveSession(termExited), false);
    assert.equal(sessionStatusClass(termExited), 'off');
  });

  test('never marks files or browser sessions as running or unread', () => {
    for (const tool of ['files', 'browser']) {
      const s = makeSession({ tool, status: 'running', turn: { endedAt: 1_700_000_020_000 } });
      assert.equal(isChatRunningSession(s), false);
      assert.equal(isTerminalLiveSession(s), false);
      assert.equal(sessionStatusClass(s), 'idle');
      assert.equal(isSessionUnread(s, { unseen: true, active: false }), false);
      assert.equal(canToggleReadState(s), false);
      assert.deepEqual(resolveMainStatus(s, { unseen: true, active: false }), { kind: 'none' });
    }
  });

  test('applies priority: approval count > attn > busy > err > wait > paused > unread > none', () => {
    const ended = { turn: { endedAt: 1_700_000_020_000 } };

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, pendingPermissions: 2, status: 'running' }), { unseen: true, active: false }),
      { kind: 'attn-count', count: 2 },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, status: 'waiting-permission' }), { unseen: true, active: false }),
      { kind: 'attn' },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, restartInterrupted: true, status: 'idle' }), { unseen: true, active: false }),
      { kind: 'attn' },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, status: 'running' }), { unseen: true, active: false }),
      { kind: 'busy' },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, status: 'error' }), { unseen: true, active: false }),
      { kind: 'err' },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, autoResume: { at: 1_700_000_500_000 } }), { unseen: true, active: false }),
      { kind: 'wait', at: 1_700_000_500_000 },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, autoResumePaused: { at: 1_700_000_500_000 } }), { unseen: true, active: false }),
      { kind: 'paused' },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, status: 'idle' }), { unseen: true, active: false }),
      { kind: 'unread' },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, status: 'idle' }), { unseen: true, active: true }),
      { kind: 'none' },
    );

    assert.deepEqual(
      resolveMainStatus(makeSession({ ...ended, status: 'idle' }), { unseen: false, active: false }),
      { kind: 'none' },
    );
  });

  test('canToggleReadState only allows finished idle/exited chat sessions', () => {
    const finished = makeSession({ status: 'idle', turn: { endedAt: 1_700_000_020_000 } });
    assert.equal(canToggleReadState(finished), true);

    const exitedFinished = makeSession({ status: 'exited', turn: { endedAt: 1_700_000_020_000 } });
    assert.equal(canToggleReadState(exitedFinished), true);

    assert.equal(canToggleReadState(makeSession({ status: 'idle' })), false);
    assert.equal(canToggleReadState(makeSession({ status: 'running', turn: { endedAt: 1_700_000_020_000 } })), false);
    assert.equal(canToggleReadState(makeSession({ status: 'error', turn: { endedAt: 1_700_000_020_000 } })), false);
    assert.equal(canToggleReadState(makeSession({ mode: 'terminal', turn: { endedAt: 1_700_000_020_000 } })), false);
  });

  test('pickGroupSummary orders attn > busy > err > wait > unread', () => {
    assert.equal(pickGroupSummary(null, 'unread'), 'unread');
    assert.equal(pickGroupSummary('unread', 'wait'), 'wait');
    assert.equal(pickGroupSummary('wait', 'err'), 'err');
    assert.equal(pickGroupSummary('err', 'busy'), 'busy');
    assert.equal(pickGroupSummary('busy', 'attn'), 'attn');
    assert.equal(pickGroupSummary('busy', 'unread'), 'busy');
    assert.equal(pickGroupSummary('attn', 'busy'), 'attn');
  });

  test('manual unread survives ov-seen SEEN_MAX eviction for older sessions and clears on markSeen', () => {
    const since = 2_000_000;
    const seen = {};
    const manualUnread = {};

    // Fill seen to capacity with newer timestamps
    const batch = [];
    for (let i = 0; i < SEEN_MAX; i++) {
      batch.push({ key: `h1::s-${i}`, endedAt: since + 100 + i });
    }
    applyMarkSeen(seen, manualUnread, batch, since + 10_000);
    assert.equal(Object.keys(seen).length, SEEN_MAX);

    // An old session (endedAt <= since) defaults to read
    const oldKey = 'h1::old-session';
    const oldEndedAt = 1_000_000;
    assert.equal(
      isTurnUnseen({ endedAt: oldEndedAt, seenAt: seen[oldKey], manualUnreadAt: manualUnread[oldKey], since, isSideChat: false, sideHostInitialized: true }),
      false,
    );

    // Manually marking it unread stores it outside `seen` and makes it unseen
    assert.equal(applyMarkUnread(manualUnread, oldKey, oldEndedAt), true);
    assert.equal(
      isTurnUnseen({ endedAt: oldEndedAt, seenAt: seen[oldKey], manualUnreadAt: manualUnread[oldKey], since, isSideChat: false, sideHostInitialized: true }),
      true,
    );

    // 50 additional seen updates cause LRU eviction on `seen`, but manual unread remains intact
    const more = [];
    for (let i = 0; i < 50; i++) {
      more.push({ key: `h1::newer-${i}`, endedAt: since + 10_000 + i });
    }
    applyMarkSeen(seen, manualUnread, more, since + 20_000);
    assert.equal(Object.keys(seen).length, SEEN_MAX);
    assert.equal(
      isTurnUnseen({ endedAt: oldEndedAt, seenAt: seen[oldKey], manualUnreadAt: manualUnread[oldKey], since, isSideChat: false, sideHostInitialized: true }),
      true,
    );

    // Marking the old session seen clears manual unread and restores read state
    const res = applyMarkSeen(seen, manualUnread, [{ key: oldKey, endedAt: oldEndedAt }], since + 25_000);
    assert.equal(res.unreadChanged, true);
    assert.equal(oldKey in manualUnread, false);
    assert.equal(
      isTurnUnseen({ endedAt: oldEndedAt, seenAt: seen[oldKey], manualUnreadAt: manualUnread[oldKey], since, isSideChat: false, sideHostInitialized: true }),
      false,
    );
  });
});
