import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  CATCH_UP_COOLDOWN_MS,
  MAX_TERM_BACKLOG_BYTES,
  STALE_CATCH_UP_RUNNING_MS,
  STALE_CATCH_UP_SETTLED_MS,
  SYNC_DELAY_KNOWN_BEHIND_MS,
  SYNC_DELAY_UNCERTAIN_MS,
  advanceContiguous,
  applyEventsToStream,
  applySnapshotToStream,
  buildSessionCacheSnapshot,
  createSessionCacheCoordinator,
  createSessionStream,
  createUnsubscribeQueue,
  drainTermBacklog,
  earliestLiveStartLocal,
  hydrateStreamFromCache,
  invalidateStaleLivePlaceholder,
  isStaleHistoryResponse,
  mergeCatchUpTimerSpec,
  nextStaleBackoff,
  pickEvictableSessions,
  planGapCatchUp,
  planStaleCatchUp,
  pushTermChunk,
  releaseInactiveStreamBuffers,
  resolveChatSyncState,
  resolveWaitingSince,
  serverTsToLocal,
  sessionCacheFingerprint,
  shouldApplySessionInfoSnapshot,
  shouldCancelCatchUpTimer,
  trimStreamToTail,
  updateHostClockSample,
} from '../src/sessionStream.ts';

const userEv = (seq, text, ts = seq * 1000) => ({
  kind: 'user_message',
  seq,
  ts,
  text,
});

const textEv = (seq, id, text, ts = seq * 1000) => ({
  kind: 'assistant_text',
  seq,
  ts,
  id,
  text,
});

