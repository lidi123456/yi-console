import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import ts from 'typescript';
import {
  applyEventsToStream,
  applySnapshotToStream,
  createSessionStream,
  createSessionSyncFence,
} from '../src/sessionStream.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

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

function createDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function loadWebTransportHarness() {
  const src = fs.readFileSync(path.join(APP_SRC, 'transport.ts'), 'utf8');
  const compiled = ts.transpileModule(src, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
    },
  }).outputText;

  const sockets = [];
  const scheduledTimers = [];

  class FakeWebSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;

    constructor(url) {
      this.url = url;
      this.readyState = FakeWebSocket.CONNECTING;
      this.sent = [];
      this.closed = false;
      this.throwOnNextSend = null;
      this.onopen = null;
      this.onerror = null;
      this.onclose = null;
      this.onmessage = null;
      sockets.push(this);
    }

    send(data) {
      if (this.throwOnNextSend) {
        const err = this.throwOnNextSend;
        this.throwOnNextSend = null;
        throw err;
      }
      this.sent.push(data);
    }

    close() {
      this.closed = true;
      this.readyState = FakeWebSocket.CLOSED;
    }

    emitOpen() {
      this.readyState = FakeWebSocket.OPEN;
      this.onopen?.();
    }

    emitError() {
      this.onerror?.();
    }

    emitClose() {
      this.readyState = FakeWebSocket.CLOSED;
      this.onclose?.();
    }

    emitMessage(payload) {
      this.onmessage?.({ data: JSON.stringify(payload) });
    }
  }

  const exportsObj = {};
  const fakeRequire = (id) => {
    if (id === './i18n') return { getT: () => (key) => key };
    if (id === './rpcError') {
      return {
        makeRpcError: (msg) => (msg instanceof Error ? msg : new Error(String(msg))),
      };
    }
    throw new Error(`Unexpected require in transport harness: ${id}`);
  };
  const fakeLocation = { protocol: 'http:', host: '127.0.0.1:3001', search: '', pathname: '/', hash: '' };
  const storage = new Map();
  const fakeSessionStorage = {
    getItem: (k) => storage.get(k) ?? null,
    setItem: (k, v) => storage.set(k, String(v)),
  };
  const fakeHistory = { state: null, replaceState: () => {} };
  const fakeSetTimeout = (fn, ms) => {
    const id = scheduledTimers.length + 1;
    scheduledTimers.push({ id, fn, ms, cleared: false });
    return id;
  };
  const fakeClearTimeout = (id) => {
    const entry = scheduledTimers.find((t) => t.id === id);
    if (entry) entry.cleared = true;
  };

  const factory = new Function(
    'exports',
    'require',
    'WebSocket',
    'location',
    'sessionStorage',
    'history',
    'setTimeout',
    'clearTimeout',
    'window',
    compiled,
  );
  factory(
    exportsObj,
    fakeRequire,
    FakeWebSocket,
    fakeLocation,
    fakeSessionStorage,
    fakeHistory,
    fakeSetTimeout,
    fakeClearTimeout,
    undefined,
  );

  return { mod: exportsObj, FakeWebSocket, sockets, scheduledTimers };
}

describe('FS-10: applySnapshotToStream anchors clearHistoryBeforeApply at clearSeq', () => {
  test('preserves clearSeq watermark when a reset snapshot races with /clear', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(d, [userEv(49, 'before clear')], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d, [{ kind: 'cleared', seq: 50, ts: 50_000 }]);
    assert.equal(d.clearSeq, 50);
    assert.equal(d.contiguousSeq, 50);

    // Reset snapshot containing only Cleared(50) must keep contiguousSeq anchored at 50 (never strand at 0)
    const snap1 = applySnapshotToStream(d, [{ kind: 'cleared', seq: 50, ts: 50_000 }], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
    });
    assert.equal(snap1.gapDetected, false);
    assert.equal(d.clearSeq, 50);
    assert.equal(d.contiguousSeq, 50);
    assert.equal(d.maxSeq, 50);
    assert.equal(d.seqs.has(50), true);
    assert.deepEqual(d.events, []);

    // Next live post-clear event seq=51 advances cleanly without triggering gap detection
    const live51 = applyEventsToStream(d, [userEv(51, 'after clear')]);
    assert.equal(live51.gapDetected, false);
    assert.equal(d.contiguousSeq, 51);
    assert.equal(d.maxSeq, 51);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [51],
    );
  });

  test('preserves trailing post-clear events and contiguity across pre-clear reset snapshot', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(d, [{ kind: 'cleared', seq: 50, ts: 50_000 }, userEv(51, 'fresh')]);
    assert.equal(d.clearSeq, 50);
    assert.equal(d.contiguousSeq, 51);

    // Racing pre-clear reset snapshot [UserMessage(49)] must keep seq 51 contiguous from clearSeq=50
    const res = applySnapshotToStream(d, [userEv(49, 'stale pre-clear')], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
    });
    assert.equal(res.gapDetected, false);
    assert.equal(d.clearSeq, 50);
    assert.equal(d.contiguousSeq, 51);
    assert.equal(d.maxSeq, 51);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [51],
    );
  });
});

