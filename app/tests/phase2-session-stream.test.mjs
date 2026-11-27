import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  MAX_TERM_BACKLOG_BYTES,
  advanceContiguous,
  applyEventsToStream,
  applySnapshotToStream,
  createSessionStream,
  drainTermBacklog,
  isStaleHistoryResponse,
  pushTermChunk,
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
});
