import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  applyMarkSeen,
  applyMarkUnread,
  canToggleReadState,
  deriveFeedEvents,
  isChatRunningSession,
  isSessionUnread,
  isTerminalLiveSession,
  isTurnUnseen,
  pickGroupSummary,
  pruneHostSeen,
  pruneSeenKeys,
  resolveMainStatus,
  SEEN_MAX,
  sessionStatusClass,
} from '../src/sidebarStatus.ts';
import { isAiDispatchedSource, suppressesCompletionNotice } from '../src/types.ts';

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

  test('marking an old turn read survives SEEN_MAX eviction, and evicted sessions stay read', () => {
    assert.equal(SEEN_MAX, 1000);
    const since = 2_000_000;
    const seen = {};
    const manualUnread = {};
    const floor = {};
    const batch = [];
    for (let i = 0; i < SEEN_MAX; i++) batch.push({ key: `h1::s-${i}`, endedAt: since + 1_000 + i });
    applyMarkSeen(seen, manualUnread, batch, since + 10_000, floor);
    assert.equal(Object.keys(seen).length, SEEN_MAX);

    // An unseen turn older than every recorded one (but after `since`)
    const oldKey = 'h1::old';
    const oldEndedAt = since + 500;
    const unseen = (k, endedAt, isSideChat = false) =>
      isTurnUnseen({ endedAt, seenAt: seen[k], manualUnreadAt: manualUnread[k], floorAt: floor.h1, since, isSideChat, sideHostInitialized: true });
    assert.equal(unseen(oldKey, oldEndedAt), true);

    // Marking it read evicts its own entry immediately; the floor keeps it read (for both main and side chats)
    const res = applyMarkSeen(seen, manualUnread, [{ key: oldKey, endedAt: oldEndedAt }], since + 20_000, floor);
    assert.equal(oldKey in seen, false);
    assert.equal(res.floorChanged, true);
    assert.equal(unseen(oldKey, oldEndedAt), false);
    assert.equal(unseen(oldKey, oldEndedAt, true), false);

    // Sessions evicted by newer marks stay read, while a newer turn on them is unread again
    applyMarkSeen(seen, manualUnread, [{ key: 'h1::new', endedAt: since + 9_000 }], since + 30_000, floor);
    assert.equal('h1::s-0' in seen, false);
    assert.equal(unseen('h1::s-0', since + 1_000), false);
    assert.equal(unseen('h1::s-0', since + 50_000), true);

    // Floors are per host
    assert.equal(floor.h2, undefined);
  });

  test('pruneSeenKeys removes deleted sessions from seen and manualUnread idempotently', () => {
    const seen = { 'h1::a': 100, 'h1::b': 200, 'h2::a': 300 };
    const manualUnread = { 'h1::a': 100, 'h1::c': 250, 'h2::a': 300 };

    const first = pruneSeenKeys(seen, manualUnread, ['h1::a', 'h1::c']);
    assert.deepEqual(first, { seenChanged: true, unreadChanged: true });
    assert.deepEqual(seen, { 'h1::b': 200, 'h2::a': 300 });
    assert.deepEqual(manualUnread, { 'h2::a': 300 });

    const second = pruneSeenKeys(seen, manualUnread, ['h1::a', 'h1::missing']);
    assert.deepEqual(second, { seenChanged: false, unreadChanged: false });
  });

  test('pruneHostSeen reconciles a host against liveKeys and clears all host state on host removal', () => {
    const seen = { 'h1::live': 100, 'h1::dead': 90, 'h2::keep': 200 };
    const manualUnread = { 'h1::live': 100, 'h1::dead': 90, 'h2::keep': 200 };
    const floor = { h1: 80, h2: 50 };
    const sideHostInit = { h1: true, h2: true };

    // Full session.list sync drops deleted entries for h1 only and keeps floor + sideHostInit
    const synced = pruneHostSeen(seen, manualUnread, floor, sideHostInit, 'h1', new Set(['h1::live']));
    assert.deepEqual(synced, { seenChanged: true, unreadChanged: true, floorChanged: false, sideInitChanged: false });
    assert.deepEqual(seen, { 'h1::live': 100, 'h2::keep': 200 });
    assert.deepEqual(manualUnread, { 'h1::live': 100, 'h2::keep': 200 });
    assert.deepEqual(floor, { h1: 80, h2: 50 });
    assert.deepEqual(sideHostInit, { h1: true, h2: true });

    // Re-running with the same liveKeys is a no-op
    assert.deepEqual(pruneHostSeen(seen, manualUnread, floor, sideHostInit, 'h1', new Set(['h1::live'])), {
      seenChanged: false,
      unreadChanged: false,
      floorChanged: false,
      sideInitChanged: false,
    });

    // Host removal drops every per-host structure for h1 while leaving h2 untouched
    const evicted = pruneHostSeen(seen, manualUnread, floor, sideHostInit, 'h1');
    assert.deepEqual(evicted, { seenChanged: true, unreadChanged: true, floorChanged: true, sideInitChanged: true });
    assert.deepEqual(seen, { 'h2::keep': 200 });
    assert.deepEqual(manualUnread, { 'h2::keep': 200 });
    assert.deepEqual(floor, { h2: 50 });
    assert.deepEqual(sideHostInit, { h2: true });
  });

  test('suppressesCompletionNotice covers aiDispatched, collab, and bot task while restoring on userTakenOver', () => {
    const ordinary = makeSession();
    assert.equal(isAiDispatchedSource(ordinary), false);
    assert.equal(suppressesCompletionNotice(ordinary), false);

    const ai = makeSession({ aiDispatched: true });
    assert.equal(isAiDispatchedSource(ai), true);
    assert.equal(suppressesCompletionNotice(ai), true);
    assert.equal(suppressesCompletionNotice({ ...ai, userTakenOver: true }), false);

    const legacyCollab = makeSession({
      collab: { runId: 'r1', taskId: 't1', attemptId: 'a1', attemptNo: 1, coordinatorPrincipalId: 'sess:p' },
    });
    assert.equal(isAiDispatchedSource(legacyCollab), true);
    assert.equal(suppressesCompletionNotice(legacyCollab), true);
    assert.equal(suppressesCompletionNotice({ ...legacyCollab, userTakenOver: true }), false);

    const botTask = makeSession({ bot: { botId: 'b1', botName: 'Bot', role: 'task', taskId: 'tk1' } });
    assert.equal(isAiDispatchedSource(botTask), true);
    assert.equal(suppressesCompletionNotice(botTask), true);
    assert.equal(suppressesCompletionNotice({ ...botTask, userTakenOver: true }), false);

    const botMain = makeSession({ bot: { botId: 'b1', botName: 'Bot', role: 'bot' } });
    assert.equal(isAiDispatchedSource(botMain), false);
    assert.equal(suppressesCompletionNotice(botMain), false);
  });

  test('isTurnUnseen and resolveMainStatus silence automatic unread for AI-dispatched turns while keeping manual unread and approvals', () => {
    const since = 1_700_000_000_000;
    const endedAt = since + 50_000;

    // Silent completion suppresses automatic unread for both main and side chats
    assert.equal(
      isTurnUnseen({ endedAt, since, isSideChat: false, sideHostInitialized: true, silentCompletion: true }),
      false,
    );
    assert.equal(
      isTurnUnseen({ endedAt, since, isSideChat: true, sideHostInitialized: true, silentCompletion: true }),
      false,
    );

    // Explicit manual unread overrides silentCompletion
    assert.equal(
      isTurnUnseen({
        endedAt,
        manualUnreadAt: endedAt,
        since,
        isSideChat: false,
        sideHostInitialized: true,
        silentCompletion: true,
      }),
      true,
    );

    // After takeover (silentCompletion: false), unread resumes
    assert.equal(
      isTurnUnseen({ endedAt, since, isSideChat: false, sideHostInitialized: true, silentCompletion: false }),
      true,
    );

    // resolveMainStatus returns none for silent idle turn, but preserves attn / attn-count for permissions
    const silentDone = makeSession({ aiDispatched: true, status: 'idle', turn: { endedAt } });
    assert.deepEqual(resolveMainStatus(silentDone, { unseen: false, active: false }), { kind: 'none' });
    assert.deepEqual(
      resolveMainStatus(makeSession({ aiDispatched: true, pendingPermissions: 1, status: 'waiting-permission' }), {
        unseen: false,
        active: false,
      }),
      { kind: 'attn-count', count: 1 },
    );
    assert.deepEqual(
      resolveMainStatus(makeSession({ aiDispatched: true, status: 'waiting-permission' }), {
        unseen: false,
        active: false,
      }),
      { kind: 'attn' },
    );
  });

  test('deriveFeedEvents skips done and limit for silent sessions while preserving permission, question, error, and rejected', () => {
    const base = makeSession({ id: 'ai-1', aiDispatched: true, cwd: '/repo/app', status: 'running', turn: { startedAt: 100 } });

    // Done is skipped for silent AI session
    assert.deepEqual(
      deriveFeedEvents(base, { ...base, status: 'idle', turn: { startedAt: 100, endedAt: 200, filesChanged: 2 } }),
      [],
    );

    // Rate-limit autoResume is skipped for silent AI session
    assert.deepEqual(
      deriveFeedEvents(base, { ...base, status: 'idle', autoResume: { at: 999 }, turn: { startedAt: 100, endedAt: 200 } }),
      [],
    );

    // Permission, question, error, and explicit user-rejected turn are preserved
    assert.deepEqual(
      deriveFeedEvents(base, {
        ...base,
        status: 'waiting-permission',
        pending: { requestId: 'r1', title: 'Run bash', detail: 'npm test' },
      }),
      [{ kind: 'permission', text: 'npm test' }],
    );
    assert.deepEqual(
      deriveFeedEvents(base, {
        ...base,
        status: 'waiting-permission',
        pending: { requestId: 'r2', title: 'Pick option', question: true, detail: 'Which target?' },
      }),
      [{ kind: 'question', text: 'Which target?' }],
    );
    assert.deepEqual(deriveFeedEvents(base, { ...base, status: 'error' }), [{ kind: 'error' }]);
    assert.deepEqual(
      deriveFeedEvents(base, {
        ...base,
        status: 'idle',
        turn: { startedAt: 100, endedAt: 200, rejected: '/repo/app/src/index.ts' },
      }),
      [{ kind: 'rejected', text: 'src/index.ts' }],
    );

    // Once userTakenOver is true, done and limit feed items resume normally
    const taken = { ...base, userTakenOver: true };
    assert.deepEqual(
      deriveFeedEvents(taken, { ...taken, status: 'idle', turn: { startedAt: 100, endedAt: 200, filesChanged: 3 } }),
      [{ kind: 'done', files: 3 }],
    );
    assert.deepEqual(
      deriveFeedEvents(taken, { ...taken, status: 'idle', autoResume: { at: 999 }, turn: { startedAt: 100, endedAt: 200 } }),
      [{ kind: 'limit', resumeAt: 999 }],
    );
  });
});