describe('sessionStream', () => {
  test('#18 tracks contiguousSeq across gaps, authoritative catch-up, and clear', () => {
    const d = createSessionStream();
    d.loaded = true;

    let res = applyEventsToStream(d, [userEv(1, 'hello')], { authoritative: true, sinceSeq: 0, reset: true });
    assert.equal(res.changed, true);
    assert.equal(res.gapDetected, false);
    assert.equal(d.contiguousSeq, 1);
    assert.equal(d.maxSeq, 1);

    // Live gap: seq=3 arrives before seq=2 -> maxSeq advances, contiguousSeq stays pinned at 1
    res = applyEventsToStream(d, [textEv(3, 'm1', 'later')]);
    assert.equal(res.changed, true);
    assert.equal(res.gapDetected, true);
    assert.equal(d.maxSeq, 3);
    assert.equal(d.contiguousSeq, 1);

    // Authoritative catch-up fills missing seq=2 and advances contiguousSeq to 3
    res = applyEventsToStream(d, [userEv(2, 'middle'), textEv(3, 'm1', 'later')], {
      authoritative: true,
      sinceSeq: 1,
    });
    assert.equal(res.changed, true);
    assert.equal(res.gapDetected, false);
    assert.equal(d.contiguousSeq, 3);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [1, 2, 3],
    );

    // Next live event seq=4 advances contiguousSeq without triggering gap catch-up
    res = applyEventsToStream(d, [userEv(4, 'next')]);
    assert.equal(res.gapDetected, false);
    assert.equal(d.contiguousSeq, 4);

    // Clear event jumps clearSeq & contiguousSeq forward
    let clearedCalled = false;
    res = applyEventsToStream(d, [{ kind: 'cleared', seq: 10, ts: 10000 }], {
      onClear: () => {
        clearedCalled = true;
      },
    });
    assert.equal(clearedCalled, true);
    assert.equal(d.clearSeq, 10);
    assert.equal(d.contiguousSeq, 10);
    assert.equal(d.maxSeq, 10);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [],
    );
  });

  test('#18 advanceContiguous walks consecutive seqs', () => {
    const d = createSessionStream();
    d.seqs = new Set([1, 2, 3, 5]);
    advanceContiguous(d);
    assert.equal(d.contiguousSeq, 3);
  });

  test('#20 drops pre-clear events and flags stale pagination responses', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.hasMore = true;
    applyEventsToStream(d, [userEv(1, 'before'), userEv(2, 'before2')], { authoritative: true, sinceSeq: 0, reset: true });

    const clearBefore = d.clearSeq;
    const epochBefore = d.resetEpoch;

    // Concurrent /clear arrives while loadOlder is in flight
    applyEventsToStream(d, [{ kind: 'cleared', seq: 5, ts: 5000 }]);
    assert.equal(isStaleHistoryResponse(d, clearBefore, epochBefore), true);

    // Stale event with seq <= clearSeq is ignored even if passed to applyEventsToStream
    const late = applyEventsToStream(d, [userEv(2, 'zombie')]);
    assert.equal(late.changed, false);
    assert.equal(d.events.length, 0);
    assert.equal(d.userMessages.length, 0);

    // Post-clear events arrive cleanly
    const post = applyEventsToStream(d, [userEv(6, 'fresh')]);
    assert.equal(post.changed, true);
    assert.equal(d.events.length, 1);
    assert.equal(d.events[0].seq, 6);
    assert.equal(d.userMessages.length, 1);
    assert.equal(d.userMessages[0].text, 'fresh');
  });

  test('#27 drops non-reset term output when loaded without term and caps backlog at 2 MiB', () => {
    const d = createSessionStream();
    d.loaded = true;
    pushTermChunk(d, new Uint8Array([1, 2, 3]), false);
    assert.equal(d.termBacklog.length, 0);
    assert.equal(d.termBacklogBytes, 0);

    // Unloaded buffered output and reset snapshots are bounded at 2 MiB
    d.loaded = false;
    const half = Math.floor(MAX_TERM_BACKLOG_BYTES / 2) + 128;
    const c1 = new Uint8Array(half).fill(0x41);
    const c2 = new Uint8Array(half).fill(0x42);
    pushTermChunk(d, c1, true);
    pushTermChunk(d, c2, false);
    assert.equal(d.termBacklog.length, 1);
    assert.equal(d.termBacklogBytes, half);
    assert.equal(d.termBacklog[0][0], 0x42);

    // Single chunk larger than 2 MiB keeps trailing 2 MiB
    const huge = new Uint8Array(MAX_TERM_BACKLOG_BYTES + 10);
    huge[10] = 0x7a;
    pushTermChunk(d, huge, true);
    assert.equal(d.termBacklogBytes, MAX_TERM_BACKLOG_BYTES);
    assert.equal(d.termBacklog[0][0], 0x7a);

    const drained = drainTermBacklog(d);
    assert.equal(drained.length, 1);
    assert.equal(d.termBacklog.length, 0);
    assert.equal(d.termBacklogBytes, 0);
  });

  test('#28 handles streaming deltas without sorting or mutating events', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(d, [userEv(1, 'hi')], { authoritative: true, sinceSeq: 0, reset: true });
    const eventsRef = d.events;
    // Spy via non-monotonic placeholder only to ensure delta fast-path skips .sort()
    const res = applyEventsToStream(d, [
      { kind: 'thinking_delta', seq: 0, ts: 0, id: 't1', delta: 'think ' },
      { kind: 'assistant_delta', seq: 0, ts: 0, id: 'a1', delta: 'hel' },
      { kind: 'assistant_delta', seq: 0, ts: 0, id: 'a1', delta: 'lo' },
    ]);
    assert.equal(res.changed, true);
    assert.equal(res.diffChanged, false);
    assert.equal(res.gapDetected, false);
    assert.equal(d.events, eventsRef);
    assert.equal(d.events.length, 1);
    assert.equal(d.liveThinking.get('t1'), 'think ');
    assert.equal(d.live.get('a1'), 'hello');
    assert.equal(d.maxSeq, 1);

    // Final assistant_text clears matching live & liveThinking buffers
    applyEventsToStream(d, [textEv(2, 'a1:0', 'hello')]);
    assert.equal(d.live.size, 0);
    assert.equal(d.liveThinking.size, 0);
    assert.equal(d.maxSeq, 2);
    assert.equal(d.contiguousSeq, 2);
  });

  test('preserves trailing live events and deltas received while initial subscribe snapshot is in flight', () => {
    const d = createSessionStream();
    assert.equal(d.loaded, false);

    // Live events arrive before the initial subscribe response resolves:
    // seq 2 duplicates the snapshot tail, seq 3 is the final turn_end, and a live delta started after.
    applyEventsToStream(d, [
      textEv(2, 'a1:0', 'done'),
      { kind: 'turn_end', seq: 3, ts: 3000 },
      { kind: 'assistant_delta', seq: 0, ts: 0, id: 'a2', delta: 'streaming' },
    ]);

    const res = applySnapshotToStream(
      d,
      [userEv(1, 'prompt'), textEv(2, 'a1:0', 'done')],
      { sinceSeq: 0, reset: true, authoritative: true, clearHistoryBeforeApply: true },
    );
    assert.equal(res.changed, true);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [1, 2, 3],
    );
    assert.equal(d.contiguousSeq, 3);
    assert.equal(d.maxSeq, 3);
    assert.equal(d.live.get('a2'), 'streaming');

    // In-flight deltas already settled by a final assistant_text in the snapshot must not be restored,
    // while newer in-flight deltas from an unfinished turn remain intact.
    const partial = createSessionStream();
    applyEventsToStream(partial, [
      { kind: 'assistant_delta', seq: 0, ts: 0, id: 'a1', delta: 'done' },
      { kind: 'assistant_delta', seq: 0, ts: 0, id: 'a2', delta: 'still-live' },
    ]);
    applySnapshotToStream(
      partial,
      [userEv(1, 'prompt'), textEv(2, 'a1:0', 'done')],
      { sinceSeq: 0, reset: true, authoritative: true, clearHistoryBeforeApply: true },
    );
    assert.equal(partial.live.has('a1'), false);
    assert.equal(partial.live.get('a2'), 'still-live');

    // If a gap occurred between snapshot tail (seq 1) and trailing live event (seq 3), contiguousSeq stops at 1.
    const gapped = createSessionStream();
    applyEventsToStream(gapped, [{ kind: 'turn_end', seq: 3, ts: 3000 }]);
    applySnapshotToStream(gapped, [userEv(1, 'prompt')], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
    });
    assert.deepEqual(
      gapped.events.map((e) => e.seq),
      [1, 3],
    );
    assert.equal(gapped.contiguousSeq, 1);
    assert.equal(gapped.maxSeq, 3);

    // On loaded streams receiving a reset snapshot, trailing live events beyond the snapshot are kept too.
    const loaded = createSessionStream();
    loaded.loaded = true;
    applyEventsToStream(loaded, [userEv(1, 'old')], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(loaded, [textEv(21, 'a2:0', 'latest')]);
    applySnapshotToStream(loaded, [userEv(15, 'tail-start'), textEv(20, 'a1:0', 'mid')], {
      sinceSeq: 1,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
    });
    assert.deepEqual(
      loaded.events.map((e) => e.seq),
      [15, 20, 21],
    );
    assert.equal(loaded.contiguousSeq, 21);
  });

  test('trimStreamToTail caps inactive events while preserving watermarks and userMessages', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(
      d,
      [userEv(1, 'p1'), textEv(2, 'a1', 'r1'), userEv(3, 'p2'), textEv(4, 'a2', 'r2'), textEv(5, 'a3', 'r3')],
      { authoritative: true, sinceSeq: 0, reset: true },
    );
    assert.equal(d.hasMore, false);
    assert.equal(trimStreamToTail(d, 5), false);
    assert.equal(trimStreamToTail(d, 2), true);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [4, 5],
    );
    assert.equal(d.seqs.has(1), false);
    assert.equal(d.seqs.has(3), false);
    assert.equal(d.seqs.has(4), true);
    assert.equal(d.seqs.has(5), true);
    assert.equal(d.hasMore, true);
    assert.equal(d.maxSeq, 5);
    assert.equal(d.contiguousSeq, 5);
    assert.equal(d.userMessages.length, 2);

    // Next live event advances contiguousSeq cleanly without triggering false gaps
    const next = applyEventsToStream(d, [userEv(6, 'p3')]);
    assert.equal(next.gapDetected, false);
    assert.equal(d.contiguousSeq, 6);
  });

  test('pickEvictableSessions evicts oldest inactive keys beyond cap while skipping active keys', () => {
    const keys = ['h1::s1', 'h1::s2', 'h1::s3', 'h1::s4', 'h1::s5'];
    const active = new Set(['h1::s1', 'h1::s4']);
    assert.deepEqual(
      pickEvictableSessions(keys, (k) => active.has(k), 1),
      ['h1::s2', 'h1::s3'],
    );
    assert.deepEqual(
      pickEvictableSessions(keys, (k) => active.has(k), 3),
      [],
    );
  });

  test('releaseInactiveStreamBuffers clears live streaming maps, term backlog, and trims excess events', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.subscribed = true;
    applyEventsToStream(
      d,
      [userEv(1, 'p1'), textEv(2, 'a1', 'r1'), userEv(3, 'p2'), textEv(4, 'a2', 'r2')],
      { authoritative: true, sinceSeq: 0, reset: true },
    );
    applyEventsToStream(d, [
      { kind: 'assistant_delta', seq: 0, ts: 0, id: 'm3', delta: 'half-written' },
      { kind: 'thinking_delta', seq: 0, ts: 0, id: 't3', delta: 'half-thought' },
    ]);
    pushTermChunk(d, new Uint8Array([1, 2, 3]), true);

    const res = releaseInactiveStreamBuffers(d, 2);
    assert.equal(res.wasSubscribed, true);
    assert.equal(res.changed, true);
    assert.equal(d.subscribed, false);
    assert.equal(d.live.size, 0);
    assert.equal(d.liveThinking.size, 0);
    assert.equal(d.termBacklog.length, 0);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [3, 4],
    );
    assert.equal(d.maxSeq, 4);
    assert.equal(d.contiguousSeq, 4);
  });

  test('createUnsubscribeQueue retains offline/failed unsubscribes, rate-limits orphans, and cancels on resubscribe', () => {
    const q = createUnsubscribeQueue(5000);

    // Offline unsubscribe stays queued for reconnect flush
    const off = q.requestUnsubscribe('h1', 's1', false, 1000);
    assert.equal(off.send, false);
    assert.deepEqual(q.pendingForHost('h1'), ['s1']);

    // Reconnect flushes pending and deduplicates concurrent in-flight calls
    const sent = q.requestUnsubscribe('h1', 's1', true, 2000);
    assert.equal(sent.send, true);
    const dup = q.requestUnsubscribe('h1', 's1', true, 2050);
    assert.equal(dup.send, false);

    // RPC failure keeps sid pending so next reconnect/catchUpHost retries
    q.completeUnsubscribe('h1', 's1', sent.op, false, false);
    assert.deepEqual(q.pendingForHost('h1'), ['s1']);

    // Retry succeeds and clears pending
    const retry = q.requestUnsubscribe('h1', 's1', true, 3000);
    assert.equal(retry.send, true);
    q.completeUnsubscribe('h1', 's1', retry.op, true, false);
    assert.deepEqual(q.pendingForHost('h1'), []);

    // Orphan events within cooldown are dropped without spamming RPC, then retried after cooldown
    const orphan1 = q.requestOrphanUnsubscribe('h1', 's1', true, 4000);
    assert.equal(orphan1.send, false);
    const orphan2 = q.requestOrphanUnsubscribe('h1', 's1', true, 8500);
    assert.equal(orphan2.send, true);
    q.completeUnsubscribe('h1', 's1', orphan2.op, true, false);

    // Resubscribing while an unsubscribe is in flight clears pending and ignores the stale completion
    const unsubInFlight = q.requestUnsubscribe('h1', 's2', true, 9000);
    assert.equal(unsubInFlight.send, true);
    const subOp = q.beginSubscribe('h1', 's2');
    assert.deepEqual(q.pendingForHost('h1'), []);
    q.completeUnsubscribe('h1', 's2', unsubInFlight.op, false, true);
    assert.deepEqual(q.pendingForHost('h1'), []);
    q.finishSubscribe('h1', 's2', subOp);

    // clearHost drops all host state
    q.requestUnsubscribe('h2', 's9', false, 10000);
    assert.deepEqual(q.pendingForHost('h2'), ['s9']);
    q.clearHost('h2');
    assert.deepEqual(q.pendingForHost('h2'), []);
  });

  test('planStaleCatchUp keeps normal FIFO updates zero-cost, debounces active lag, and backs off on stuck lastSeq', () => {
    // Inactive / unloaded / loading / already catching streams never schedule catch-up
    assert.deepEqual(
      planStaleCatchUp({
        active: false,
        loaded: true,
        loading: false,
        catching: false,
        contiguousSeq: 10,
        infoLastSeq: 20,
        infoStatus: 'idle',
        now: 10_000,
        lastCatchAt: 0,
      }),
      { action: 'none' },
    );
    assert.deepEqual(
      planStaleCatchUp({
        active: true,
        loaded: false,
        loading: false,
        catching: false,
        contiguousSeq: 0,
        infoLastSeq: 20,
        infoStatus: 'idle',
        now: 10_000,
        lastCatchAt: 0,
      }),
      { action: 'none' },
    );

    // Normal FIFO path: contiguousSeq already >= infoLastSeq -> O(1) cancel without scheduling
    assert.deepEqual(
      planStaleCatchUp({
        active: true,
        loaded: true,
        loading: false,
        catching: false,
        contiguousSeq: 335,
        infoLastSeq: 335,
        infoStatus: 'idle',
        now: 10_000,
        lastCatchAt: 0,
      }),
      { action: 'cancel' },
    );

    // Active lagging session: shorter debounce when settled (idle/exited/error), longer while running
    assert.deepEqual(
      planStaleCatchUp({
        active: true,
        loaded: true,
        loading: false,
        catching: false,
        contiguousSeq: 271,
        infoLastSeq: 335,
        infoStatus: 'idle',
        now: 10_000,
        lastCatchAt: 0,
      }),
      { action: 'schedule', delayMs: STALE_CATCH_UP_SETTLED_MS, targetSeq: 335 },
    );
    assert.deepEqual(
      planStaleCatchUp({
        active: true,
        loaded: true,
        loading: false,
        catching: false,
        contiguousSeq: 271,
        infoLastSeq: 300,
        infoStatus: 'running',
        now: 10_000,
        lastCatchAt: 0,
      }),
      { action: 'schedule', delayMs: STALE_CATCH_UP_RUNNING_MS, targetSeq: 300 },
    );

    // Respects cooldown remainder when a recent catch-up just ran
    assert.deepEqual(
      planStaleCatchUp({
        active: true,
        loaded: true,
        loading: false,
        catching: false,
        contiguousSeq: 271,
        infoLastSeq: 335,
        infoStatus: 'idle',
        now: 12_000,
        lastCatchAt: 10_000,
      }),
      { action: 'schedule', delayMs: CATCH_UP_COOLDOWN_MS - 2_000, targetSeq: 335 },
    );

    // Anti-loop backoff: zero-progress catch-up blocks repeat retries for the same targetSeq
    const bo = nextStaleBackoff(271, 271, 335);
    assert.deepEqual(bo, { targetSeq: 335, contiguousSeq: 271 });
    assert.deepEqual(
      planStaleCatchUp({
        active: true,
        loaded: true,
        loading: false,
        catching: false,
        contiguousSeq: 271,
        infoLastSeq: 335,
        infoStatus: 'idle',
        now: 20_000,
        lastCatchAt: 10_000,
        backoff: bo,
      }),
      { action: 'none' },
    );

    // New higher infoLastSeq or forward progress breaks backoff cleanly
    assert.deepEqual(
      planStaleCatchUp({
        active: true,
        loaded: true,
        loading: false,
        catching: false,
        contiguousSeq: 271,
        infoLastSeq: 336,
        infoStatus: 'idle',
        now: 20_000,
        lastCatchAt: 10_000,
        backoff: bo,
      }),
      { action: 'schedule', delayMs: STALE_CATCH_UP_SETTLED_MS, targetSeq: 336 },
    );
    assert.equal(nextStaleBackoff(271, 300, 335), undefined);
    assert.equal(nextStaleBackoff(271, 335, 335), undefined);
  });

  test('planGapCatchUp fires immediately after cooldown and schedules a trailing delay inside cooldown', () => {
    assert.deepEqual(
      planGapCatchUp({ gapDetected: false, active: true, now: 10_000, lastCatchAt: 0 }),
      { action: 'none' },
    );
    assert.deepEqual(
      planGapCatchUp({ gapDetected: true, active: false, now: 10_000, lastCatchAt: 0 }),
      { action: 'none' },
    );
    assert.deepEqual(
      planGapCatchUp({ gapDetected: true, active: true, now: 10_000, lastCatchAt: 0 }),
      { action: 'now' },
    );
    assert.deepEqual(
      planGapCatchUp({ gapDetected: true, active: true, now: 12_000, lastCatchAt: 10_000 }),
      { action: 'delay', delayMs: CATCH_UP_COOLDOWN_MS - 2_000 },
    );
    assert.deepEqual(
      planGapCatchUp({ gapDetected: true, active: true, now: 15_000, lastCatchAt: 10_000 }),
      { action: 'now' },
    );
  });

  test('mergeCatchUpTimerSpec and shouldCancelCatchUpTimer keep merged stale/gap targets intact across reschedules', () => {
    // Keeping an earlier stale deadline while merging a later gap preserves higher targetSeq and upgrades kind to gap
    const keepEarlier = mergeCatchUpTimerSpec(
      { fireAt: 1_300, targetSeq: 335, kind: 'stale' },
      { fireAt: 5_000, targetSeq: 275, kind: 'gap' },
    );
    assert.deepEqual(keepEarlier, {
      reschedule: false,
      next: { fireAt: 1_300, targetSeq: 335, kind: 'gap' },
    });

    // Rescheduling to an earlier deadline inherits both max targetSeq and gap kind from existing entry
    const earlierStale = mergeCatchUpTimerSpec(
      { fireAt: 5_000, targetSeq: 275, kind: 'gap' },
      { fireAt: 1_300, targetSeq: 335, kind: 'stale' },
    );
    assert.deepEqual(earlierStale, {
      reschedule: true,
      next: { fireAt: 1_300, targetSeq: 335, kind: 'gap' },
    });
    const earlierGap = mergeCatchUpTimerSpec(
      { fireAt: 5_000, targetSeq: 335, kind: 'stale' },
      { fireAt: 1_300, targetSeq: 275, kind: 'gap' },
    );
    assert.deepEqual(earlierGap, {
      reschedule: true,
      next: { fireAt: 1_300, targetSeq: 335, kind: 'gap' },
    });

    // Closing the local gap at seq 275 must NOT cancel a merged timer targeting info.lastSeq=335
    assert.equal(shouldCancelCatchUpTimer(earlierGap.next, 275, 275), false);
    // Still open local gap beyond targetSeq must NOT cancel either
    assert.equal(shouldCancelCatchUpTimer(earlierGap.next, 335, 337), false);
    // Only cancels once both local gap is closed AND targetSeq is reached
    assert.equal(shouldCancelCatchUpTimer(earlierGap.next, 335, 335), true);
  });

  test('shouldApplySessionInfoSnapshot rejects older snapshot lastSeq without blocking equal or newer info', () => {
    assert.equal(shouldApplySessionInfoSnapshot(undefined, 10), true);
    assert.equal(shouldApplySessionInfoSnapshot(271, 271), true);
    assert.equal(shouldApplySessionInfoSnapshot(271, 335), true);
    assert.equal(shouldApplySessionInfoSnapshot(335, 271), false);
  });

  test('buildSessionCacheSnapshot trims contiguous tail and strips post-gap or pre-clear events', () => {
    const d = createSessionStream();
    assert.equal(buildSessionCacheSnapshot('ssh-1', 's1', d, 3), null);

    d.loaded = true;
    applyEventsToStream(
      d,
      [userEv(1, 'p1'), textEv(2, 'a1', 'r1'), userEv(3, 'p2'), textEv(4, 'a2', 'r2'), textEv(6, 'a3', 'after-gap')],
      { authoritative: false },
    );
    // contiguousSeq stopped at 4 because seq 5 is missing
    assert.equal(d.contiguousSeq, 4);
    assert.equal(d.maxSeq, 6);

    const snap = buildSessionCacheSnapshot('ssh-1', 's1', d, 3);
    assert.ok(snap);
    assert.deepEqual(
      snap.events.map((e) => e.seq),
      [2, 3, 4],
    );
    assert.equal(snap.contiguousSeq, 4);
    assert.equal(snap.hasMore, true);
    assert.deepEqual(
      snap.userMessages.map((m) => m.seq),
      [1, 3],
    );
  });

  test('hydrateStreamFromCache restores unloaded stream, matches fingerprint, and rejects stale/ahead snapshots', () => {
    const src = createSessionStream();
    src.loaded = true;
    src.userMessagesLoaded = true;
    applyEventsToStream(src, [userEv(1, 'hello'), textEv(2, 'a1', 'world')], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    const snap = buildSessionCacheSnapshot('ssh-1', 's1', src, 400);
    assert.ok(snap);

    // Reject if daemon reports older lastSeq than cached contiguousSeq
    const rejected = createSessionStream();
    assert.equal(hydrateStreamFromCache(rejected, snap, 1), false);
    assert.equal(rejected.loaded, false);

    // Hydrate into a fresh stream
    const dst = createSessionStream();
    assert.equal(hydrateStreamFromCache(dst, snap, 5), true);
    assert.equal(dst.loaded, true);
    assert.equal(dst.subscribed, false);
    assert.equal(dst.contiguousSeq, 2);
    assert.equal(dst.maxSeq, 2);
    assert.deepEqual(
      dst.events.map((e) => e.seq),
      [1, 2],
    );
    assert.equal(dst.userMessagesLoaded, true);
    assert.equal(dst.userMessages.length, 1);
    assert.equal(sessionCacheFingerprint(dst, 400), sessionCacheFingerprint(src, 400));

    // Must not overwrite an already-loaded stream
    assert.equal(hydrateStreamFromCache(dst, snap, 5), false);

    // When !hasMore && !userMessagesLoaded (e.g. backend dropped user_messages under 20% cap),
    // hydrateStreamFromCache derives userMessages from events and marks userMessagesLoaded = true.
    const derivedDst = createSessionStream();
    assert.equal(
      hydrateStreamFromCache(
        derivedDst,
        { ...snap, hasMore: false, userMessages: [], userMessagesLoaded: false },
        5,
      ),
      true,
    );
    assert.equal(derivedDst.userMessagesLoaded, true);
    assert.deepEqual(
      derivedDst.userMessages.map((m) => m.seq),
      [1],
    );

    // When hasMore && !userMessagesLoaded, keep userMessagesLoaded = false so SessionView fetches full index.
    const pagedDst = createSessionStream();
    assert.equal(
      hydrateStreamFromCache(
        pagedDst,
        { ...snap, hasMore: true, userMessages: [], userMessagesLoaded: false },
        5,
      ),
      true,
    );
    assert.equal(pagedDst.userMessagesLoaded, false);
  });

  test('createSessionCacheCoordinator serializes in-flight puts before deletes/clears and drops superseded queued puts', async () => {
    const coord = createSessionCacheCoordinator();
    const order = [];

    let releaseFirstPut;
    const firstPutStarted = new Promise((resolve) => {
      void coord.enqueuePut('ssh-1', 's1', async () => {
        order.push('put1:start');
        resolve();
        await new Promise((r) => {
          releaseFirstPut = r;
        });
        order.push('put1:end');
      });
    });
    await firstPutStarted;

    // Queue a second put while put1 is in flight, then enqueue a delete -> put2 must be skipped, delete runs after put1.
    const put2 = coord.enqueuePut('ssh-1', 's1', async () => {
      order.push('put2');
    });
    const del = coord.enqueueDeleteSession('ssh-1', 's1', async () => {
      order.push('delete:s1');
    });

    releaseFirstPut();
    await Promise.all([put2, del]);
    assert.deepEqual(order, ['put1:start', 'put1:end', 'delete:s1']);

    // Clear must wait for in-flight puts across hosts and drop queued puts
    order.length = 0;
    let releaseHostPut;
    const hostPutStarted = new Promise((resolve) => {
      void coord.enqueuePut('ssh-2', 's2', async () => {
        order.push('putA:start');
        resolve();
        await new Promise((r) => {
          releaseHostPut = r;
        });
        order.push('putA:end');
      });
    });
    await hostPutStarted;

    const queuedPut = coord.enqueuePut('ssh-2', 's2', async () => {
      order.push('putB');
    });
    const cleared = coord.enqueueClear(async () => {
      order.push('clear');
      return 'done';
    });
    releaseHostPut();
    const res = await cleared;
    await queuedPut;
    assert.equal(res, 'done');
    assert.deepEqual(order, ['putA:start', 'putA:end', 'clear']);
  });

  test('resolveChatSyncState handles connecting, behind/uncertain syncing, offline silence, static read-only views, and error recovery', () => {
    // Static/read-only ChatView callers (SubagentTab, HistoryView) pass no stream lifecycle props and must never spin
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        infoLastSeq: 42,
        hasVisibleContent: true,
      }),
      { phase: 'none', delayMs: 0 },
    );

    // Disconnected or error host never spins even if stale or syncError is set
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'disconnected',
        loaded: true,
        syncing: true,
        syncError: 'timeout',
        contiguousSeq: 10,
        infoLastSeq: 25,
        hasVisibleContent: true,
      }),
      { phase: 'none', delayMs: 0 },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'error',
        loaded: false,
        loading: true,
        infoLastSeq: 25,
        hasVisibleContent: false,
      }),
      { phase: 'none', delayMs: 0 },
    );

    // Connecting host with cached messages: known-behind uses 120ms, uncertain uses 200ms
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connecting',
        loaded: true,
        contiguousSeq: 10,
        infoLastSeq: 30,
        hasVisibleContent: true,
      }),
      { phase: 'connecting', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connecting',
        loaded: true,
        contiguousSeq: 10,
        infoLastSeq: 10,
        hasVisibleContent: true,
      }),
      { phase: 'connecting', delayMs: SYNC_DELAY_UNCERTAIN_MS },
    );
    // Connecting host on truly empty brand-new session stays quiet
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connecting',
        loaded: false,
        contiguousSeq: 0,
        infoLastSeq: 0,
        hasVisibleContent: false,
      }),
      { phase: 'none', delayMs: 0 },
    );

    // Cold empty load shows immediately (0ms), while disk hydration delays 120ms to avoid local flash
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: false,
        loading: true,
        hasVisibleContent: false,
      }),
      { phase: 'syncing', delayMs: 0 },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: false,
        hydrating: true,
        hasVisibleContent: false,
      }),
      { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );

    // Cached session with in-flight catchUp: 120ms when known behind, 200ms when lag is uncertain (wakeup/resub)
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        syncing: true,
        contiguousSeq: 40,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        syncing: true,
        contiguousSeq: 40,
        infoLastSeq: 40,
        hasVisibleContent: true,
      }),
      { phase: 'syncing', delayMs: SYNC_DELAY_UNCERTAIN_MS },
    );

    // Large-gap full reload while cached messages remain visible uses 120ms
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        loading: true,
        contiguousSeq: 40,
        infoLastSeq: 600,
        hasVisibleContent: true,
      }),
      { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );

    // Bridges mount-effect frame before catchUp/loadSession begins when known behind or unloaded non-empty
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        subscribed: false,
        contiguousSeq: 40,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: false,
        subscribed: false,
        contiguousSeq: 0,
        infoLastSeq: 12,
        hasVisibleContent: false,
      }),
      { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );

    // Subscribed and caught up stays quiet
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        subscribed: true,
        contiguousSeq: 95,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'none', delayMs: 0 },
    );

    // Paging back for older history shows 'loading_older' (120ms over visible messages, 0ms when empty after rewind)
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        subscribed: true,
        loadingOlder: true,
        contiguousSeq: 95,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'loading_older', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        subscribed: true,
        loadingOlder: true,
        contiguousSeq: 95,
        infoLastSeq: 95,
        hasVisibleContent: false,
      }),
      { phase: 'loading_older', delayMs: 0 },
    );
    // Disconnected or error host stays silent even if loadingOlder is set; connecting takes priority
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'disconnected',
        loaded: true,
        loadingOlder: true,
        hasVisibleContent: true,
      }),
      { phase: 'none', delayMs: 0 },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connecting',
        loaded: true,
        loadingOlder: true,
        contiguousSeq: 95,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'connecting', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );
    // Active initial/catch-up sync takes precedence over loadingOlder, while loadingOlder overrides stale syncError while in flight
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        syncing: true,
        loadingOlder: true,
        contiguousSeq: 40,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        subscribed: false,
        hasMore: true,
        loadingOlder: true,
        syncError: 'RPC timeout',
        contiguousSeq: 40,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'loading_older', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS },
    );
    // Stale loadingOlder with hasMore=false (e.g. right after /clear or reset reload) never triggers loading pill
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        subscribed: true,
        hasMore: false,
        loadingOlder: true,
        contiguousSeq: 95,
        infoLastSeq: 95,
        hasVisibleContent: false,
      }),
      { phase: 'none', delayMs: 0 },
    );
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: true,
        subscribed: true,
        hasMore: false,
        loadingOlder: true,
        contiguousSeq: 95,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'none', delayMs: 0 },
    );

    // Sync error shows immediately (0ms) when still behind or unsubscribed, and clears on authoritative snapshot / clear / inactive release
    assert.deepEqual(
      resolveChatSyncState({
        hostStatus: 'connected',
        loaded: false,
        subscribed: false,
        syncError: 'RPC timeout',
        contiguousSeq: 40,
        infoLastSeq: 95,
        hasVisibleContent: true,
      }),
      { phase: 'error', delayMs: 0, error: 'RPC timeout' },
    );

    const stream = createSessionStream();
    stream.loaded = true;
    stream.syncError = 'RPC timeout';
    applySnapshotToStream(stream, [userEv(1, 'hi')], { sinceSeq: 0, reset: true, authoritative: true });
    assert.equal(stream.syncError, null);

    stream.syncError = 'transient';
    applyEventsToStream(stream, [{ kind: 'cleared', seq: 2, ts: 2000 }]);
    assert.equal(stream.syncError, null);

    stream.syncError = 'stale err';
    const rel = releaseInactiveStreamBuffers(stream, 400);
    assert.equal(stream.syncError, null);
    assert.equal(rel.changed, true);
  });

  test('restores daemon live streaming snapshot on switch-back and deduplicates concurrent deltas by deltaSeq', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.subscribed = true;
    applyEventsToStream(d, [userEv(234, 'render spec', 100_000)], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });

    // User saw initial thinking, then switched away (>5s): same-step running session keeps placeholder
    applyEventsToStream(d, [
      { kind: 'thinking_delta', seq: 0, ts: 101_000, id: 's-28', delta: 'Part 1. ', deltaSeq: 1 },
    ]);
    const rel = releaseInactiveStreamBuffers(d, 400, { preserveLiveForRunning: true });
    assert.equal(rel.wasSubscribed, true);
    assert.equal(d.subscribed, false);
    assert.equal(d.liveThinking.get('s-28'), 'Part 1. ');
    assert.equal(d.livePlaceholderSeq, 234);

    // User switches back; catchUp starts (syncing = true) and concurrent live deltas arrive before RPC resolves:
    // deltaSeq=2 overlaps with the daemon snapshot, deltaSeq=3 is strictly newer than the snapshot.
    d.syncing = true;
    applyEventsToStream(d, [
      { kind: 'thinking_delta', seq: 0, ts: 102_000, id: 's-28', delta: 'Part 2. ', deltaSeq: 2 },
      { kind: 'thinking_delta', seq: 0, ts: 103_000, id: 's-28', delta: 'Part 3.', deltaSeq: 3 },
    ]);

    // Subscribe response returns snapshot up to deltaSeq=2 (with truncated=true) and empty new persisted events
    const res = applySnapshotToStream(d, [], {
      authoritative: true,
      sinceSeq: 234,
      reset: false,
      live: {
        thinking: [
          {
            id: 's-28',
            text: 'Part 1. Part 2. ',
            seq: 2,
            afterSeq: 234,
            startedAt: 101_000,
            truncated: true,
          },
        ],
      },
      infoStatus: 'running',
    });
    d.syncing = false;
    d.subscribed = true;

    assert.equal(res.changed, true);
    assert.equal(d.livePlaceholderSeq, null);
    assert.equal(d.liveThinking.get('s-28'), 'Part 1. Part 2. Part 3.');
    assert.equal(d.liveThinkingMeta.get('s-28')?.seq, 3);
    assert.equal(d.liveThinkingMeta.get('s-28')?.startedAt, 101_000);
    assert.equal(d.liveThinkingMeta.get('s-28')?.truncated, true);

    // A duplicate re-delivery of deltaSeq=3 is ignored; deltaSeq=4 appends cleanly
    const dup = applyEventsToStream(d, [
      { kind: 'thinking_delta', seq: 0, ts: 103_000, id: 's-28', delta: 'Part 3.', deltaSeq: 3 },
    ]);
    assert.equal(dup.changed, false);
    applyEventsToStream(d, [
      { kind: 'thinking_delta', seq: 0, ts: 104_000, id: 's-28', delta: ' Part 4.', deltaSeq: 4 },
    ]);
    assert.equal(d.liveThinking.get('s-28'), 'Part 1. Part 2. Part 3. Part 4.');
  });

  test('causally supersedes live snapshot segments using afterSeq and trailing persisted events', () => {
    const d = createSessionStream();
    d.loading = true;

    // While cold loadSession is in flight, seq=11 (tool_call) and a newer thinking segment s-29 arrive live
    applyEventsToStream(d, [
      { kind: 'thinking_delta', seq: 0, ts: 2000, id: 's-28', delta: 'stale', deltaSeq: 5 },
      { kind: 'tool_call', seq: 11, ts: 2100, id: 'tc1', name: 'read_file', title: 'Read' },
      { kind: 'thinking_delta', seq: 0, ts: 2200, id: 's-29', delta: 'fresh ', deltaSeq: 1 },
    ]);

    // Subscribe response returns persisted events 1..10 and live snapshot containing stale s-28 (afterSeq=10)
    // plus newer s-29 (afterSeq=11)
    applySnapshotToStream(d, [userEv(10, 'go', 1000)], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
      clearHistoryBeforeApply: true,
      live: {
        thinking: [
          { id: 's-28', text: 'stale', seq: 5, afterSeq: 10, startedAt: 1500 },
          { id: 's-29', text: 'fresh ', seq: 1, afterSeq: 11, startedAt: 2200 },
        ],
      },
      infoStatus: 'running',
    });

    // seq=11 tool_call supersedes s-28 (11 > 10) but preserves s-29 (11 <= 11) without duplication
    assert.equal(d.liveThinking.has('s-28'), false);
    assert.equal(d.liveThinking.get('s-29'), 'fresh ');

    // A trailing turn_end supersedes everything
    const d2 = createSessionStream();
    d2.loading = true;
    applyEventsToStream(d2, [
      { kind: 'assistant_delta', seq: 0, ts: 3000, id: 'a1', delta: 'half', deltaSeq: 1 },
      { kind: 'turn_end', seq: 12, ts: 3100, stopReason: 'end_turn' },
    ]);
    applySnapshotToStream(d2, [userEv(10, 'hi', 1000)], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
      clearHistoryBeforeApply: true,
      live: {
        text: [{ id: 'a1', text: 'half', seq: 1, afterSeq: 10, startedAt: 3000 }],
      },
      infoStatus: 'running',
    });
    assert.equal(d2.live.size, 0);
  });

  test('invalidates stale inactive live placeholder and degrades cleanly on legacy daemons', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.subscribed = true;
    applyEventsToStream(d, [userEv(5, 'run', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d, [{ kind: 'thinking_delta', seq: 0, ts: 1100, id: 't1', delta: 'thinking...' }]);

    releaseInactiveStreamBuffers(d, 400, { preserveLiveForRunning: true });
    assert.equal(d.livePlaceholderSeq, 5);
    assert.equal(d.liveThinking.get('t1'), 'thinking...');

    // Same running step keeps placeholder
    assert.equal(invalidateStaleLivePlaceholder(d, { status: 'running', lastSeq: 5 }), false);
    assert.equal(d.liveThinking.get('t1'), 'thinking...');

    // Advancing lastSeq immediately clears placeholder
    assert.equal(invalidateStaleLivePlaceholder(d, { status: 'running', lastSeq: 6 }), true);
    assert.equal(d.liveThinking.size, 0);
    assert.equal(d.livePlaceholderSeq, null);

    // Legacy daemon (live === undefined) keeps running placeholder on catchUp and clears when no longer running
    d.subscribed = true;
    applyEventsToStream(d, [{ kind: 'thinking_delta', seq: 0, ts: 1200, id: 't2', delta: 'legacy thought' }]);
    releaseInactiveStreamBuffers(d, 400, { preserveLiveForRunning: true });
    applySnapshotToStream(d, [], {
      authoritative: true,
      sinceSeq: 5,
      reset: false,
      infoStatus: 'running',
    });
    assert.equal(d.liveThinking.get('t2'), 'legacy thought');

    releaseInactiveStreamBuffers(d, 400, { preserveLiveForRunning: true });
    applySnapshotToStream(d, [], {
      authoritative: true,
      sinceSeq: 5,
      reset: false,
      infoStatus: 'idle',
    });
    assert.equal(d.liveThinking.size, 0);

    // New daemon returning empty live `{}` authoritatively clears stale placeholder even while running
    d.subscribed = true;
    applyEventsToStream(d, [{ kind: 'thinking_delta', seq: 0, ts: 1300, id: 't3', delta: 'ghost' }]);
    releaseInactiveStreamBuffers(d, 400, { preserveLiveForRunning: true });
    applySnapshotToStream(d, [], {
      authoritative: true,
      sinceSeq: 5,
      reset: false,
      live: {},
      infoStatus: 'running',
    });
    assert.equal(d.liveThinking.size, 0);
  });

  test('calibrates waiting and live-thinking timestamps against remote host clock offset', () => {
    // Remote clock is 30s ahead of local clock (`serverNow - localNow = +30_000`)
    const localNow = 1_000_000;
    const offset = 30_000;
    // Event happened 87s ago on the remote daemon -> serverTs = (localNow + 30_000) - 87_000
    const serverEventTs = localNow + offset - 87_000;
    assert.equal(serverTsToLocal(serverEventTs, offset, localNow), localNow - 87_000);

    const waitingSince = resolveWaitingSince({
      events: [userEv(234, 'hi', serverEventTs)],
      turnStartedAt: serverEventTs,
      turnEndedAt: null,
      clockOffsetMs: offset,
      localNow,
    });
    assert.equal(localNow - waitingSince, 87_000);

    // After a newer persisted event arrives at 5s ago, waiting anchor advances to 5s ago
    const newerTs = localNow + offset - 5_000;
    const afterToolSince = resolveWaitingSince({
      events: [
        userEv(234, 'hi', serverEventTs),
        { kind: 'tool_result', seq: 235, ts: newerTs, id: 'tc1', output: 'ok', isError: false },
      ],
      turnStartedAt: serverEventTs,
      turnEndedAt: null,
      clockOffsetMs: offset,
      localNow,
    });
    assert.equal(localNow - afterToolSince, 5_000);

    // Uncalibrated future server clock clamps to localNow rather than going negative
    assert.equal(serverTsToLocal(localNow + 60_000, undefined, localNow), localNow);

    // earliestLiveStartLocal converts server startedAt via clockOffsetMs
    const meta = new Map([
      [
        's-28',
        {
          seq: 2,
          afterSeq: 234,
          startedAt: localNow + offset - 42_000,
          startedAtServer: true,
          truncated: false,
          contiguous: true,
        },
      ],
    ]);
    assert.equal(earliestLiveStartLocal(meta, offset, localNow), localNow - 42_000);
  });

  test('ri-0: pendingLiveDeltas never resurrect finished or superseded streams when RPC beats broadcast', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.subscribed = false;
    d.syncing = true;
    applyEventsToStream(d, [userEv(10, 'run', 1000)], { authoritative: true, sinceSeq: 0, reset: true });

    // While catchUp is in flight, client receives live thinking/text deltas at afterSeq=10
    applyEventsToStream(d, [
      { kind: 'thinking_delta', seq: 0, ts: 1100, id: 't1', delta: 'draft thought', deltaSeq: 1, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1150, id: 'a1', delta: 'draft reply', deltaSeq: 1, afterSeq: 10 },
    ]);

    // Subscribe RPC returns turn_end (seq=11) + empty live `{}` BEFORE the live broadcast of seq=11 arrives
    applySnapshotToStream(d, [{ kind: 'turn_end', seq: 11, ts: 1200, stopReason: 'end_turn' }], {
      authoritative: true,
      sinceSeq: 10,
      reset: false,
      live: {},
      infoStatus: 'idle',
      infoLastSeq: 11,
    });
    assert.equal(d.live.size, 0, 'turn_end in snapshot must drop pending assistant deltas');
    assert.equal(d.liveThinking.size, 0, 'turn_end in snapshot must drop pending thinking deltas');

    // Same for tool_call (still running): must drop pending thinking_delta from before the tool_call
    const d2 = createSessionStream();
    d2.loaded = true;
    d2.subscribed = false;
    d2.syncing = true;
    applyEventsToStream(d2, [userEv(20, 'run', 2000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d2, [
      { kind: 'thinking_delta', seq: 0, ts: 2100, id: 't2', delta: 'pre-tool thought', deltaSeq: 1, afterSeq: 20 },
    ]);
    applySnapshotToStream(
      d2,
      [{ kind: 'tool_call', seq: 21, ts: 2200, id: 'tc1', name: 'read_file', title: 'Read' }],
      {
        authoritative: true,
        sinceSeq: 20,
        reset: false,
        live: {},
        infoStatus: 'running',
        infoLastSeq: 21,
      },
    );
    assert.equal(d2.liveThinking.size, 0, 'tool_call in snapshot must drop pending thinking deltas');

    // Even if snapshotEvents is empty, an idle infoStatus at seq 21 drops stale pending deltas from <= 21,
    // while preserving a brand-new turn's pending delta starting at afterSeq=22 (> 21)
    const d3 = createSessionStream();
    d3.loaded = true;
    d3.subscribed = false;
    d3.syncing = true;
    applyEventsToStream(d3, [userEv(21, 'old', 2000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d3, [
      { kind: 'assistant_delta', seq: 0, ts: 2100, id: 'stale', delta: 'ghost', deltaSeq: 1, afterSeq: 21 },
      { kind: 'assistant_delta', seq: 0, ts: 2300, id: 'fresh', delta: 'new turn', deltaSeq: 1, afterSeq: 22 },
    ]);
    applySnapshotToStream(d3, [], {
      authoritative: true,
      sinceSeq: 21,
      reset: false,
      live: {},
      infoStatus: 'idle',
      infoLastSeq: 21,
    });
    assert.equal(d3.live.has('stale'), false);
    assert.equal(d3.live.get('fresh'), 'new turn');
  });

  test('ri-1: subscribed session.backlog preserves contiguous fresher local deltas while healing lag gaps', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.subscribed = true;
    applyEventsToStream(d, [userEv(10, 'stream', 1000)], { authoritative: true, sinceSeq: 0, reset: true });

    // Continuously subscribed client receives contiguous deltas 1..3 + a brand-new segment a2
    applyEventsToStream(d, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'a1', delta: 'Part1 ', deltaSeq: 1, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1110, id: 'a1', delta: 'Part2 ', deltaSeq: 2, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1120, id: 'a1', delta: 'Part3', deltaSeq: 3, afterSeq: 10 },
      { kind: 'thinking_delta', seq: 0, ts: 1130, id: 't2', delta: 'New thought', deltaSeq: 1, afterSeq: 10 },
    ]);

    // Late session.backlog arrives with an older snapshot (a1 at seq=1, no t2 yet)
    applySnapshotToStream(d, [], {
      authoritative: true,
      sinceSeq: 10,
      reset: false,
      live: {
        text: [{ id: 'a1', text: 'Part1 ', seq: 1, afterSeq: 10, startedAt: 1100 }],
      },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.equal(d.live.get('a1'), 'Part1 Part2 Part3', 'must not regress fresher contiguous local text');
    assert.equal(d.liveMeta.get('a1')?.seq, 3);
    assert.equal(d.liveThinking.get('t2'), 'New thought', 'must retain contiguous local segment started after snapshot');

    // Conversely, if broadcast lag dropped deltaSeq=2 (client saw 1 then 3 -> contiguous=false),
    // resync session.backlog MUST heal with the authoritative daemon snapshot
    const lagged = createSessionStream();
    lagged.loaded = true;
    lagged.subscribed = true;
    applyEventsToStream(lagged, [userEv(10, 'stream', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(lagged, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'a1', delta: 'Part1 ', deltaSeq: 1, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1120, id: 'a1', delta: 'Part3', deltaSeq: 3, afterSeq: 10 },
    ]);
    assert.equal(lagged.liveMeta.get('a1')?.contiguous, false);
    applySnapshotToStream(lagged, [], {
      authoritative: true,
      sinceSeq: 10,
      reset: false,
      live: {
        text: [{ id: 'a1', text: 'Part1 Part2 ', seq: 2, afterSeq: 10, startedAt: 1100 }],
      },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.equal(lagged.live.get('a1'), 'Part1 Part2 ', 'lagged gapped local state must be healed by snapshot');
    assert.equal(lagged.liveMeta.get('a1')?.contiguous, true);
    assert.equal(lagged.liveMeta.get('a1')?.seq, 2);
  });

  test('ri-2: historical finalized block sharing Claude msg_id prefix does not supersede newer block', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.subscribed = false;
    // Block 1 finalized at seq=10 with id "msg_1:1" and empty-prefix ":1" at seq=5
    applySnapshotToStream(
      d,
      [
        textEv(5, ':1', 'old empty-prefix block', 500),
        textEv(10, 'msg_1:1', 'first text block', 1000),
      ],
      {
        authoritative: true,
        sinceSeq: 0,
        reset: true,
        clearHistoryBeforeApply: true,
        live: {
          text: [
            { id: 'msg_1', text: 'second streaming block', seq: 2, afterSeq: 10, startedAt: 1100 },
            { id: '', text: 'empty-id streaming block', seq: 1, afterSeq: 10, startedAt: 1150 },
          ],
        },
        infoStatus: 'running',
        infoLastSeq: 10,
      },
    );
    assert.equal(d.live.get('msg_1'), 'second streaming block');
    assert.equal(d.live.get(''), 'empty-id streaming block');
  });

  test('ri-4: updateHostClockSample uses RTT midpoint and prevents slow bulk fetches from poisoning calibration', () => {
    // Fast incremental catch-up: t0=1000, t1=1040 (RTT=40ms), midpoint=1020, serverNow=6020 -> offset=+5000
    const fast = updateHostClockSample(undefined, { serverNow: 6020, t0: 1000, t1: 1040, isBulk: false });
    assert.equal(fast?.offsetMs, 5000);
    assert.equal(fast?.rttMs, 40);

    // Slow bulk history load (4s transfer): must NOT overwrite the recent low-RTT sample
    const afterBulk = updateHostClockSample(fast, { serverNow: 10_050, t0: 5000, t1: 9000, isBulk: true });
    assert.deepEqual(afterBulk, fast);

    // Unmeasured push notification (session.backlog) must NOT overwrite a recent low-RTT sample
    const afterPush = updateHostClockSample(fast, { serverNow: 12_000, t1: 8000 });
    assert.deepEqual(afterPush, fast);

    // First-ever calibration from a slow bulk load anchors near t0 (not t1) to avoid multi-second bulk bias
    const firstBulk = updateHostClockSample(undefined, { serverNow: 10_100, t0: 5000, t1: 9000, isBulk: true });
    assert.ok(firstBulk && Math.abs(firstBulk.offsetMs - 5000) <= 300, `got offset=${firstBulk?.offsetMs}`);

    // Once sample is older than 5 minutes, a fresh sample refreshes it
    const aged = updateHostClockSample(fast, {
      serverNow: 406_050,
      t0: 400_000,
      t1: 400_100,
      isBulk: false,
    });
    assert.equal(aged?.offsetMs, 6000);
  });

  test('rewound event truncates prior events >= toSeq and updates userMessages & contiguousSeq cleanly', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(
      d,
      [
        userEv(1, 'turn 1', 1000),
        { kind: 'assistant_text', seq: 2, ts: 1100, id: 'a1', text: 'ans 1' },
        userEv(3, 'turn 2 bad', 1200),
        { kind: 'assistant_text', seq: 4, ts: 1300, id: 'a2', text: 'ans 2 bad' },
      ],
      { authoritative: true, sinceSeq: 0, reset: true },
    );
    assert.equal(d.events.length, 4);
    assert.equal(d.userMessages.length, 2);

    const r = applyEventsToStream(d, [
      { kind: 'rewound', seq: 5, ts: 1400, toSeq: 3, turn: 2, filesRestored: true, undoRef: 'refs/yi/checkpoints/s/undo-1' },
    ]);
    assert.equal(r.changed, true);
    assert.equal(r.diffChanged, true);
    assert.equal(r.gapDetected, false);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [1, 2, 5],
    );
    assert.deepEqual(
      d.userMessages.map((u) => u.seq),
      [1],
    );
    assert.equal(d.contiguousSeq, 5);
  });

  test('steer causal guards: first subscribe localMeta null safety, superseded map per-afterSeq, and out-of-order replay guards', () => {
    // 1) First subscribe (preserveFresherLocal === false -> localMeta === null) with non-empty opts.live never throws.
    const cold = createSessionStream();
    assert.doesNotThrow(() => {
      applySnapshotToStream(
        cold,
        [userEv(1, 'hello', 1000)],
        {
          sinceSeq: 0,
          reset: true,
          authoritative: true,
          clearHistoryBeforeApply: true,
          live: {
            text: [{ id: 'seg-1', text: 'streaming body', seq: 3, afterSeq: 1, startedAt: 1100 }],
            thinking: [{ id: 'th-1', text: 'reasoning', seq: 2, afterSeq: 1, startedAt: 1050 }],
          },
          infoStatus: 'running',
          infoLastSeq: 1,
        },
      );
    });
    assert.equal(cold.live.get('seg-1'), 'streaming body');
    assert.equal(cold.liveThinking.get('th-1'), 'reasoning');

    // 2) Stale snapshot segment superseded by :seal1 (seq=181) must NOT kill post-steer same-id pendingLiveDeltas (afterSeq=182).
    const reconn = createSessionStream();
    reconn.loaded = true;
    reconn.subscribed = false;
    applyEventsToStream(reconn, [
      { kind: 'assistant_delta', seq: 0, ts: 2200, id: 'seg-1', delta: 'post-steer delta', deltaSeq: 1, afterSeq: 182 },
    ]);
    applySnapshotToStream(
      reconn,
      [
        textEv(181, 'seg-1:seal1', 'pre-steer sealed', 1900),
        userEv(182, 'steer now', 2000),
      ],
      {
        sinceSeq: 180,
        reset: false,
        authoritative: true,
        live: {
          text: [{ id: 'seg-1', text: 'stale pre-steer live', seq: 9, afterSeq: 180, startedAt: 1850 }],
        },
        infoStatus: 'running',
        infoLastSeq: 182,
      },
    );
    assert.equal(reconn.live.get('seg-1'), 'post-steer delta');
    assert.equal(reconn.liveMeta.get('seg-1')?.afterSeq, 182);

    // 3) Same protection for already-subscribed `existingLive` carrying a newer incarnation (afterSeq=182, seq=2) vs stale snapshot (afterSeq=180, seq=10).
    const liveSub = createSessionStream();
    liveSub.loaded = true;
    liveSub.subscribed = true;
    applyEventsToStream(liveSub, [
      userEv(182, 'steer now', 2000),
      { kind: 'assistant_delta', seq: 0, ts: 2100, id: 'seg-1', delta: 'new ', deltaSeq: 1, afterSeq: 182 },
      { kind: 'assistant_delta', seq: 0, ts: 2150, id: 'seg-1', delta: 'reply', deltaSeq: 2, afterSeq: 182 },
    ]);
    // Case 3a: snapshot has superseded pre-steer segment + :seal1
    applySnapshotToStream(
      liveSub,
      [textEv(181, 'seg-1:seal1', 'old sealed', 1900)],
      {
        sinceSeq: 180,
        reset: false,
        authoritative: true,
        live: {
          text: [{ id: 'seg-1', text: 'old live', seq: 10, afterSeq: 180, startedAt: 1850 }],
        },
        infoStatus: 'running',
        infoLastSeq: 182,
      },
    );
    assert.equal(liveSub.live.get('seg-1'), 'new reply');
    assert.equal(liveSub.liveMeta.get('seg-1')?.afterSeq, 182);

    // Case 3b: snapshot carries non-superseded older incarnation (afterSeq=180, seq=10) while local holds newer incarnation (afterSeq=182, seq=2).
    const inc = createSessionStream();
    inc.loaded = true;
    inc.subscribed = true;
    applyEventsToStream(inc, [
      userEv(182, 'steer', 2000),
      { kind: 'assistant_delta', seq: 0, ts: 2100, id: 'seg-1', delta: 'newer ', deltaSeq: 1, afterSeq: 182 },
      { kind: 'assistant_delta', seq: 0, ts: 2120, id: 'seg-1', delta: 'incarnation', deltaSeq: 2, afterSeq: 182 },
    ]);
    applySnapshotToStream(
      inc,
      [],
      {
        sinceSeq: 180,
        reset: false,
        authoritative: true,
        live: {
          text: [{ id: 'seg-1', text: 'older incarnation with higher seq', seq: 10, afterSeq: 180, startedAt: 1850 }],
        },
        infoStatus: 'running',
        infoLastSeq: 182,
      },
    );
    assert.equal(inc.live.get('seg-1'), 'newer incarnation');
    assert.equal(inc.liveMeta.get('seg-1')?.afterSeq, 182);
    assert.equal(inc.liveMeta.get('seg-1')?.seq, 2);

    // 4) Out-of-order replay of earlier events must NOT wipe live segments or pendingLiveDeltas with afterSeq >= e.seq.
    const ooo = createSessionStream();
    ooo.loaded = true;
    ooo.subscribed = false;
    applyEventsToStream(ooo, [
      userEv(20, 'new turn', 2000),
      { kind: 'assistant_delta', seq: 0, ts: 2100, id: 'seg-x', delta: 'fresh text', deltaSeq: 1, afterSeq: 20 },
      { kind: 'thinking_delta', seq: 0, ts: 2110, id: 'th-x', delta: 'fresh thought', deltaSeq: 1, afterSeq: 20 },
    ]);
    applyEventsToStream(ooo, [
      textEv(15, 'seg-x:seal1', 'old sealed text', 1500),
      { kind: 'thinking', seq: 16, ts: 1600, id: 'th-x:seal1', text: 'old sealed thought' },
      { kind: 'tool_call', seq: 17, ts: 1700, id: 'tc-1', name: 'Bash', title: 'ls', input: {} },
      { kind: 'turn_end', seq: 18, ts: 1800 },
      { kind: 'interrupted', seq: 19, ts: 1900 },
      { kind: 'status', seq: 19, ts: 1950, status: 'exited' },
    ]);
    assert.equal(ooo.live.get('seg-x'), 'fresh text');
    assert.equal(ooo.liveThinking.get('th-x'), 'fresh thought');
    assert.equal(ooo.pendingLiveDeltas.length, 2);
  });

  test('evicts orphaned live text/thinking on new segment id, tool_call, different-id final text, error, and retry notice', () => {
    // 1) New assistant_delta id in the same turn step evicts the abandoned earlier segment id
    const d1 = createSessionStream();
    d1.loaded = true;
    d1.subscribed = true;
    applyEventsToStream(d1, [userEv(10, 'start', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d1, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'msg_aborted', delta: 'Half sentence', deltaSeq: 1, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1200, id: 'msg_retry', delta: 'Recovered', deltaSeq: 1, afterSeq: 10 },
    ]);
    assert.equal(d1.live.has('msg_aborted'), false);
    assert.equal(d1.live.get('msg_retry'), 'Recovered');

    // 2) Older-daemon pre-steer segment separated by an intervening user_message is preserved for anchoring
    const dLegacy = createSessionStream();
    dLegacy.loaded = true;
    dLegacy.subscribed = true;
    applyEventsToStream(dLegacy, [userEv(10, 'turn 1', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(dLegacy, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'pre_steer', delta: 'Pre-steer output', afterSeq: 10 },
    ]);
    applyEventsToStream(dLegacy, [userEv(11, 'steer', 1200)]);
    applyEventsToStream(dLegacy, [
      { kind: 'assistant_delta', seq: 0, ts: 1300, id: 'post_steer', delta: 'Post-steer output', afterSeq: 11 },
    ]);
    assert.equal(dLegacy.live.get('pre_steer'), 'Pre-steer output');
    assert.equal(dLegacy.live.get('post_steer'), 'Post-steer output');

    // 3) Async _yiTaskId subagent-bind tool_call preserves active live_text/live_thinking, while a normal tool_call clears both
    const d2 = createSessionStream();
    d2.loaded = true;
    d2.subscribed = true;
    applyEventsToStream(d2, [userEv(20, 'go', 2000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d2, [
      { kind: 'thinking_delta', seq: 0, ts: 2100, id: 'th_1', delta: 'thinking', afterSeq: 20 },
      { kind: 'assistant_delta', seq: 0, ts: 2150, id: 'msg_1', delta: 'partial', afterSeq: 20 },
    ]);
    applyEventsToStream(d2, [
      { kind: 'tool_call', seq: 21, ts: 2200, id: 'tc-sub', name: 'Agent', title: 'Sub', input: { _yiTaskId: 'sub-1' } },
    ]);
    assert.equal(d2.live.get('msg_1'), 'partial');
    assert.equal(d2.liveThinking.get('th_1'), 'thinking');

    applyEventsToStream(d2, [
      { kind: 'tool_call', seq: 22, ts: 2300, id: 'tc-real', name: 'shell', title: 'ls', input: { command: 'ls' } },
    ]);
    assert.equal(d2.live.size, 0);
    assert.equal(d2.liveThinking.size, 0);

    // 4) Structured session.retrying system notice, different-id assistant_text, and error clear stale live streams & supersede snapshots
    const d3 = createSessionStream();
    d3.loaded = true;
    d3.subscribed = false;
    d3.syncing = true;
    applyEventsToStream(d3, [userEv(30, 'work', 3000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d3, [
      { kind: 'assistant_delta', seq: 0, ts: 3100, id: 'orphan_a', delta: 'Cut mid-word', deltaSeq: 1, afterSeq: 30 },
    ]);
    applyEventsToStream(d3, [
      {
        kind: 'system',
        seq: 31,
        ts: 3200,
        text: 'Temporary error, retrying: Reconnecting... 1/5',
        detail: { key: 'session.retrying', params: { cause: 'Reconnecting... 1/5' } },
      },
    ]);
    assert.equal(d3.live.size, 0);
    assert.equal(d3.pendingLiveDeltas.length, 0);

    // Stale snapshot carrying the pre-retry orphan must not resurrect it
    applySnapshotToStream(d3, [], {
      sinceSeq: 30,
      reset: false,
      authoritative: true,
      live: {
        text: [{ id: 'orphan_a', text: 'Cut mid-word', seq: 1, afterSeq: 30, startedAt: 3100 }],
      },
      infoStatus: 'running',
      infoLastSeq: 31,
    });
    assert.equal(d3.live.size, 0);

    // Different-id finalized assistant_text clears any older orphaned live_text before its seq
    applyEventsToStream(d3, [
      { kind: 'assistant_delta', seq: 0, ts: 3300, id: 'orphan_b', delta: 'Another orphan', deltaSeq: 1, afterSeq: 31 },
      textEv(32, 'final_c', 'Recovered final text', 3400),
    ]);
    assert.equal(d3.live.size, 0);

    // Error event clears stale live_text and live_thinking
    applyEventsToStream(d3, [
      { kind: 'thinking_delta', seq: 0, ts: 3500, id: 'th_err', delta: 'thought', afterSeq: 32 },
      { kind: 'assistant_delta', seq: 0, ts: 3510, id: 'tx_err', delta: 'text', afterSeq: 32 },
      { kind: 'error', seq: 33, ts: 3520, message: 'stream failed' },
    ]);
    assert.equal(d3.live.size, 0);
    assert.equal(d3.liveThinking.size, 0);
  });

  test('snapshot merge and pending delta replay arbitrate same-step cross-id conflicts without regressing newer segments', () => {
    // 1) Subscribed existingLive carrying older orphan_1 must not merge alongside or override newer snapshot fresh_2
    const d1 = createSessionStream();
    d1.loaded = true;
    d1.subscribed = true;
    applyEventsToStream(d1, [userEv(10, 'run', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d1, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'orphan_1', delta: 'Old half', deltaSeq: 1, afterSeq: 10 },
    ]);
    applySnapshotToStream(d1, [], {
      sinceSeq: 10,
      reset: false,
      authoritative: true,
      live: {
        text: [{ id: 'fresh_2', text: 'Fresh snapshot', seq: 2, afterSeq: 10, startedAt: 1200 }],
      },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.deepEqual([...d1.live.entries()], [['fresh_2', 'Fresh snapshot']]);

    // 2) Subscribed existingLive carrying strictly newer fresh_3 replaces stale snapshot fresh_2
    applyEventsToStream(d1, [
      { kind: 'assistant_delta', seq: 0, ts: 1300, id: 'fresh_3', delta: 'Newest local', deltaSeq: 1, afterSeq: 10 },
    ]);
    applySnapshotToStream(d1, [], {
      sinceSeq: 10,
      reset: false,
      authoritative: true,
      live: {
        text: [{ id: 'fresh_2', text: 'Stale snapshot', seq: 2, afterSeq: 10, startedAt: 1200 }],
      },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.deepEqual([...d1.live.entries()], [['fresh_3', 'Newest local']]);

    // 3) Pending deltas buffered during sync for older orphan_1 (even with a later chunk ts) must not evict newer snapshot fresh_2
    const d2 = createSessionStream();
    d2.loaded = true;
    d2.subscribed = false;
    d2.syncing = true;
    applyEventsToStream(d2, [userEv(10, 'run', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d2, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'orphan_1', delta: 'Old 1', deltaSeq: 1, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1250, id: 'orphan_1', delta: ' Old 2', deltaSeq: 2, afterSeq: 10 },
    ]);
    applySnapshotToStream(d2, [], {
      sinceSeq: 10,
      reset: false,
      authoritative: true,
      live: {
        text: [{ id: 'fresh_2', text: 'Authoritative fresh', seq: 2, afterSeq: 10, startedAt: 1200 }],
      },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.deepEqual([...d2.live.entries()], [['fresh_2', 'Authoritative fresh']]);

    // 4) Pending deltas strictly newer than snapshot cleanly replace it; multi-segment opts.live itself stays intact
    const d3 = createSessionStream();
    d3.loaded = true;
    d3.subscribed = false;
    d3.syncing = true;
    applyEventsToStream(d3, [userEv(10, 'run', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d3, [
      { kind: 'assistant_delta', seq: 0, ts: 1300, id: 'newer_4', delta: 'New ', deltaSeq: 1, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1310, id: 'newer_4', delta: 'reply', deltaSeq: 2, afterSeq: 10 },
    ]);
    applySnapshotToStream(d3, [], {
      sinceSeq: 10,
      reset: false,
      authoritative: true,
      live: {
        text: [{ id: 'fresh_2', text: 'Earlier segment', seq: 2, afterSeq: 10, startedAt: 1200 }],
      },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.deepEqual([...d3.live.entries()], [['newer_4', 'New reply']]);

    const dMulti = createSessionStream();
    dMulti.loaded = true;
    dMulti.subscribed = false;
    applySnapshotToStream(dMulti, [userEv(10, 'run', 1000)], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
      live: {
        text: [
          { id: 'seg_a', text: 'A', seq: 1, afterSeq: 10, startedAt: 1100 },
          { id: 'seg_b', text: 'B', seq: 1, afterSeq: 10, startedAt: 1200 },
        ],
      },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.deepEqual([...dMulti.live.entries()], [
      ['seg_a', 'A'],
      ['seg_b', 'B'],
    ]);
  });

  test('ranged coalesced deltas preserve contiguity, dedup snapshot overlaps, and detect true gaps', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.subscribed = true;
    applyEventsToStream(d, [userEv(10, 'stream', 1000)], { authoritative: true, sinceSeq: 0, reset: true });

    // Coalesced [1..3] followed by [4..6] stays contiguous and advances seq to 6
    applyEventsToStream(d, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'm1', delta: 'ABC', deltaSeqStart: 1, deltaSeq: 3, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1120, id: 'm1', delta: 'DEF', deltaSeqStart: 4, deltaSeq: 6, afterSeq: 10 },
    ]);
    assert.equal(d.live.get('m1'), 'ABCDEF');
    assert.equal(d.liveMeta.get('m1')?.seq, 6);
    assert.equal(d.liveMeta.get('m1')?.contiguous, true);

    // Late backlog at seq=3 must NOT regress local contiguous seq=6
    applySnapshotToStream(d, [], {
      sinceSeq: 10,
      reset: false,
      authoritative: true,
      live: { text: [{ id: 'm1', text: 'ABC', seq: 3, afterSeq: 10, startedAt: 1100 }] },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.equal(d.live.get('m1'), 'ABCDEF');
    assert.equal(d.liveMeta.get('m1')?.seq, 6);

    // Overlapping pending batch [1..3] (already covered by seq=3 snapshot) is deduplicated without duplicating text
    const dSync = createSessionStream();
    dSync.loaded = true;
    dSync.subscribed = false;
    dSync.syncing = true;
    applyEventsToStream(dSync, [userEv(10, 'stream', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(dSync, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'm1', delta: 'ABC', deltaSeqStart: 1, deltaSeq: 3, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1120, id: 'm1', delta: 'DE', deltaSeqStart: 4, deltaSeq: 5, afterSeq: 10 },
    ]);
    applySnapshotToStream(dSync, [], {
      sinceSeq: 10,
      reset: false,
      authoritative: true,
      live: { text: [{ id: 'm1', text: 'ABC', seq: 3, afterSeq: 10, startedAt: 1100 }] },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    assert.equal(dSync.live.get('m1'), 'ABCDE');
    assert.equal(dSync.liveMeta.get('m1')?.seq, 5);
    assert.equal(dSync.liveMeta.get('m1')?.contiguous, true);

    // Partial overlap starting at seqStart=1 replaces untruncated shorter snapshot cleanly; mid-stream partial overlap marks non-contiguous without duplicating
    const dPart = createSessionStream();
    dPart.loaded = true;
    dPart.subscribed = false;
    applySnapshotToStream(dPart, [userEv(10, 's', 1000)], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
      live: { text: [{ id: 'm1', text: 'AB', seq: 2, afterSeq: 10, startedAt: 1100 }] },
      infoStatus: 'running',
      infoLastSeq: 10,
    });
    applyEventsToStream(dPart, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'm1', delta: 'ABCD', deltaSeqStart: 1, deltaSeq: 4, afterSeq: 10 },
    ]);
    assert.equal(dPart.live.get('m1'), 'ABCD');
    assert.equal(dPart.liveMeta.get('m1')?.seq, 4);
    assert.equal(dPart.liveMeta.get('m1')?.contiguous, true);

    applyEventsToStream(dPart, [
      { kind: 'assistant_delta', seq: 0, ts: 1130, id: 'm1', delta: 'DEF', deltaSeqStart: 4, deltaSeq: 6, afterSeq: 10 },
    ]);
    assert.equal(dPart.live.get('m1'), 'ABCD', 'mid-stream partial overlap must not duplicate overlapped bytes');
    assert.equal(dPart.liveMeta.get('m1')?.contiguous, false);

    // True gap (seq 1 followed by [3..4]) marks contiguous=false
    const dGap = createSessionStream();
    dGap.loaded = true;
    dGap.subscribed = true;
    applyEventsToStream(dGap, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'm1', delta: 'A', deltaSeq: 1, afterSeq: 10 },
      { kind: 'assistant_delta', seq: 0, ts: 1120, id: 'm1', delta: 'CD', deltaSeqStart: 3, deltaSeq: 4, afterSeq: 10 },
    ]);
    assert.equal(dGap.liveMeta.get('m1')?.contiguous, false);
    assert.equal(dGap.liveMeta.get('m1')?.seq, 4);
  });
});