describe('FS-11: applySnapshotToStream ignores stale infoStatus when snapshotMax > infoLastSeq', () => {
  test('preserves active live stream and pending deltas when info.status=idle lags snapshotEvents', () => {
    const d = createSessionStream();
    d.loading = true;
    applyEventsToStream(d, [
      { kind: 'assistant_delta', seq: 0, ts: 1200, id: 'm1', delta: ' world', deltaSeq: 6, afterSeq: 11 },
    ]);

    applySnapshotToStream(d, [userEv(11, 'start turn', 1100)], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
      infoStatus: 'idle',
      infoLastSeq: 10,
      live: {
        text: [{ id: 'm1', afterSeq: 11, seq: 5, text: 'hello', startedAt: 1150 }],
        thinking: [{ id: 't1', afterSeq: 11, seq: 2, text: 'reasoning', startedAt: 1120 }],
      },
    });

    assert.equal(d.live.get('m1'), 'hello world');
    assert.equal(d.liveMeta.get('m1')?.seq, 6);
    assert.equal(d.liveThinking.get('t1'), 'reasoning');
  });

  test('still supersedes live segments when snapshot events finish the turn or infoLastSeq matches', () => {
    // 1) Stale infoLastSeq=10, but snapshotEvents already includes turn_end(12) -> superseded by events
    const dEnded = createSessionStream();
    applySnapshotToStream(
      dEnded,
      [userEv(11, 'start', 1100), { kind: 'turn_end', seq: 12, ts: 1200 }],
      {
        sinceSeq: 0,
        reset: true,
        authoritative: true,
        clearHistoryBeforeApply: true,
        infoStatus: 'idle',
        infoLastSeq: 10,
        live: {
          text: [{ id: 'm1', afterSeq: 11, seq: 5, text: 'stale', startedAt: 1150 }],
        },
      },
    );
    assert.equal(dEnded.live.size, 0);

    // 2) Up-to-date settled infoLastSeq=11 === snapshotMax -> settledStatus=true drops stale live
    const dSettled = createSessionStream();
    applySnapshotToStream(dSettled, [userEv(11, 'done', 1100)], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
      infoStatus: 'idle',
      infoLastSeq: 11,
      live: {
        text: [{ id: 'm1', afterSeq: 11, seq: 5, text: 'stale', startedAt: 1150 }],
      },
    });
    assert.equal(dSettled.live.size, 0);

    // 3) Omitted infoLastSeq (undefined) with infoStatus=idle still treats status as settled and drops stale live
    const dOmitted = createSessionStream();
    applySnapshotToStream(dOmitted, [userEv(11, 'done', 1100)], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
      infoStatus: 'idle',
      live: {
        text: [{ id: 'm1', afterSeq: 11, seq: 5, text: 'stale', startedAt: 1150 }],
      },
    });
    assert.equal(dOmitted.live.size, 0);

    // 4) Explicit infoLastSeq=0 with snapshotMax > 0 indicates stale info and preserves active live segments
    const dZero = createSessionStream();
    applySnapshotToStream(dZero, [userEv(11, 'first turn', 1100)], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
      infoStatus: 'idle',
      infoLastSeq: 0,
      live: {
        text: [{ id: 'm1', afterSeq: 11, seq: 5, text: 'active', startedAt: 1150 }],
      },
    });
    assert.equal(dZero.live.get('m1'), 'active');
  });
});

describe('FS-14: historical Cleared and Rewound pages never wipe active live streams or fire live callbacks', () => {
  test('historical Cleared preserves active live text, thinking, pending deltas, resetEpoch, and skips onClear', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.hasMore = true;
    d.syncing = true;
    d.syncError = 'unrelated sync err';
    applyEventsToStream(d, [userEv(101, 'earlier'), userEv(300, 'current')], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    applyEventsToStream(d, [
      { kind: 'assistant_delta', seq: 0, ts: 300_100, id: 'm1', delta: 'streaming...', deltaSeq: 1, afterSeq: 300 },
      { kind: 'thinking_delta', seq: 0, ts: 300_050, id: 't1', delta: 'thinking...', deltaSeq: 1, afterSeq: 300 },
    ]);
    const epochBefore = d.resetEpoch;
    let onClearCalls = 0;

    // Even without explicit `historical: true`, an older Cleared(50) below prevMaxSeq(300) is historical
    applyEventsToStream(
      d,
      [userEv(49, 'pre-clear'), { kind: 'cleared', seq: 50, ts: 50_000 }, userEv(51, 'post-clear')],
      {
        onClear: () => {
          onClearCalls++;
        },
      },
    );

    assert.equal(d.live.get('m1'), 'streaming...');
    assert.equal(d.liveThinking.get('t1'), 'thinking...');
    assert.equal(d.pendingLiveDeltas.length, 2);
    assert.equal(d.clearSeq, 50);
    assert.equal(d.hasMore, false);
    assert.equal(d.resetEpoch, epochBefore);
    assert.equal(onClearCalls, 0);
    assert.equal(d.syncError, 'unrelated sync err');
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [51, 101, 300],
    );
  });

  test('historical Rewound preserves active live stream, resetEpoch, and skips onRewind', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.hasMore = true;
    d.syncing = true;
    applyEventsToStream(d, [userEv(101, 'earlier'), userEv(300, 'current')], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    applyEventsToStream(d, [
      { kind: 'assistant_delta', seq: 0, ts: 300_100, id: 'm1', delta: 'streaming...', deltaSeq: 1, afterSeq: 300 },
      { kind: 'thinking_delta', seq: 0, ts: 300_050, id: 't1', delta: 'thinking...', deltaSeq: 1, afterSeq: 300 },
    ]);
    const epochBefore = d.resetEpoch;
    let onRewindCalls = 0;

    // Clean historical rewind page (and dirty historical page containing a pre-rewind seq)
    applyEventsToStream(
      d,
      [
        userEv(10, 'kept'),
        userEv(15, 'rewound away'),
        { kind: 'rewound', seq: 25, ts: 25_000, toSeq: 15, turn: 2, filesRestored: false },
      ],
      {
        historical: true,
        onRewind: () => {
          onRewindCalls++;
        },
      },
    );

    assert.equal(d.live.get('m1'), 'streaming...');
    assert.equal(d.liveThinking.get('t1'), 'thinking...');
    assert.equal(d.pendingLiveDeltas.length, 2);
    assert.equal(d.resetEpoch, epochBefore);
    assert.equal(onRewindCalls, 0);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [10, 25, 101, 300],
    );

    // Fresh stream without `historical: true`: a historical Rewound(seq=20) strictly below prevMinSeq(101) still skips onRewind
    const dNoFlag = createSessionStream();
    dNoFlag.loaded = true;
    dNoFlag.hasMore = true;
    dNoFlag.syncing = true;
    applyEventsToStream(dNoFlag, [userEv(101, 'earlier'), userEv(300, 'current')], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    applyEventsToStream(dNoFlag, [
      { kind: 'assistant_delta', seq: 0, ts: 300_100, id: 'm1', delta: 'streaming...', deltaSeq: 1, afterSeq: 300 },
    ]);
    const noFlagEpochBefore = dNoFlag.resetEpoch;
    let noFlagRewindCalls = 0;
    applyEventsToStream(
      dNoFlag,
      [
        userEv(12, 'rewound away'),
        { kind: 'rewound', seq: 20, ts: 20_000, toSeq: 12, turn: 1, filesRestored: false },
      ],
      {
        onRewind: () => {
          noFlagRewindCalls++;
        },
      },
    );
    assert.equal(noFlagRewindCalls, 0);
    assert.equal(dNoFlag.resetEpoch, noFlagEpochBefore);
    assert.equal(dNoFlag.live.get('m1'), 'streaming...');
    assert.deepEqual(
      dNoFlag.events.map((e) => e.seq),
      [20, 101, 300],
    );
  });

  test('live Rewound with zero locally dropped events still clears live buffers, bumps resetEpoch, and supersedes snapshots', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.syncing = true;
    applyEventsToStream(d, [userEv(10, 'turn 1')], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(d, [
      { kind: 'assistant_delta', seq: 0, ts: 10_100, id: 'm1', delta: 'stale text', deltaSeq: 1, afterSeq: 10 },
      { kind: 'thinking_delta', seq: 0, ts: 10_050, id: 't1', delta: 'stale thought', deltaSeq: 1, afterSeq: 10 },
    ]);
    d.livePlaceholderSeq = 10;
    const epochBefore = d.resetEpoch;
    let onRewindCalls = 0;

    // Events 12..14 were never loaded locally -> anyDropped is false, yet Rewound(15, toSeq=12) is live
    applyEventsToStream(
      d,
      [{ kind: 'rewound', seq: 15, ts: 15_000, toSeq: 12, turn: 2, filesRestored: false }],
      {
        onRewind: () => {
          onRewindCalls++;
        },
      },
    );

    assert.equal(onRewindCalls, 1);
    assert.equal(d.resetEpoch, epochBefore + 1);
    assert.equal(d.live.size, 0);
    assert.equal(d.liveThinking.size, 0);
    assert.equal(d.livePlaceholderSeq, null);
    assert.equal(d.pendingLiveDeltas.length, 0);

    // Snapshot with stale pre-rewind live segment (afterSeq=10 < 15) must be superseded, while post-rewind (afterSeq=15) survives
    applySnapshotToStream(d, [], {
      sinceSeq: 10,
      reset: false,
      authoritative: true,
      infoStatus: 'running',
      infoLastSeq: 15,
      live: {
        text: [
          { id: 'm1', afterSeq: 10, seq: 1, text: 'stale pre-rewind', startedAt: 10_100 },
          { id: 'm2', afterSeq: 15, seq: 1, text: 'fresh post-rewind', startedAt: 15_100 },
        ],
      },
    });
    assert.equal(d.live.has('m1'), false);
    assert.equal(d.live.get('m2'), 'fresh post-rewind');
  });

  test('live Cleared and live Rewound still clear pre-event live buffers, bump resetEpoch, and fire callbacks', () => {
    const dClear = createSessionStream();
    dClear.loaded = true;
    applyEventsToStream(dClear, [userEv(10, 'turn 1')], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(dClear, [
      { kind: 'assistant_delta', seq: 0, ts: 10_100, id: 'm1', delta: 'partial', deltaSeq: 1, afterSeq: 10 },
    ]);
    let clearCalls = 0;
    const ep1 = dClear.resetEpoch;
    applyEventsToStream(dClear, [{ kind: 'cleared', seq: 11, ts: 11_000 }], {
      onClear: () => clearCalls++,
    });
    assert.equal(clearCalls, 1);
    assert.equal(dClear.resetEpoch, ep1 + 1);
    assert.equal(dClear.live.size, 0);

    const dRw = createSessionStream();
    dRw.loaded = true;
    applyEventsToStream(dRw, [userEv(10, 'turn 1'), userEv(11, 'turn 2')], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    applyEventsToStream(dRw, [
      { kind: 'assistant_delta', seq: 0, ts: 11_100, id: 'm2', delta: 'partial', deltaSeq: 1, afterSeq: 11 },
    ]);
    let rwCalls = 0;
    const ep2 = dRw.resetEpoch;
    applyEventsToStream(
      dRw,
      [{ kind: 'rewound', seq: 12, ts: 12_000, toSeq: 11, turn: 2, filesRestored: false }],
      { onRewind: () => rwCalls++ },
    );
    assert.equal(rwCalls, 1);
    assert.equal(dRw.resetEpoch, ep2 + 1);
    assert.equal(dRw.live.size, 0);
  });

  test('live Cleared, live Rewound, and reset snapshots clear stale loadingOlder while historical pages preserve it', () => {
    // 1. Live /clear clears loadingOlder immediately alongside resetEpoch++ and hasMore=false
    const dClear = createSessionStream();
    dClear.loaded = true;
    dClear.hasMore = true;
    dClear.loadingOlder = true;
    applyEventsToStream(dClear, [userEv(10, 'old', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(dClear, [{ kind: 'cleared', seq: 11, ts: 2000 }]);
    assert.equal(dClear.hasMore, false);
    assert.equal(dClear.loadingOlder, false);

    // 2. Historical cleared inside loadOlder leaves loadingOlder for loadOlder's own finally
    const dHistClear = createSessionStream();
    dHistClear.loaded = true;
    dHistClear.hasMore = true;
    dHistClear.loadingOlder = true;
    applyEventsToStream(dHistClear, [userEv(20, 'newer', 2000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(dHistClear, [{ kind: 'cleared', seq: 15, ts: 1500 }], { historical: true });
    assert.equal(dHistClear.loadingOlder, true);

    // 3. Live rewind clears stale loadingOlder; historical rewind preserves it
    const dRw = createSessionStream();
    dRw.loaded = true;
    dRw.hasMore = true;
    dRw.loadingOlder = true;
    applyEventsToStream(dRw, [userEv(10, 't1', 1000), userEv(11, 't2', 1100)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(dRw, [{ kind: 'rewound', seq: 12, ts: 1200, toSeq: 11, turn: 1, filesRestored: false }]);
    assert.equal(dRw.loadingOlder, false);

    const dHistRw = createSessionStream();
    dHistRw.loaded = true;
    dHistRw.hasMore = true;
    dHistRw.loadingOlder = true;
    applyEventsToStream(dHistRw, [userEv(20, 't2', 2000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(
      dHistRw,
      [{ kind: 'rewound', seq: 15, ts: 1500, toSeq: 12, turn: 1, filesRestored: false }],
      { historical: true },
    );
    assert.equal(dHistRw.loadingOlder, true);

    // 4. Resetting snapshot (clearHistoryBeforeApply) clears stale loadingOlder
    const dSnap = createSessionStream();
    dSnap.loaded = true;
    dSnap.hasMore = true;
    dSnap.loadingOlder = true;
    applyEventsToStream(dSnap, [userEv(10, 'old', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applySnapshotToStream(dSnap, [userEv(50, 'fresh', 5000)], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
    });
    assert.equal(dSnap.loadingOlder, false);
  });

  test('store.ts loadOlder marks history pagination as historical and fences stale responses/finally via olderGen', () => {
    const storeSrc = fs.readFileSync(path.join(APP_SRC, 'store.ts'), 'utf8');
    const streamsSrc = fs.readFileSync(path.join(APP_SRC, 'store/streams.ts'), 'utf8');
    const hostsSrc = fs.readFileSync(path.join(APP_SRC, 'store/hosts.ts'), 'utf8');
    assert.match(streamsSrc, /export const olderGen = createSessionSyncFence\(\);/);
    assert.match(streamsSrc, /olderGen\.delete\(key\);/);
    assert.match(hostsSrc, /olderGen\.delete\(key\);/);
    assert.match(hostsSrc, /olderGen\.deleteHost\(hostId\);/);

    const hostStatusBlock = storeSrc.slice(
      storeSrc.indexOf("case 'host.status':"),
      storeSrc.indexOf("case 'hosts.changed':"),
    );
    assert.match(hostStatusBlock, /olderGen\.invalidateHost\(hostId,\s*sessionData\.keys\(\)\)/);
    assert.match(hostStatusBlock, /if \(d\.loadingOlder\)\s*\{\s*d\.loadingOlder = false;/);

    const loadOlderBlock = streamsSrc.slice(
      streamsSrc.indexOf('export async function loadOlder('),
      streamsSrc.indexOf('export async function loadSession('),
    );
    assert.match(loadOlderBlock, /const myGen = olderGen\.next\(key\);/);
    assert.match(loadOlderBlock, /!olderGen\.isCurrent\(key,\s*myGen\)/);
    assert.match(loadOlderBlock, /addEvents\(key,\s*r\.events,\s*\{\s*historical:\s*true\s*\}\)/);
    assert.match(
      loadOlderBlock,
      /finally\s*\{\s*if\s*\(\s*olderGen\.isCurrent\(key,\s*myGen\)\s*&&\s*sessionData\.get\(key\) === d\s*&&\s*\(committed \|\| !isStaleHistoryResponse\(d,\s*clearBefore,\s*epochBefore\)\)\s*\)\s*\{\s*d\.loadingOlder = false;\s*bump\(key\);\s*\}/,
    );
  });
});

describe('FS-23: generic retry system notice suffixes clear stale live deltas and supersede snapshots', () => {
  test('matches generic provider apiRetry and safeguardRetry suffixes without hardcoding concrete agents', () => {
    const retryKeys = [
      'provider.apiRetry',
      'provider.apiRetryStatus',
      'provider.apiRetryWait',
      'provider.apiRetryStatusWait',
      'provider.safeguardRetry',
    ];

    for (const key of retryKeys) {
      const d = createSessionStream();
      d.loaded = true;
      d.syncing = true;
      applyEventsToStream(d, [userEv(10, 'run', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
      applyEventsToStream(d, [
        { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'a1', delta: 'stale text', deltaSeq: 1, afterSeq: 10 },
        { kind: 'thinking_delta', seq: 0, ts: 1050, id: 't1', delta: 'stale thought', deltaSeq: 1, afterSeq: 10 },
      ]);
      d.livePlaceholderSeq = 10;

      applyEventsToStream(d, [
        { kind: 'system', seq: 11, ts: 1200, text: 'Retrying...', detail: { key } },
      ]);
      assert.equal(d.live.size, 0, `${key} should clear live text`);
      assert.equal(d.liveThinking.size, 0, `${key} should clear live thinking`);
      assert.equal(d.livePlaceholderSeq, null, `${key} should clear livePlaceholderSeq`);
      assert.equal(d.pendingLiveDeltas.length, 0, `${key} should prune pendingLiveDeltas`);

      // Stale snapshot carrying pre-retry segment (afterSeq=10 < 11) must stay superseded
      applySnapshotToStream(d, [], {
        sinceSeq: 10,
        reset: false,
        authoritative: true,
        infoStatus: 'running',
        infoLastSeq: 11,
        live: {
          text: [{ id: 'a1', text: 'stale text', seq: 1, afterSeq: 10, startedAt: 1100 }],
        },
      });
      assert.equal(d.live.size, 0, `${key} should supersede pre-retry snapshot segments`);
    }

    // Non-retry system event must NOT wipe active live stream
    const dOther = createSessionStream();
    dOther.loaded = true;
    applyEventsToStream(dOther, [userEv(10, 'run', 1000)], { authoritative: true, sinceSeq: 0, reset: true });
    applyEventsToStream(dOther, [
      { kind: 'assistant_delta', seq: 0, ts: 1100, id: 'a1', delta: 'active', deltaSeq: 1, afterSeq: 10 },
      { kind: 'system', seq: 11, ts: 1200, text: 'Info', detail: { key: 'provider.notice' } },
    ]);
    assert.equal(dOther.live.get('a1'), 'active');
  });
});

describe('FS-12 & FS-16: shared syncGen epoch fencing and reset userMessages / backlog loaded semantics', () => {
  test('createSessionSyncFence prevents stale pre-disconnect catchUp rejections and concurrent loadSession races', async () => {
    const fence = createSessionSyncFence();
    const key = 'h1::s1';
    const d = createSessionStream();
    d.loaded = true;
    const catching = new Map();

    // 1) Start pre-disconnect catchUp (p1)
    const rpc1 = createDeferred();
    const gen1 = fence.next(key);
    d.syncing = true;
    const p1 = (async () => {
      try {
        const res = await rpc1.promise;
        if (!fence.isCurrent(key, gen1)) return;
        applySnapshotToStream(d, res.events, {
          sinceSeq: 0,
          reset: true,
          authoritative: true,
          clearHistoryBeforeApply: true,
        });
        d.subscribed = true;
      } catch (err) {
        if (!fence.isCurrent(key, gen1)) return;
        d.loaded = false;
        d.subscribed = false;
        d.syncError = String(err);
      } finally {
        if (catching.get(key) === p1) catching.delete(key);
        if (fence.isCurrent(key, gen1)) d.syncing = false;
      }
    })();
    catching.set(key, p1);

    // 2) Host disconnects -> clears catching, invalidates host fence, clears syncing
    catching.delete(key);
    fence.invalidateHost('h1', [key]);
    d.syncing = false;
    d.subscribed = false;
    assert.equal(fence.isCurrent(key, gen1), false);

    // 3) Host reconnects -> launches fresh catchUp (p2) instead of reusing doomed p1
    const rpc2 = createDeferred();
    assert.equal(catching.has(key), false);
    const gen2 = fence.next(key);
    d.syncing = true;
    const p2 = (async () => {
      try {
        const res = await rpc2.promise;
        if (!fence.isCurrent(key, gen2)) return;
        applySnapshotToStream(d, res.events, {
          sinceSeq: 0,
          reset: true,
          authoritative: true,
          clearHistoryBeforeApply: true,
        });
        d.subscribed = true;
        d.syncError = null;
      } finally {
        if (catching.get(key) === p2) catching.delete(key);
        if (fence.isCurrent(key, gen2)) d.syncing = false;
      }
    })();
    catching.set(key, p2);

    // 4) p2 resolves cleanly, then stale p1 rejects with "Host disconnected"
    rpc2.resolve({ events: [userEv(10, 'fresh post-reconnect')] });
    await p2;
    rpc1.reject(new Error('Host disconnected'));
    await p1;

    assert.equal(d.loaded, true);
    assert.equal(d.subscribed, true);
    assert.equal(d.syncError, null);
    assert.equal(d.syncing, false);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [10],
    );

    // 5) Concurrent loadSession(false) vs loadSession(true): slower load cannot clobber newer load or clear loading early
    const load1 = createDeferred();
    const load2 = createDeferred();
    const lGen1 = fence.next(key);
    d.loading = true;
    const lp1 = (async () => {
      try {
        const res = await load1.promise;
        if (!fence.isCurrent(key, lGen1)) return;
        applySnapshotToStream(d, res.events, {
          sinceSeq: 0,
          reset: true,
          authoritative: true,
          clearHistoryBeforeApply: true,
        });
      } finally {
        if (fence.isCurrent(key, lGen1)) d.loading = false;
      }
    })();

    const lGen2 = fence.next(key);
    d.loading = true;
    const lp2 = (async () => {
      try {
        const res = await load2.promise;
        if (!fence.isCurrent(key, lGen2)) return;
        applySnapshotToStream(d, res.events, {
          sinceSeq: 0,
          reset: true,
          authoritative: true,
          clearHistoryBeforeApply: true,
        });
      } finally {
        if (fence.isCurrent(key, lGen2)) d.loading = false;
      }
    })();

    // Older lp1 resolves first -> must NOT clear d.loading or apply stale events
    load1.resolve({ events: [userEv(1, 'stale load1')] });
    await lp1;
    assert.equal(d.loading, true);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [10],
    );

    // Newer lp2 resolves -> applies fresh events and clears d.loading
    load2.resolve({ events: [userEv(20, 'fresh load2')] });
    await lp2;
    assert.equal(d.loading, false);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [20],
    );

    // 6) Evict + recreate same key never collides with prior generation; deleteHost scopes strictly to target host
    const otherKey = 'h2::s1';
    const otherGen = fence.next(otherKey);
    fence.delete(key);
    assert.equal(fence.isCurrent(key, lGen2), false);
    const recreatedGen = fence.next(key);
    assert.ok(recreatedGen > lGen2);
    fence.deleteHost('h1');
    assert.equal(fence.get(key), undefined);
    assert.equal(fence.isCurrent(otherKey, otherGen), true);
  });

  test('resetting userMessages before applySnapshotToStream drops stale prompts and flags reload when hasMore=true', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.userMessages = [
      { seq: 1, ts: 1000, text: 'old 1', images: 0 },
      { seq: 5, ts: 5000, text: 'old 5 (rewound offline)', images: 0 },
    ];
    d.userMessagesLoaded = true;

    // Simulate reset: true, hasMore: true snapshot
    d.hasMore = true;
    d.userMessages = [];
    d.userMessagesLoaded = !d.hasMore;
    applySnapshotToStream(d, [userEv(205, 'new prompt'), textEv(206, 'm1', 'reply')], {
      sinceSeq: 0,
      reset: true,
      authoritative: true,
      clearHistoryBeforeApply: true,
    });

    assert.equal(d.userMessagesLoaded, false);
    assert.deepEqual(
      d.userMessages.map((u) => u.seq),
      [205],
    );
  });

  test('store.ts wires syncGen fencing, disconnect cleanup, session.backlog loaded, and reset userMessages', () => {
    const storeSrc = fs.readFileSync(path.join(APP_SRC, 'store.ts'), 'utf8');
    const streamsSrc = fs.readFileSync(path.join(APP_SRC, 'store/streams.ts'), 'utf8');
    const hostsSrc = fs.readFileSync(path.join(APP_SRC, 'store/hosts.ts'), 'utf8');

    // Shared syncGen fence declared and cleaned up on eviction
    assert.match(streamsSrc, /const syncGen = createSessionSyncFence\(\);/);
    assert.match(streamsSrc, /syncGen\.delete\(key\);/);
    assert.match(hostsSrc, /syncGen\.delete\(key\);/);
    assert.match(hostsSrc, /syncGen\.deleteHost\(hostId\);/);

    // Host disconnect deletes catching entries, bumps syncGen, and clears loading/syncing
    const hostStatusBlock = storeSrc.slice(
      storeSrc.indexOf("case 'host.status':"),
      storeSrc.indexOf("case 'hosts.changed':"),
    );
    assert.match(hostStatusBlock, /catching\.delete\(key\)/);
    assert.match(hostStatusBlock, /syncGen\.invalidateHost\(hostId,\s*sessionData\.keys\(\)\)/);
    assert.match(hostStatusBlock, /if \(d\.loading\)\s*\{\s*d\.loading = false;/);
    assert.match(hostStatusBlock, /if \(d\.syncing\)\s*\{\s*d\.syncing = false;/);

    // loadSession and catchUp both fence RPC response, catch, and finally on syncGen.isCurrent
    const loadBlock = streamsSrc.slice(
      streamsSrc.indexOf('export async function loadSession('),
      streamsSrc.indexOf('function showSyncRetryToast('),
    );
    assert.match(loadBlock, /const myGen = syncGen\.next\(key\);/);
    assert.match(loadBlock, /catching\.delete\(key\);/);
    assert.match(loadBlock, /d\.syncing = false;/);
    assert.match(loadBlock, /if \(clearHistoryBeforeApply\)\s*\{\s*d\.userMessages = \[\];\s*d\.userMessagesLoaded = false;\s*\}/);
    assert.match(loadBlock, /if \(!syncGen\.isCurrent\(key,\s*myGen\)\) return;/);
    assert.match(loadBlock, /if \(syncGen\.isCurrent\(key,\s*myGen\)\)\s*\{\s*d\.loading = false;/);

    const catchBlock = streamsSrc.slice(
      streamsSrc.indexOf('function catchUp('),
      streamsSrc.indexOf('function catchUpHost('),
    );
    assert.match(catchBlock, /const myGen = syncGen\.next\(key\);/);
    assert.match(catchBlock, /if \(!syncGen\.isCurrent\(key,\s*myGen\)\) return;/);
    assert.match(catchBlock, /if \(syncGen\.isCurrent\(key,\s*myGen\) && sessionData\.get\(key\) === d\)\s*\{\s*d\.syncing = false;/);
    assert.match(catchBlock, /d\.userMessages = \[\];\s*d\.userMessagesLoaded = !d\.hasMore;/);
    assert.match(catchBlock, /loadUserMessages\(hostId,\s*sid\)\.catch\(\(\) => \{\}\);/);

    // session.backlog sets d.loaded safely (no hole promotion) and resets userMessages on clearHistoryBeforeApply
    const backlogBlock = storeSrc.slice(
      storeSrc.indexOf("case 'session.backlog':"),
      storeSrc.indexOf("case 'pty.output':"),
    );
    assert.match(backlogBlock, /const prevContiguous = d\.contiguousSeq;/);
    assert.match(
      backlogBlock,
      /if \(p\.reset \|\| sinceSeq === 0 \|\| \(prevContiguous > 0 && sinceSeq <= prevContiguous\)\)\s*\{\s*d\.loaded = true;\s*\}/,
    );
    assert.match(backlogBlock, /d\.userMessages = \[\];\s*d\.userMessagesLoaded = !d\.hasMore;/);
    assert.match(backlogBlock, /loadUserMessages\(hostId,\s*p\.sessionId\)\.catch\(\(\) => \{\}\);/);
  });
});

describe('FS-15: transport.ts guards WebSocket CLOSING race and prevents hung hubCall promises', () => {
  test('stale sock1.onclose rejects only sock1 RPCs and never aborts replacement sock2 or flips status', async () => {
    const { mod, FakeWebSocket, sockets, scheduledTimers } = loadWebTransportHarness();
    const dispatched = [];
    mod.onHubEvent((ev) => dispatched.push(ev));

    // 1) Open sock1 and send RPC #1
    const p1 = mod.hubCall('rpc', { n: 1 });
    assert.equal(sockets.length, 1);
    const sock1 = sockets[0];
    sock1.emitOpen();
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(sock1.sent.length, 1);
    const id1 = JSON.parse(sock1.sent[0]).id;

    // 2) sock1 transitions to CLOSING before onclose fires
    sock1.readyState = FakeWebSocket.CLOSING;

    // 3) New hubCall opens replacement sock2 and sends RPC #2
    const p2 = mod.hubCall('rpc', { n: 2 });
    assert.equal(sockets.length, 2);
    const sock2 = sockets[1];
    sock2.emitOpen();
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(sock2.sent.length, 1);
    const id2 = JSON.parse(sock2.sent[0]).id;
    assert.notEqual(id1, id2);
    assert.equal(mod.transportStatus(), 'open');

    // Late message on superseded sock1 must be ignored
    sock1.emitMessage({ event: { type: 'stale.event' } });
    assert.equal(dispatched.some((e) => e.type === 'stale.event'), false);

    // 4) Stale sock1.onclose fires: rejects p1, keeps sock2 open and p2 alive
    const eventsBefore = dispatched.length;
    const timersBefore = scheduledTimers.length;
    sock1.emitClose();

    await assert.rejects(p1, /connectionClosed/);
    assert.equal(mod.transportStatus(), 'open');
    assert.equal(dispatched.length, eventsBefore);
    assert.equal(scheduledTimers.length, timersBefore);

    // 5) sock2 receives response for RPC #2 and resolves cleanly
    sock2.emitMessage({ id: id2, result: { ok: true, seq: 42 } });
    assert.deepEqual(await p2, { ok: true, seq: 42 });
  });

  test('hubCall rejects promptly if socket closes between connectWeb() and send(), or if send() throws', async () => {
    const { mod, FakeWebSocket, sockets } = loadWebTransportHarness();

    // Open sock1 first
    const initP = mod.initTransport();
    const sock1 = sockets[0];
    sock1.emitOpen();
    await initP;

    // Issue hubCall (suspends at `await connectWeb()`), then close sock1 synchronously before continuation
    const pClosed = mod.hubCall('rpc', { n: 3 });
    sock1.readyState = FakeWebSocket.CLOSED;
    sock1.emitClose();
    await assert.rejects(pClosed, /connectionClosed/);
    assert.equal(sock1.sent.length, 0);

    // Reconnect on sock2 and verify synchronous send() throw rejects cleanly and removes pending entry
    const pThrow = mod.hubCall('rpc', { n: 4 });
    const sock2 = sockets[1];
    sock2.throwOnNextSend = new Error('send boom');
    sock2.emitOpen();
    await assert.rejects(pThrow, /send boom/);

    // Subsequent call on sock2 succeeds without leaked pending state
    const pOk = mod.hubCall('rpc', { n: 5 });
    await Promise.resolve();
    await Promise.resolve();
    const sent = JSON.parse(sock2.sent[0]);
    sock2.emitMessage({ id: sent.id, result: 'ok-5' });
    assert.equal(await pOk, 'ok-5');
  });
});

describe('FS-22: ChatView clears cross-session rewind/scroll state and NoteAiSidePane keys ChatView', () => {
  test('ChatView resets rewindTarget, chatSearchOpen, keepFrom, and autoOlderAfterRewindRef on scrollKey change', () => {
    const chatSrc = fs.readFileSync(path.join(APP_SRC, 'components/ChatView.tsx'), 'utf8');
    const effectStart = chatSrc.indexOf('if (prevScrollKeyRef.current === scrollKey) return;');
    assert.ok(effectStart > 0, 'scrollKey reset effect must exist in ChatView.tsx');
    const effectBlock = chatSrc.slice(effectStart, effectStart + 900);

    assert.match(effectBlock, /setRewindTarget\(null\);/);
    assert.match(effectBlock, /setChatSearchOpen\(false\);/);
    assert.match(effectBlock, /keepFrom\.current = null;/);
    assert.match(effectBlock, /autoOlderAfterRewindRef\.current = '';/);

    // autoOlderAfterRewindRef is scoped by `${scrollKey}:${lastRw.seq}` so effect ordering across unkeyed switches cannot collide
    assert.match(chatSrc, /const autoOlderAfterRewindRef = useRef<string>\(''\);/);
    assert.match(chatSrc, /const rwKey = lastRw \? `\$\{scrollKey \?\? ''\}:\$\{lastRw\.seq\}` : '';/);
    assert.match(chatSrc, /\[events,\s*hasMore,\s*loadingOlder,\s*onLoadOlder,\s*scrollKey\]/);

    // Also guard RewindPopover render and keepFrom layout restore against mismatched scrollKey frame
    assert.match(chatSrc, /rewindTarget && prevScrollKeyRef\.current === scrollKey && hostId && info/);
    assert.match(chatSrc, /if \(keepFrom\.current != null && prevScrollKeyRef\.current === scrollKey\)/);
  });

  test('NoteAiSidePane mounts ChatView with key={skey(activeRef.hostId, activeRef.sessionId)}', () => {
    const paneSrc = fs.readFileSync(path.join(APP_SRC, 'components/notes/NoteAiSidePane.tsx'), 'utf8');
    assert.match(paneSrc, /<ChatView\s+key=\{skey\(activeRef\.hostId,\s*activeRef\.sessionId\)\}/);
  });
});
