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
  isStaleHistoryResponse,
} from '../src/sessionStream.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

// Compile transport.ts once so the 100-seed WebSocket chaos suite stays well under 3s.
const COMPILED_TRANSPORT_JS = ts.transpileModule(
  fs.readFileSync(path.join(APP_SRC, 'transport.ts'), 'utf8'),
  {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
    },
  },
).outputText;

const RETRY_SYSTEM_KEYS = [
  'provider.apiRetry',
  'provider.apiRetryStatus',
  'provider.apiRetryWait',
  'provider.apiRetryStatusWait',
  'provider.safeguardRetry',
  'session.retrying',
  'session.retryingGeneric',
];

function createRng(seed) {
  let state = seed >>> 0;
  const nextU32 = () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return (t ^ (t >>> 14)) >>> 0;
  };
  return {
    nextU32,
    int(min, max) {
      return min + (nextU32() % (max - min + 1));
    },
    bool(prob = 0.5) {
      return nextU32() / 4294967296 < prob;
    },
    pick(items) {
      return items[nextU32() % items.length];
    },
  };
}

function isRetryKey(key) {
  if (!key) return false;
  return (
    key === 'session.retrying' ||
    key === 'session.retryingGeneric' ||
    key.endsWith('.apiRetry') ||
    key.endsWith('.apiRetryStatus') ||
    key.endsWith('.apiRetryWait') ||
    key.endsWith('.apiRetryStatusWait') ||
    key.endsWith('.safeguardRetry')
  );
}

function cloneEvent(ev) {
  if (ev.detail) return { ...ev, detail: { ...ev.detail } };
  if (ev.diffs) return { ...ev, diffs: ev.diffs.map((d) => ({ ...d })) };
  return { ...ev };
}

function hasUserBetween(events, fromSeq, toSeq) {
  if (toSeq <= fromSeq) return false;
  for (let i = events.length - 1; i >= 0; i--) {
    const e = events[i];
    if (e.seq <= fromSeq) break;
    if (e.seq <= toSeq && e.kind === 'user_message') return true;
  }
  return false;
}

function isExpectedSuperseded(kind, afterSeq, events, clearSeq) {
  if (clearSeq > afterSeq) return true;
  for (let i = events.length - 1; i >= 0; i--) {
    const e = events[i];
    if (e.seq <= 0) continue;
    if (e.seq <= afterSeq) break;
    if (kind === 'text' && e.kind === 'assistant_text') return true;
    if (kind === 'thinking' && (e.kind === 'thinking' || e.kind === 'assistant_text')) return true;
    if (e.kind === 'tool_call') return true;
    if (
      e.kind === 'error' ||
      (e.kind === 'system' && isRetryKey(e.detail?.key)) ||
      e.kind === 'turn_end' ||
      e.kind === 'cleared' ||
      e.kind === 'rewound' ||
      e.kind === 'interrupted' ||
      (e.kind === 'status' && (e.status === 'exited' || e.status === 'error'))
    ) {
      return true;
    }
  }
  return false;
}

class DaemonModel {
  constructor() {
    this.lastSeq = 0;
    this.clearSeq = 0;
    this.storedEvents = [];
    this.status = 'idle';
    this.liveText = new Map();
    this.liveThinking = new Map();
    this.clockMs = 10_000;
    this.nextSegId = 1;
    this.turnNo = 0;
  }

  emitPersisted(body) {
    const seq = ++this.lastSeq;
    const ts = (this.clockMs += 100);
    const ev = { ...body, seq, ts };
    if (body.kind === 'cleared') {
      this.clearSeq = seq;
      this.storedEvents = [ev];
      this.liveText.clear();
      this.liveThinking.clear();
      this.status = 'idle';
    } else if (body.kind === 'rewound') {
      this.storedEvents = this.storedEvents.filter((e) => e.seq < body.toSeq);
      this.storedEvents.push(ev);
      this.liveText.clear();
      this.liveThinking.clear();
      this.status = 'idle';
    } else {
      this.storedEvents.push(ev);
      if (body.kind === 'user_message') {
        this.status = 'running';
        this.turnNo++;
      } else if (body.kind === 'thinking') {
        this.liveThinking.clear();
      } else if (body.kind === 'assistant_text' || body.kind === 'tool_call') {
        this.liveText.clear();
        this.liveThinking.clear();
      } else if (body.kind === 'system' && isRetryKey(body.detail?.key)) {
        this.liveText.clear();
        this.liveThinking.clear();
      } else if (body.kind === 'turn_end') {
        this.liveText.clear();
        this.liveThinking.clear();
        this.status = 'idle';
      }
    }
    return cloneEvent(ev);
  }

  emitDelta(kind, rng) {
    if (this.status !== 'running') return null;
    const isThink = kind === 'thinking_delta';
    const map = isThink ? this.liveThinking : this.liveText;
    const ts = (this.clockMs += 10);
    const chunk = `${isThink ? 'th' : 'tx'}${this.nextSegId}-${rng.int(0, 99)} `;
    const entries = [...map.values()];
    if (entries.length > 0 && rng.bool(0.65)) {
      const seg = entries[entries.length - 1];
      seg.seq += 1;
      seg.text += chunk;
      return {
        kind,
        seq: 0,
        ts,
        id: seg.id,
        delta: chunk,
        deltaSeq: seg.seq,
        afterSeq: seg.afterSeq,
      };
    }
    for (const [oldId, oldSeg] of [...map.entries()]) {
      if (!hasUserBetween(this.storedEvents, oldSeg.afterSeq, this.lastSeq)) {
        map.delete(oldId);
      }
    }
    const id = `${isThink ? 't' : 'm'}-${this.nextSegId++}`;
    const seg = {
      id,
      text: chunk,
      seq: 1,
      afterSeq: this.lastSeq,
      startedAt: ts,
    };
    map.set(id, seg);
    return {
      kind,
      seq: 0,
      ts,
      id,
      delta: chunk,
      deltaSeq: 1,
      afterSeq: seg.afterSeq,
    };
  }

  rewindTargets() {
    const out = [];
    for (const e of this.storedEvents) {
      if (e.seq > this.clearSeq && e.kind === 'user_message') out.push(e.seq);
    }
    return out;
  }

  liveSnapshot() {
    return {
      text: [...this.liveText.values()].map((s) => ({ ...s })),
      thinking: [...this.liveThinking.values()].map((s) => ({ ...s })),
    };
  }

  visibleEvents() {
    return this.storedEvents.filter((e) => e.seq > this.clearSeq && e.kind !== 'cleared').map(cloneEvent);
  }

  subscribe(sinceSeq, tail) {
    let events;
    let hasMore = false;
    if (sinceSeq === 0 && tail != null) {
      if (this.storedEvents.length > tail) {
        events = this.storedEvents.slice(this.storedEvents.length - tail).map(cloneEvent);
        hasMore = true;
      } else {
        events = this.storedEvents.map(cloneEvent);
      }
    } else {
      events = this.storedEvents.filter((e) => e.seq > sinceSeq).map(cloneEvent);
    }
    return {
      events,
      hasMore,
      live: this.liveSnapshot(),
      infoStatus: this.status,
      infoLastSeq: this.lastSeq,
    };
  }

  historyBefore(beforeSeq, limit, injectDirtyNoise = false) {
    const older = this.storedEvents.filter((e) => e.seq < beforeSeq);
    let page;
    let hasMore = false;
    if (older.length > limit) {
      page = older.slice(older.length - limit).map(cloneEvent);
      hasMore = true;
    } else {
      page = older.map(cloneEvent);
    }
    if (injectDirtyNoise && page.length > 0) {
      const enriched = [];
      for (const ev of page) {
        if (ev.kind === 'cleared' && ev.seq > 1) {
          enriched.push({
            kind: 'user_message',
            seq: ev.seq - 1,
            ts: Math.max(1, ev.ts - 50),
            text: `dirty-pre-clear-${ev.seq - 1}`,
          });
        } else if (ev.kind === 'rewound' && ev.toSeq < ev.seq && ev.toSeq > this.clearSeq) {
          enriched.push({
            kind: 'user_message',
            seq: ev.toSeq,
            ts: Math.max(1, ev.ts - 50),
            text: `dirty-rewound-${ev.toSeq}`,
          });
        }
        enriched.push(ev);
      }
      page = enriched;
    }
    return { events: page, hasMore };
  }
}

function firstLoadedSeq(d) {
  for (const e of d.events) {
    if (e.seq > 0) return e.seq;
  }
  return null;
}

function assertStreamStepInvariants(d, daemon, ctx) {
  let prevSeq = 0;
  const seen = new Set();
  const rewounds = [];
  for (const e of d.events) {
    assert.ok(e.seq > 0, ctx(`non-positive seq ${e.seq} in d.events`));
    assert.ok(e.seq > d.clearSeq, ctx(`pre-clear seq ${e.seq} <= clearSeq ${d.clearSeq}`));
    assert.notEqual(e.kind, 'cleared', ctx(`cleared marker seq ${e.seq} must not remain in d.events`));
    assert.ok(e.seq > prevSeq, ctx(`d.events out of ascending order: ${e.seq} after ${prevSeq}`));
    assert.equal(seen.has(e.seq), false, ctx(`duplicate seq ${e.seq} in d.events`));
    assert.equal(d.seqs.has(e.seq), true, ctx(`d.seqs missing seq ${e.seq} present in d.events`));
    seen.add(e.seq);
    prevSeq = e.seq;
    if (e.kind === 'rewound') rewounds.push(e);
  }
  for (const rw of rewounds) {
    for (const e of d.events) {
      const truncated = e.seq >= rw.toSeq && e.seq < rw.seq;
      assert.equal(
        truncated,
        false,
        ctx(`event seq ${e.seq} should have been truncated by rewound(${rw.seq}, toSeq=${rw.toSeq})`),
      );
    }
  }
  assert.ok(d.contiguousSeq <= d.maxSeq, ctx(`contiguousSeq ${d.contiguousSeq} > maxSeq ${d.maxSeq}`));
  assert.ok(d.clearSeq <= d.maxSeq, ctx(`clearSeq ${d.clearSeq} > maxSeq ${d.maxSeq}`));
  assert.ok(d.maxSeq <= daemon.lastSeq, ctx(`maxSeq ${d.maxSeq} > daemon.lastSeq ${daemon.lastSeq}`));
  assert.ok(d.clearSeq <= daemon.clearSeq, ctx(`clearSeq ${d.clearSeq} > daemon.clearSeq ${daemon.clearSeq}`));

  let prevUmSeq = 0;
  for (const u of d.userMessages) {
    assert.ok(u.seq > d.clearSeq, ctx(`userMessage seq ${u.seq} <= clearSeq ${d.clearSeq}`));
    assert.ok(u.seq > prevUmSeq, ctx(`userMessages not strictly sorted: ${u.seq} after ${prevUmSeq}`));
    prevUmSeq = u.seq;
  }
}

function snapshotClientState(d) {
  return {
    loaded: d.loaded,
    loading: d.loading,
    syncing: d.syncing,
    subscribed: d.subscribed,
    syncError: d.syncError,
    contiguousSeq: d.contiguousSeq,
    maxSeq: d.maxSeq,
    clearSeq: d.clearSeq,
    resetEpoch: d.resetEpoch,
    hasMore: d.hasMore,
    eventSeqs: d.events.map((e) => e.seq),
  };
}

function createWebTransportHarness() {
  const sockets = [];
  const scheduledTimers = [];

  class FakeWebSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;

    constructor(url) {
      this.url = url;
      this.id = sockets.length;
      this.readyState = FakeWebSocket.CONNECTING;
      this.sent = [];
      this.answeredIds = new Set();
      this.closed = false;
      this.openEmitted = false;
      this.closeEmitted = false;
      this.errorWhileConnecting = false;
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
      this.openEmitted = true;
      this.readyState = FakeWebSocket.OPEN;
      this.onopen?.();
    }

    emitError() {
      if (this.readyState === FakeWebSocket.CONNECTING) {
        this.errorWhileConnecting = true;
      }
      this.onerror?.();
    }

    emitClose() {
      this.closeEmitted = true;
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
    scheduledTimers.push({ id, fn, ms, cleared: false, fired: false });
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
    COMPILED_TRANSPORT_JS,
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

async function flushMicrotasks(ticks = 6) {
  for (let i = 0; i < ticks; i++) {
    await Promise.resolve();
  }
}

describe('Rewind contiguousSeq gap-masking regressions', () => {
  test('live rewound on empty loaded stream never jumps contiguousSeq over dropped prefix before toSeq', () => {
    const d = createSessionStream();
    d.loaded = true;

    // Events 1..4 were dropped; daemon rewound to toSeq=3 and emitted rewound(5).
    const res = applyEventsToStream(d, [
      { kind: 'rewound', seq: 5, ts: 5000, toSeq: 3, turn: 2, filesRestored: false },
    ]);
    assert.equal(d.contiguousSeq, 0);
    assert.equal(res.gapDetected, true);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [5],
    );

    // Incremental catch-up from contiguousSeq=0 recovers events 1..2 and advances cleanly to 5.
    const catchRes = applyEventsToStream(
      d,
      [
        { kind: 'user_message', seq: 1, ts: 1000, text: 'turn 1' },
        { kind: 'assistant_text', seq: 2, ts: 2000, id: 'a1', text: 'ans 1' },
        { kind: 'rewound', seq: 5, ts: 5000, toSeq: 3, turn: 2, filesRestored: false },
      ],
      { authoritative: true, sinceSeq: 0 },
    );
    assert.equal(catchRes.gapDetected, false);
    assert.equal(d.contiguousSeq, 5);
    assert.equal(d.maxSeq, 5);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [1, 2, 5],
    );
  });

  test('post-clear live rewound preserves gap detection when events between clearSeq and toSeq were dropped', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(d, [{ kind: 'cleared', seq: 1, ts: 1000 }]);
    assert.equal(d.clearSeq, 1);
    assert.equal(d.contiguousSeq, 1);

    // Case 1: dropped 2..5 and received live rewound(6, toSeq=4) directly on empty post-clear list.
    const r1 = applyEventsToStream(d, [
      { kind: 'rewound', seq: 6, ts: 6000, toSeq: 4, turn: 2, filesRestored: false },
    ]);
    assert.equal(d.contiguousSeq, 1);
    assert.equal(r1.gapDetected, true);

    const catchRes = applyEventsToStream(
      d,
      [
        { kind: 'user_message', seq: 2, ts: 2000, text: 'kept u' },
        { kind: 'assistant_text', seq: 3, ts: 3000, id: 'a2', text: 'kept a' },
        { kind: 'rewound', seq: 6, ts: 6000, toSeq: 4, turn: 2, filesRestored: false },
      ],
      { authoritative: true, sinceSeq: 1 },
    );
    assert.equal(catchRes.gapDetected, false);
    assert.equal(d.contiguousSeq, 6);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [2, 3, 6],
    );

    // Case 2: dropped 2..3, received 4..5 (gap), then received live rewound(6, toSeq=4) stripping 4..5.
    const d2 = createSessionStream();
    d2.loaded = true;
    applyEventsToStream(d2, [{ kind: 'cleared', seq: 1, ts: 1000 }]);
    applyEventsToStream(d2, [
      { kind: 'user_message', seq: 4, ts: 4000, text: 'u2' },
      { kind: 'assistant_text', seq: 5, ts: 5000, id: 'a4', text: 'a2' },
    ]);
    assert.equal(d2.contiguousSeq, 1);
    const r2 = applyEventsToStream(d2, [
      { kind: 'rewound', seq: 6, ts: 6000, toSeq: 4, turn: 2, filesRestored: false },
    ]);
    assert.equal(d2.contiguousSeq, 1);
    assert.equal(r2.gapDetected, true);

    // Case 3: when toSeq === clearSeq + 1 (nothing between clearSeq and toSeq), bridge advances cleanly.
    const d3 = createSessionStream();
    d3.loaded = true;
    applyEventsToStream(d3, [{ kind: 'cleared', seq: 1, ts: 1000 }]);
    const r3 = applyEventsToStream(d3, [
      { kind: 'rewound', seq: 4, ts: 4000, toSeq: 2, turn: 1, filesRestored: false },
    ]);
    assert.equal(d3.contiguousSeq, 4);
    assert.equal(r3.gapDetected, false);
  });

  test('multi-rewind live batch bridges contiguous intervening events and stops at genuine mid-batch gaps', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(d, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'u1' }], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });

    const ok = applyEventsToStream(d, [
      { kind: 'assistant_text', seq: 2, ts: 2000, id: 'a1', text: 't1' },
      { kind: 'rewound', seq: 5, ts: 5000, toSeq: 3, turn: 2, filesRestored: false },
      { kind: 'user_message', seq: 6, ts: 6000, text: 'u2' },
      { kind: 'rewound', seq: 9, ts: 9000, toSeq: 7, turn: 3, filesRestored: false },
      { kind: 'user_message', seq: 10, ts: 10000, text: 'u3' },
    ]);
    assert.equal(ok.gapDetected, false);
    assert.equal(d.contiguousSeq, 10);
    assert.deepEqual(
      d.events.map((e) => e.seq),
      [1, 2, 5, 6, 9, 10],
    );

    const gapped = createSessionStream();
    gapped.loaded = true;
    applyEventsToStream(gapped, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'u1' }], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    const gapRes = applyEventsToStream(gapped, [
      { kind: 'assistant_text', seq: 2, ts: 2000, id: 'a1', text: 't1' },
      { kind: 'rewound', seq: 5, ts: 5000, toSeq: 3, turn: 2, filesRestored: false },
      // seq 6 is missing before toSeq=7
      { kind: 'rewound', seq: 9, ts: 9000, toSeq: 7, turn: 3, filesRestored: false },
    ]);
    assert.equal(gapped.contiguousSeq, 5);
    assert.equal(gapRes.gapDetected, true);
  });
});

describe('Invariant 5: model-based stream reconciliation convergence chaos suite (200 seeds x 50 ops)', () => {
  test('converges 1:1 with authoritative DaemonModel across gaps, rewinds, clears, historical pages, retries, and fenced disconnects', () => {
    const SEEDS = 200;
    const OPS_PER_SEED = 50;
    const stats = {
      historicalClearWhileLive: 0,
      historicalRewindWhileLive: 0,
      unlabeledHistoricalMarkerWhileLive: 0,
      retryClearedLive: 0,
      staleFencedBlocked: 0,
      staleIdlePreservedLive: 0,
      backlogHoleNonPromote: 0,
      liveDrops: 0,
      delayedDeliveries: 0,
    };

    for (let seed = 1; seed <= SEEDS; seed++) {
      const rng = createRng(seed * 2654435761);
      const daemon = new DaemonModel();
      const d = createSessionStream();
      const fence = createSessionSyncFence();
      const hostId = 'h1';
      const sid = `s-${seed}`;
      const key = `${hostId}::${sid}`;
      const trace = [];
      const inFlightRpcs = [];
      let delayedLive = [];

      const ctx = (msg) => `seed=${seed} ${msg}\ntrace=[${trace.join(', ')}]`;

      // Seed initial state on ~half the runs as already loaded (empty or with 1 turn), half starting cold.
      if (rng.bool(0.5)) {
        d.loaded = true;
        d.subscribed = true;
      }

      const pruneDelayedBelow = (minSeq) => {
        if (minSeq == null || minSeq <= 0) return;
        delayedLive = delayedLive.filter((ev) => ev.seq === 0 || ev.seq >= minSeq);
      };

      const deliverLivePersisted = (ev, label) => {
        const mode = rng.int(0, 9);
        if (mode <= 5) {
          // Deliver immediately (occasionally duplicated).
          const batch = mode === 5 ? [ev, cloneEvent(ev)] : [ev];
          applyEventsToStream(d, batch);
          trace.push(`${label}:live(${ev.seq})`);
        } else if (mode <= 7) {
          // Drop on wire to create a sequence gap.
          stats.liveDrops++;
          trace.push(`${label}:drop(${ev.seq})`);
        } else {
          // Delay for later out-of-order/duplicate delivery.
          delayedLive.push(ev);
          trace.push(`${label}:delay(${ev.seq})`);
        }
      };

      const deliverLiveDelta = (deltaEv, label) => {
        const mode = rng.int(0, 9);
        if (mode <= 6) {
          applyEventsToStream(d, [deltaEv]);
          trace.push(`${label}:live`);
        } else if (mode === 7) {
          trace.push(`${label}:drop`);
        } else {
          delayedLive.push(deltaEv);
          trace.push(`${label}:delay`);
        }
      };

      const runLoadOlder = (forceUnlabeled = null, requireLive = false) => {
        if (!d.loaded || d.loading || !d.hasMore) return false;
        const first = firstLoadedSeq(d);
        if (first == null) return false;

        // If requested, ensure active live text + thinking exist at current daemon tip before paging history.
        if (requireLive && (d.live.size === 0 || d.liveThinking.size === 0)) {
          if (daemon.status !== 'running') {
            const u = daemon.emitPersisted({ kind: 'user_message', text: `live-anchor-${trace.length}` });
            applyEventsToStream(d, [u]);
          }
          const td = daemon.emitDelta('assistant_delta', rng);
          const th = daemon.emitDelta('thinking_delta', rng);
          if (td) applyEventsToStream(d, [td]);
          if (th) applyEventsToStream(d, [th]);
        }

        const prevMinSeq = firstLoadedSeq(d);
        if (prevMinSeq == null) return false;
        const limit = rng.int(1, 5);
        const dirty = rng.bool(0.5);
        const clearBefore = d.clearSeq;
        const epochBefore = d.resetEpoch;
        const { events: page, hasMore } = daemon.historyBefore(prevMinSeq, limit, dirty);
        if (page.length === 0) {
          d.hasMore = false;
          trace.push(`loadOlder(empty)`);
          return true;
        }

        const hasClear = page.some((e) => e.kind === 'cleared');
        const hasRewind = page.some((e) => e.kind === 'rewound');
        const useHistorical = forceUnlabeled === null ? rng.bool(0.5) : !forceUnlabeled;

        // Snapshot active live entries belonging to the current stream window (afterSeq >= prevMinSeq).
        const activeLiveText = new Map();
        for (const [id, text] of d.live) {
          const meta = d.liveMeta.get(id);
          if (meta && meta.afterSeq >= prevMinSeq) activeLiveText.set(id, text);
        }
        const activeLiveThinking = new Map();
        for (const [id, text] of d.liveThinking) {
          const meta = d.liveThinkingMeta.get(id);
          if (meta && meta.afterSeq >= prevMinSeq) activeLiveThinking.set(id, text);
        }

        let clearCalls = 0;
        let rewindCalls = 0;
        if (!isStaleHistoryResponse(d, clearBefore, epochBefore)) {
          d.hasMore = !!hasMore;
          const opts = {
            onClear: () => {
              clearCalls++;
            },
            onRewind: () => {
              rewindCalls++;
            },
          };
          if (useHistorical) opts.historical = true;
          applyEventsToStream(d, page, opts);
        }

        assert.equal(clearCalls, 0, ctx(`historical loadOlder(hist=${useHistorical}) fired onClear`));
        assert.equal(rewindCalls, 0, ctx(`historical loadOlder(hist=${useHistorical}) fired onRewind`));
        assert.equal(
          d.resetEpoch,
          epochBefore,
          ctx(`historical loadOlder(hist=${useHistorical}) bumped resetEpoch`),
        );
        for (const [id, text] of activeLiveText) {
          assert.equal(
            d.live.get(id),
            text,
            ctx(`historical loadOlder(hist=${useHistorical}) wiped/altered live text ${id}`),
          );
        }
        for (const [id, text] of activeLiveThinking) {
          assert.equal(
            d.liveThinking.get(id),
            text,
            ctx(`historical loadOlder(hist=${useHistorical}) wiped/altered liveThinking ${id}`),
          );
        }

        if (activeLiveText.size > 0 || activeLiveThinking.size > 0) {
          if (hasClear) stats.historicalClearWhileLive++;
          if (hasRewind) stats.historicalRewindWhileLive++;
          if (!useHistorical && (hasClear || hasRewind)) stats.unlabeledHistoricalMarkerWhileLive++;
        }
        trace.push(
          `loadOlder(before=${prevMinSeq},n=${page.length},hist=${useHistorical},clr=${hasClear},rw=${hasRewind})`,
        );
        return true;
      };

      const startLoadSession = (force, customTail = null) => {
        if (!force && d.loaded) {
          return startCatchUp();
        }
        const gen = fence.next(key);
        d.loading = true;
        d.syncing = false;
        d.syncError = null;
        const clearBefore = d.clearSeq;
        const tail = customTail ?? (rng.bool(0.6) ? rng.int(1, 4) : 200);
        const snap = daemon.subscribe(0, tail);
        let snapMax = 0;
        for (const e of snap.events) if (e.seq > snapMax) snapMax = e.seq;
        let staleIdleInjected = false;
        if (
          snap.infoStatus === 'running' &&
          snapMax > 0 &&
          (snap.live.text.length > 0 || snap.live.thinking.length > 0) &&
          rng.bool(0.55)
        ) {
          snap.infoStatus = 'idle';
          snap.infoLastSeq = snapMax - 1;
          staleIdleInjected = true;
        }
        inFlightRpcs.push({
          kind: 'loadSession',
          gen,
          force,
          reset: true,
          sinceSeq: 0,
          clearBefore,
          snap,
          staleIdleInjected,
        });
        trace.push(`startLoad(gen=${gen},force=${force},tail=${tail},staleIdle=${staleIdleInjected})`);
        return true;
      };

      const startCatchUp = () => {
        if (!d.loaded || d.loading || d.syncing) return false;
        const gen = fence.next(key);
        d.syncing = true;
        d.syncError = null;
        const sinceSeq = d.contiguousSeq;
        const clearBefore = d.clearSeq;
        const reset = rng.bool(0.35);
        const tail = reset ? (rng.bool(0.65) ? rng.int(1, 4) : 200) : null;
        const snap = reset ? daemon.subscribe(0, tail) : daemon.subscribe(sinceSeq, null);
        let snapMax = 0;
        for (const e of snap.events) if (e.seq > snapMax) snapMax = e.seq;
        let staleIdleInjected = false;
        if (
          snap.infoStatus === 'running' &&
          snapMax > 0 &&
          (snap.live.text.length > 0 || snap.live.thinking.length > 0) &&
          rng.bool(0.55)
        ) {
          snap.infoStatus = 'idle';
          snap.infoLastSeq = snapMax - 1;
          staleIdleInjected = true;
        }
        inFlightRpcs.push({
          kind: 'catchUp',
          gen,
          reset,
          sinceSeq,
          clearBefore,
          snap,
          staleIdleInjected,
        });
        trace.push(`startCatchUp(gen=${gen},since=${sinceSeq},reset=${reset},staleIdle=${staleIdleInjected})`);
        return true;
      };

      const doDisconnect = () => {
        fence.invalidateHost(hostId, [key]);
        d.pendingLiveDeltas = [];
        d.loading = false;
        d.syncing = false;
        d.subscribed = false;
        d.syncError = null;
        // Live wire events on the dropped socket do not survive disconnect.
        delayedLive = [];
        trace.push('disconnect');
      };

      const settleRpcAt = (idx, mode) => {
        const [rpc] = inFlightRpcs.splice(idx, 1);
        const before = snapshotClientState(d);
        const current = fence.isCurrent(key, rpc.gen);

        if (!current) {
          // Stale pre-disconnect or superseded RPC must be a complete no-op on both resolve and reject.
          stats.staleFencedBlocked++;
          trace.push(`settleStale(${rpc.kind},gen=${rpc.gen},${mode})`);
          const after = snapshotClientState(d);
          assert.deepEqual(after, before, ctx(`stale ${rpc.kind} gen=${rpc.gen} (${mode}) mutated client state`));
          return;
        }

        if (mode === 'reject') {
          d.pendingLiveDeltas = [];
          if (rpc.kind === 'loadSession') {
            d.syncError = 'loadSession failed';
            d.loading = false;
          } else {
            d.loaded = false;
            d.subscribed = false;
            d.syncError = 'catchUp failed';
            d.syncing = false;
          }
          trace.push(`settle(${rpc.kind},gen=${rpc.gen},reject)`);
          return;
        }

        if (rpc.kind === 'loadSession') {
          const clearedDuringLoad = d.clearSeq > rpc.clearBefore;
          const clearHistoryBeforeApply = (rpc.force || rpc.reset || !d.loaded) && !clearedDuringLoad;
          if (clearHistoryBeforeApply) {
            d.userMessages = [];
            d.userMessagesLoaded = false;
          }
          if (rpc.force && !clearedDuringLoad) {
            d.clearSeq = 0;
          }
          d.hasMore = clearedDuringLoad ? false : !!rpc.snap.hasMore;
          applySnapshotToStream(d, rpc.snap.events, {
            authoritative: !clearedDuringLoad,
            sinceSeq: 0,
            reset: true,
            clearHistoryBeforeApply,
            live: rpc.snap.live,
            infoStatus: rpc.snap.infoStatus,
            infoLastSeq: rpc.snap.infoLastSeq,
          });
          d.loaded = true;
          d.subscribed = true;
          d.syncError = null;
          if (!d.hasMore) d.userMessagesLoaded = true;
          d.loading = false;
          if (clearHistoryBeforeApply && d.hasMore) pruneDelayedBelow(firstLoadedSeq(d));

          if (rpc.staleIdleInjected && !clearedDuringLoad) {
            const liveTextSurvives = rpc.snap.live.text.some(
              (s) => !isExpectedSuperseded('text', s.afterSeq ?? 0, d.events, d.clearSeq),
            );
            const liveThinkSurvives = rpc.snap.live.thinking.some(
              (s) => !isExpectedSuperseded('thinking', s.afterSeq ?? 0, d.events, d.clearSeq),
            );
            if (liveTextSurvives) {
              assert.ok(d.live.size > 0, ctx(`stale infoStatus=idle wiped active live text on loadSession`));
              stats.staleIdlePreservedLive++;
            }
            if (liveThinkSurvives) {
              assert.ok(d.liveThinking.size > 0, ctx(`stale infoStatus=idle wiped active liveThinking on loadSession`));
              stats.staleIdlePreservedLive++;
            }
          }
        } else {
          const sameClear = d.clearSeq === rpc.clearBefore;
          const clearHistoryBeforeApply = rpc.reset && sameClear;
          if (clearHistoryBeforeApply) {
            d.hasMore = !!rpc.snap.hasMore;
            d.userMessages = [];
            d.userMessagesLoaded = !d.hasMore;
          }
          applySnapshotToStream(d, rpc.snap.events, {
            authoritative: sameClear,
            sinceSeq: rpc.sinceSeq,
            reset: rpc.reset,
            clearHistoryBeforeApply,
            live: rpc.snap.live,
            infoStatus: rpc.snap.infoStatus,
            infoLastSeq: rpc.snap.infoLastSeq,
          });
          if (clearHistoryBeforeApply && !d.hasMore) d.userMessagesLoaded = true;
          d.subscribed = true;
          d.syncError = null;
          d.syncing = false;
          if (clearHistoryBeforeApply && d.hasMore) pruneDelayedBelow(firstLoadedSeq(d));

          if (rpc.staleIdleInjected && sameClear) {
            const liveTextSurvives = rpc.snap.live.text.some(
              (s) => !isExpectedSuperseded('text', s.afterSeq ?? 0, d.events, d.clearSeq),
            );
            const liveThinkSurvives = rpc.snap.live.thinking.some(
              (s) => !isExpectedSuperseded('thinking', s.afterSeq ?? 0, d.events, d.clearSeq),
            );
            if (liveTextSurvives) {
              assert.ok(d.live.size > 0, ctx(`stale infoStatus=idle wiped active live text on catchUp`));
              stats.staleIdlePreservedLive++;
            }
            if (liveThinkSurvives) {
              assert.ok(d.liveThinking.size > 0, ctx(`stale infoStatus=idle wiped active liveThinking on catchUp`));
              stats.staleIdlePreservedLive++;
            }
          }
        }
        trace.push(`settle(${rpc.kind},gen=${rpc.gen},resolve)`);
      };

      const deliverSessionBacklog = () => {
        const reset = rng.bool(0.5);
        if (reset) {
          // A reset session.backlog arrives after a reconnect cycle that invalidates pre-disconnect RPCs.
          fence.invalidateHost(hostId, [key]);
          d.loading = false;
          d.syncing = false;
        }
        const prevContiguous = d.contiguousSeq;
        const wasLoaded = d.loaded;
        let sinceSeq;
        let snap;
        if (reset) {
          sinceSeq = 0;
          const tail = rng.bool(0.65) ? rng.int(1, 4) : 200;
          snap = daemon.subscribe(0, tail);
        } else {
          // Sometimes deliver a non-reset backlog with a hole (sinceSeq > prevContiguous) to test no-hole-promotion.
          if (daemon.lastSeq > prevContiguous + 1 && rng.bool(0.4)) {
            sinceSeq = rng.int(prevContiguous + 1, daemon.lastSeq);
          } else {
            sinceSeq = prevContiguous;
          }
          snap = daemon.subscribe(sinceSeq, null);
        }

        const clearHistoryBeforeApply = reset;
        if (clearHistoryBeforeApply) {
          d.hasMore = !!snap.hasMore;
          d.userMessages = [];
          d.userMessagesLoaded = !d.hasMore;
        }
        applySnapshotToStream(d, snap.events, {
          authoritative: true,
          sinceSeq,
          reset,
          clearHistoryBeforeApply,
          live: snap.live,
          infoStatus: snap.infoStatus,
          infoLastSeq: snap.infoLastSeq,
        });
        if (reset || sinceSeq === 0 || (prevContiguous > 0 && sinceSeq <= prevContiguous)) {
          d.loaded = true;
        } else if (!wasLoaded) {
          assert.equal(d.loaded, false, ctx(`non-reset backlog with hole sinceSeq=${sinceSeq} promoted d.loaded`));
          stats.backlogHoleNonPromote++;
        } else if (sinceSeq > prevContiguous && snap.events.length > 0 && !snap.events.some((e) => e.kind === 'cleared')) {
          stats.backlogHoleNonPromote++;
        }
        if (clearHistoryBeforeApply && !d.hasMore) d.userMessagesLoaded = true;
        d.subscribed = true;
        d.syncError = null;
        if (clearHistoryBeforeApply && d.hasMore) pruneDelayedBelow(firstLoadedSeq(d));
        trace.push(`backlog(reset=${reset},since=${sinceSeq},hasMore=${d.hasMore})`);
      };

      // Main 50-op randomized chaos loop
      for (let op = 0; op < OPS_PER_SEED; op++) {
        const roll = rng.int(0, 99);

        if (roll < 14) {
          // User message (starts or steers turn)
          const ev = daemon.emitPersisted({ kind: 'user_message', text: `u-${seed}-${op}` });
          deliverLivePersisted(ev, 'user');
        } else if (roll < 24) {
          // Streaming delta (assistant_delta or thinking_delta)
          if (daemon.status !== 'running') {
            const u = daemon.emitPersisted({ kind: 'user_message', text: `u-auto-${op}` });
            deliverLivePersisted(u, 'user');
          }
          const deltaKind = rng.bool(0.55) ? 'assistant_delta' : 'thinking_delta';
          const deltaEv = daemon.emitDelta(deltaKind, rng);
          if (deltaEv) deliverLiveDelta(deltaEv, deltaKind === 'assistant_delta' ? 'aDelta' : 'tDelta');
        } else if (roll < 33) {
          // Assistant text or thinking persisted event
          if (rng.bool(0.6)) {
            const ev = daemon.emitPersisted({
              kind: 'assistant_text',
              id: `at-${op}`,
              text: `reply-${op}`,
            });
            deliverLivePersisted(ev, 'aText');
          } else {
            const ev = daemon.emitPersisted({
              kind: 'thinking',
              id: `th-${op}`,
              text: `thought-${op}`,
            });
            deliverLivePersisted(ev, 'think');
          }
        } else if (roll < 42) {
          // Tool call or tool result
          if (rng.bool(0.55)) {
            const ev = daemon.emitPersisted({
              kind: 'tool_call',
              id: `tc-${op}`,
              name: 'read_file',
              title: 'Read',
              diffs: rng.bool(0.3) ? [{ path: 'a.ts', unified: '+1' }] : undefined,
            });
            deliverLivePersisted(ev, 'toolCall');
          } else {
            const ev = daemon.emitPersisted({
              kind: 'tool_result',
              id: `tc-${op}`,
              output: 'ok',
              isError: false,
            });
            deliverLivePersisted(ev, 'toolRes');
          }
        } else if (roll < 49) {
          // Turn end
          const ev = daemon.emitPersisted({ kind: 'turn_end', stopReason: 'end_turn' });
          deliverLivePersisted(ev, 'turnEnd');
        } else if (roll < 57) {
          // Retry system notice (must always clear pre-retry live text & thinking buffers)
          if (daemon.status === 'running' && d.live.size === 0 && rng.bool(0.6)) {
            const td = daemon.emitDelta('assistant_delta', rng);
            const th = daemon.emitDelta('thinking_delta', rng);
            if (td) applyEventsToStream(d, [td]);
            if (th) applyEventsToStream(d, [th]);
          }
          const isRetry = rng.bool(0.8);
          const detailKey = isRetry ? rng.pick(RETRY_SYSTEM_KEYS) : 'provider.notice';
          const ev = daemon.emitPersisted({
            kind: 'system',
            text: isRetry ? 'Retrying request...' : 'Informational notice',
            detail: { key: detailKey },
          });
          if (isRetry) {
            const hadLiveBefore = d.live.size > 0 || d.liveThinking.size > 0;
            // Deliver immediately most of the time to directly check step invariant; occasionally drop.
            if (rng.bool(0.85)) {
              applyEventsToStream(d, [ev]);
              for (const [id, meta] of d.liveMeta) {
                assert.ok(
                  meta.afterSeq >= ev.seq,
                  ctx(`retry notice ${detailKey} at seq=${ev.seq} failed to clear pre-retry live ${id} (afterSeq=${meta.afterSeq})`),
                );
              }
              for (const [id, meta] of d.liveThinkingMeta) {
                assert.ok(
                  meta.afterSeq >= ev.seq,
                  ctx(`retry notice ${detailKey} at seq=${ev.seq} failed to clear pre-retry liveThinking ${id} (afterSeq=${meta.afterSeq})`),
                );
              }
              assert.equal(d.live.size, 0, ctx(`retry notice ${detailKey} left stale live text`));
              assert.equal(d.liveThinking.size, 0, ctx(`retry notice ${detailKey} left stale liveThinking`));
              if (hadLiveBefore) stats.retryClearedLive++;
              trace.push(`retry(${detailKey},seq=${ev.seq})`);
            } else {
              stats.liveDrops++;
              trace.push(`retryDrop(${detailKey},seq=${ev.seq})`);
            }
          } else {
            const liveBefore = new Map(d.live);
            applyEventsToStream(d, [ev]);
            for (const [id, text] of liveBefore) {
              assert.equal(d.live.get(id), text, ctx(`non-retry notice ${detailKey} wiped live text ${id}`));
            }
            trace.push(`notice(${detailKey},seq=${ev.seq})`);
          }
        } else if (roll < 63) {
          // Cleared
          const ev = daemon.emitPersisted({ kind: 'cleared' });
          deliverLivePersisted(ev, 'cleared');
        } else if (roll < 70) {
          // Rewound (only when at least one user_message exists after clearSeq)
          const targets = daemon.rewindTargets();
          if (targets.length > 0) {
            const toSeq = rng.pick(targets);
            const ev = daemon.emitPersisted({
              kind: 'rewound',
              toSeq,
              turn: Math.max(1, daemon.turnNo),
              filesRestored: false,
            });
            deliverLivePersisted(ev, `rewound(to=${toSeq})`);
          } else {
            const ev = daemon.emitPersisted({ kind: 'user_message', text: `u-rw-seed-${op}` });
            deliverLivePersisted(ev, 'user');
          }
        } else if (roll < 77) {
          // Deliver a delayed/out-of-order/duplicated live event if any exist
          if (delayedLive.length > 0) {
            const idx = rng.int(0, delayedLive.length - 1);
            const ev = delayedLive.splice(idx, 1)[0];
            const minSeq = firstLoadedSeq(d);
            if (!(d.hasMore && minSeq != null && ev.seq > 0 && ev.seq < minSeq)) {
              const dup = rng.bool(0.35);
              applyEventsToStream(d, dup ? [ev, cloneEvent(ev)] : [ev]);
              stats.delayedDeliveries++;
              trace.push(`flushDelayed(seq=${ev.seq},kind=${ev.kind},dup=${dup})`);
            }
          }
        } else if (roll < 84) {
          // Historical loadOlder while live stream is active (explicitly exercise both {historical:true} and unlabeled)
          if (!d.hasMore && daemon.storedEvents.length >= 2 && d.loaded && !d.loading && !d.syncing) {
            // Trigger a small tail reload first so hasMore becomes true and earlier cleared/rewound markers sit behind prevMinSeq.
            startLoadSession(true, rng.int(1, Math.min(3, daemon.storedEvents.length - 1)));
            settleRpcAt(inFlightRpcs.length - 1, 'resolve');
          }
          runLoadOlder(null, true);
        } else if (roll < 89) {
          // Start loadSession (force true/false) or catchUp
          if (rng.bool(0.5)) {
            startLoadSession(rng.bool(0.5));
          } else {
            startCatchUp();
          }
        } else if (roll < 93) {
          // Host disconnect (invalidates sync fence; leaves pre-disconnect RPCs in flight)
          doDisconnect();
        } else if (roll < 97) {
          // Settle a random in-flight RPC (resolve or reject — including stale pre-disconnect ones!)
          if (inFlightRpcs.length > 0) {
            const idx = rng.int(0, inFlightRpcs.length - 1);
            const mode = rng.bool(0.6) ? 'resolve' : 'reject';
            settleRpcAt(idx, mode);
          } else {
            startLoadSession(false);
          }
        } else {
          // Unsolicited session.backlog push
          deliverSessionBacklog();
        }

        assertStreamStepInvariants(d, daemon, ctx);
      }

      // Quiescent convergence phase:
      // 1. Disconnect to invalidate any dangling in-flight RPCs, then settle all stale pre-disconnect RPCs
      //    (asserting none of them can mutate state or flip loaded/loading/syncing).
      if (inFlightRpcs.length > 0) {
        doDisconnect();
        while (inFlightRpcs.length > 0) {
          settleRpcAt(0, rng.bool(0.5) ? 'reject' : 'resolve');
          assertStreamStepInvariants(d, daemon, ctx);
        }
      }

      // 2. Run clean reconnect/catch-up sync against the quiescent daemon:
      //    - Cold/unloaded streams run loadSession(false);
      //    - Loaded streams run incremental catchUp(sinceSeq = d.contiguousSeq).
      if (!d.loaded) {
        const gen = fence.next(key);
        d.loading = true;
        d.syncError = null;
        const snap = daemon.subscribe(0, 6);
        inFlightRpcs.push({
          kind: 'loadSession',
          gen,
          force: false,
          reset: true,
          sinceSeq: 0,
          clearBefore: d.clearSeq,
          snap,
          staleIdleInjected: false,
        });
        settleRpcAt(inFlightRpcs.length - 1, 'resolve');
      } else {
        const gen = fence.next(key);
        d.syncing = true;
        d.syncError = null;
        const sinceSeq = d.contiguousSeq;
        const snap = daemon.subscribe(sinceSeq, null);
        inFlightRpcs.push({
          kind: 'catchUp',
          gen,
          reset: false,
          sinceSeq,
          clearBefore: d.clearSeq,
          snap,
          staleIdleInjected: false,
        });
        settleRpcAt(inFlightRpcs.length - 1, 'resolve');
      }

      // 3. Page any remaining older history until !d.hasMore.
      let pageGuard = 0;
      const maxPages = daemon.lastSeq + 10;
      while (d.hasMore) {
        pageGuard++;
        assert.ok(pageGuard <= maxPages, ctx(`loadOlder convergence loop exceeded ${maxPages} pages`));
        const prevMinSeq = firstLoadedSeq(d);
        if (prevMinSeq == null) {
          d.hasMore = false;
          break;
        }
        const { events: page, hasMore } = daemon.historyBefore(prevMinSeq, 4, false);
        d.hasMore = !!hasMore;
        applyEventsToStream(d, page, { historical: true });
        assertStreamStepInvariants(d, daemon, ctx);
      }

      // 4. Final convergence assertions!
      const expected = daemon.visibleEvents();
      assert.equal(d.loaded, true, ctx('final d.loaded must be true'));
      assert.equal(d.loading, false, ctx('final d.loading must be false'));
      assert.equal(d.syncing, false, ctx('final d.syncing must be false'));
      assert.equal(d.syncError, null, ctx('final d.syncError must be null'));
      assert.equal(d.hasMore, false, ctx('final d.hasMore must be false'));
      assert.equal(d.contiguousSeq, daemon.lastSeq, ctx('final d.contiguousSeq must equal daemon.lastSeq'));
      assert.equal(d.maxSeq, daemon.lastSeq, ctx('final d.maxSeq must equal daemon.lastSeq'));
      assert.equal(d.clearSeq, daemon.clearSeq, ctx('final d.clearSeq must equal daemon.clearSeq'));
      assert.deepEqual(
        d.events.map((e) => ({ seq: e.seq, kind: e.kind })),
        expected.map((e) => ({ seq: e.seq, kind: e.kind })),
        ctx('final d.events must match daemon.visibleEvents() 1:1'),
      );
      assert.deepEqual(
        d.userMessages.map((u) => u.seq),
        expected.filter((e) => e.kind === 'user_message').map((e) => e.seq),
        ctx('final d.userMessages must match daemon visible user_message seqs'),
      );
      if (daemon.status === 'idle') {
        assert.equal(d.live.size, 0, ctx('final d.live must be empty when daemon is idle'));
        assert.equal(d.liveThinking.size, 0, ctx('final d.liveThinking must be empty when daemon is idle'));
      }
    }

    // Prove every chaos path actually executed across the 200 seeds (no vacuous assertions).
    assert.ok(stats.historicalClearWhileLive > 0, `expected historicalClearWhileLive > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.historicalRewindWhileLive > 0, `expected historicalRewindWhileLive > 0, got ${JSON.stringify(stats)}`);
    assert.ok(
      stats.unlabeledHistoricalMarkerWhileLive > 0,
      `expected unlabeledHistoricalMarkerWhileLive > 0, got ${JSON.stringify(stats)}`,
    );
    assert.ok(stats.retryClearedLive > 0, `expected retryClearedLive > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.staleFencedBlocked > 0, `expected staleFencedBlocked > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.staleIdlePreservedLive > 0, `expected staleIdlePreservedLive > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.liveDrops > 0, `expected liveDrops > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.delayedDeliveries > 0, `expected delayedDeliveries > 0, got ${JSON.stringify(stats)}`);
  });
});

describe('Invariant 6a: transport.ts WebSocket lifecycle chaos suite (100 seeds x 40 ops)', () => {
  test('guards stale socket close/message races, out-of-order responses, send throws, and guarantees zero hung hubCall promises', async () => {
    const SEEDS = 100;
    const OPS_PER_SEED = 40;
    const stats = {
      totalCalls: 0,
      totalSockets: 0,
      staleCloseWhileActiveOpen: 0,
      staleMessagesBlocked: 0,
      outOfOrderResponses: 0,
      sendThrows: 0,
      timersFired: 0,
    };

    for (let seed = 1; seed <= SEEDS; seed++) {
      const rng = createRng(seed * 2246822519);
      const { mod, FakeWebSocket, sockets, scheduledTimers } = createWebTransportHarness();
      const dispatched = [];
      mod.onHubEvent((ev) => dispatched.push(ev));

      const calls = [];
      const trace = [];
      const ctx = (msg) => `seed=${seed} ${msg}\ntrace=[${trace.join(', ')}]`;

      const syncSentLedger = () => {
        for (const sock of sockets) {
          for (const raw of sock.sent) {
            const msg = JSON.parse(raw);
            const call = calls[msg.args.callIdx];
            if (call && call.wireId === null) {
              call.wireId = msg.id;
              call.sockId = sock.id;
            }
          }
        }
      };

      const flush = async (ticks = 5) => {
        await flushMicrotasks(ticks);
        syncSentLedger();
      };

      const issueHubCall = (stepLabel) => {
        const callIdx = calls.length;
        const rec = {
          callIdx,
          status: 'pending',
          value: undefined,
          error: undefined,
          wireId: null,
          sockId: null,
          promise: null,
        };
        rec.promise = mod.hubCall('rpc', { callIdx, step: stepLabel }).then(
          (value) => {
            rec.status = 'fulfilled';
            rec.value = value;
          },
          (error) => {
            rec.status = 'rejected';
            rec.error = error;
          },
        );
        calls.push(rec);
        stats.totalCalls++;
        trace.push(`call(#${callIdx})`);
        return rec;
      };

      const activeSocket = () => (sockets.length > 0 ? sockets[sockets.length - 1] : null);
      const staleSockets = () => (sockets.length > 1 ? sockets.slice(0, -1) : []);

      // Kick off seed with an initial RPC so socket #0 exists right away.
      issueHubCall('init');

      for (let op = 0; op < OPS_PER_SEED; op++) {
        const roll = rng.int(0, 99);
        const active = activeSocket();
        const stales = staleSockets();

        if (roll < 24) {
          // Concurrent hubCall burst (1-2 calls), sometimes leaving mid-await to race synchronously with next op.
          const count = rng.bool(0.35) ? 2 : 1;
          for (let k = 0; k < count; k++) {
            issueHubCall(`op${op}_${k}`);
          }
          if (rng.bool(0.75)) await flush();
        } else if (roll < 38) {
          // Open active socket if CONNECTING and not failed/closed.
          if (
            active &&
            active.readyState === FakeWebSocket.CONNECTING &&
            !active.closeEmitted &&
            !active.errorWhileConnecting
          ) {
            active.emitOpen();
            await flush();
            assert.equal(mod.transportStatus(), 'open', ctx(`active sock#${active.id} emitOpen must set status=open`));
            trace.push(`open(s${active.id})`);
          } else {
            issueHubCall(`op${op}_openFallback`);
            await flush();
          }
        } else if (roll < 48) {
          // Transition active socket to CLOSING without firing onclose yet (sets up superseded socket race).
          if (
            active &&
            (active.readyState === FakeWebSocket.OPEN || active.readyState === FakeWebSocket.CONNECTING)
          ) {
            active.readyState = FakeWebSocket.CLOSING;
            trace.push(`closing(s${active.id})`);
            // Often follow immediately with a new hubCall so a replacement socket is created while old is CLOSING.
            if (rng.bool(0.7)) {
              issueHubCall(`op${op}_afterClosing`);
              if (rng.bool(0.6)) await flush();
            }
          }
        } else if (roll < 56) {
          // Close active socket cleanly.
          if (active && !active.closeEmitted) {
            await flush();
            const sentOnActive = calls.filter(
              (c) => c.sockId === active.id && c.status === 'pending',
            );
            active.emitClose();
            await flush();
            assert.equal(mod.transportStatus(), 'closed', ctx(`active sock#${active.id} emitClose must set status=closed`));
            for (const c of sentOnActive) {
              assert.equal(
                c.status,
                'rejected',
                ctx(`active sock#${active.id} emitClose must reject call#${c.callIdx}`),
              );
            }
            trace.push(`closeActive(s${active.id})`);
          }
        } else if (roll < 64) {
          // Emit error on active or stale socket.
          if (stales.length > 0 && rng.bool(0.45)) {
            const stale = rng.pick(stales);
            await flush();
            const statusBefore = mod.transportStatus();
            const dispatchedBefore = dispatched.length;
            const activePending = active
              ? calls.filter((c) => c.sockId === active.id && c.status === 'pending')
              : [];
            stale.emitError();
            await flush();
            assert.equal(mod.transportStatus(), statusBefore, ctx(`stale sock#${stale.id} emitError altered status`));
            assert.equal(dispatched.length, dispatchedBefore, ctx(`stale sock#${stale.id} emitError dispatched event`));
            for (const c of activePending) {
              assert.equal(c.status, 'pending', ctx(`stale sock#${stale.id} emitError settled active call#${c.callIdx}`));
            }
            trace.push(`errStale(s${stale.id})`);
          } else if (active && !active.closeEmitted) {
            active.emitError();
            await flush();
            trace.push(`errActive(s${active.id})`);
          }
        } else if (roll < 71) {
          // Inject synchronous send() throw on active socket.
          if (active && (active.readyState === FakeWebSocket.OPEN || active.readyState === FakeWebSocket.CONNECTING)) {
            active.throwOnNextSend = new Error(`send-boom-${seed}-${op}`);
            stats.sendThrows++;
            trace.push(`throwNextSend(s${active.id})`);
            if (rng.bool(0.65)) {
              const c = issueHubCall(`op${op}_throw`);
              await flush();
              if (active.readyState === FakeWebSocket.OPEN && c.sockId === null) {
                assert.equal(c.status, 'rejected', ctx(`throwOnNextSend must reject call#${c.callIdx}`));
              }
            }
          }
        } else if (roll < 81) {
          // Answer a random unanswered RPC out-of-order on active OPEN socket (or dispatch hub event).
          if (active && active.readyState === FakeWebSocket.OPEN) {
            await flush();
            const pendingOnActive = calls.filter(
              (c) => c.sockId === active.id && c.wireId !== null && !active.answeredIds.has(c.wireId) && c.status === 'pending',
            );
            if (pendingOnActive.length > 0) {
              // Prefer picking a non-first entry when multiple are in flight to stress out-of-order resolution.
              const pickIdx =
                pendingOnActive.length > 1 && rng.bool(0.75)
                  ? rng.int(1, pendingOnActive.length - 1)
                  : 0;
              if (pickIdx > 0) stats.outOfOrderResponses++;
              const target = pendingOnActive[pickIdx];
              active.answeredIds.add(target.wireId);
              const asError = rng.bool(0.25);
              if (asError) {
                active.emitMessage({
                  id: target.wireId,
                  error: `rpc-err-${target.callIdx}`,
                  errorCode: -32001,
                });
              } else {
                active.emitMessage({
                  id: target.wireId,
                  result: { ok: true, callIdx: target.callIdx, sockId: active.id },
                });
              }
              await flush();
              if (asError) {
                assert.equal(target.status, 'rejected', ctx(`active error response must reject call#${target.callIdx}`));
                assert.match(String(target.error?.message ?? target.error), new RegExp(`rpc-err-${target.callIdx}`));
              } else {
                assert.equal(target.status, 'fulfilled', ctx(`active result response must fulfill call#${target.callIdx}`));
                assert.deepEqual(target.value, { ok: true, callIdx: target.callIdx, sockId: active.id });
              }
              trace.push(`ans(s${active.id},id=${target.wireId},err=${asError})`);
            } else {
              const beforeLen = dispatched.length;
              active.emitMessage({ event: { type: 'hub.tick', sockId: active.id, op } });
              assert.equal(dispatched.length, beforeLen + 1, ctx(`active hub event must dispatch`));
              trace.push(`ev(s${active.id})`);
            }
          }
        } else if (roll < 89) {
          // Late message arriving on a superseded socket (both hub events and RPC hijack attempts).
          if (stales.length > 0) {
            await flush();
            const stale = rng.pick(stales);
            const dispatchedBefore = dispatched.length;
            const activePending = active
              ? calls.filter((c) => c.sockId === active.id && c.status === 'pending')
              : [];
            const staleOwnPending = calls.filter(
              (c) => c.sockId === stale.id && c.wireId !== null && c.status === 'pending',
            );

            const kind = rng.int(0, 2);
            if (kind === 0) {
              stale.emitMessage({ event: { type: 'stale.hub.event', sockId: stale.id, op } });
            } else if (kind === 1 && activePending.length > 0) {
              const victim = rng.pick(activePending);
              stale.emitMessage(
                rng.bool(0.5)
                  ? { id: victim.wireId, result: 'stale-hijack' }
                  : { id: victim.wireId, error: 'stale-hijack-err' },
              );
            } else if (staleOwnPending.length > 0) {
              const own = rng.pick(staleOwnPending);
              stale.emitMessage({ id: own.wireId, result: 'late-stale-own' });
            } else {
              stale.emitMessage({ event: { type: 'stale.hub.event', sockId: stale.id, op } });
            }
            await flush();

            assert.equal(
              dispatched.length,
              dispatchedBefore,
              ctx(`stale sock#${stale.id} onmessage dispatched hub event`),
            );
            for (const c of activePending) {
              assert.equal(
                c.status,
                'pending',
                ctx(`stale sock#${stale.id} onmessage resolved/rejected active call#${c.callIdx}`),
              );
            }
            for (const c of staleOwnPending) {
              assert.equal(
                c.status,
                'pending',
                ctx(`stale sock#${stale.id} onmessage must be ignored instead of settling call#${c.callIdx}`),
              );
            }
            stats.staleMessagesBlocked++;
            trace.push(`staleMsg(s${stale.id})`);
          }
        } else if (roll < 95) {
          // Stale socket onclose firing after a replacement socket already exists.
          const openStales = stales.filter((s) => !s.closeEmitted);
          if (openStales.length > 0) {
            await flush();
            const stale = rng.pick(openStales);
            const activeWasOpen =
              active !== null &&
              active.readyState === FakeWebSocket.OPEN &&
              mod.transportStatus() === 'open';
            const statusBefore = mod.transportStatus();
            const dispatchedBefore = dispatched.length;
            const timersBefore = scheduledTimers.length;
            const activePending = active
              ? calls.filter((c) => c.sockId === active.id && c.status === 'pending')
              : [];
            const stalePending = calls.filter(
              (c) => c.sockId === stale.id && c.status === 'pending',
            );

            stale.emitClose();
            await flush();

            if (activeWasOpen) {
              assert.equal(
                mod.transportStatus(),
                'open',
                ctx(`stale sock#${stale.id} onclose degraded status while active sock#${active.id} is OPEN`),
              );
              stats.staleCloseWhileActiveOpen++;
            }
            assert.equal(
              mod.transportStatus(),
              statusBefore,
              ctx(`stale sock#${stale.id} onclose altered transportStatus from ${statusBefore}`),
            );
            assert.equal(
              dispatched.length,
              dispatchedBefore,
              ctx(`stale sock#${stale.id} onclose dispatched transport event`),
            );
            assert.equal(
              scheduledTimers.length,
              timersBefore,
              ctx(`stale sock#${stale.id} onclose scheduled reconnect timer`),
            );
            for (const c of activePending) {
              assert.equal(
                c.status,
                'pending',
                ctx(`stale sock#${stale.id} onclose rejected active sock#${active.id} call#${c.callIdx}`),
              );
            }
            for (const c of stalePending) {
              assert.equal(
                c.status,
                'rejected',
                ctx(`stale sock#${stale.id} onclose failed to reject its own call#${c.callIdx}`),
              );
            }
            trace.push(`staleClose(s${stale.id})`);
          }
        } else {
          // Fire an unfired reconnect timer.
          const pendingTimer = scheduledTimers.find((t) => !t.cleared && !t.fired);
          if (pendingTimer) {
            pendingTimer.fired = true;
            pendingTimer.fn();
            await flush();
            stats.timersFired++;
            trace.push(`timer(#${pendingTimer.id})`);
          }
        }
      }

      // Settle phase: close any remaining superseded sockets, then answer or close the active socket cleanly.
      await flush();
      for (let i = 0; i < sockets.length - 1; i++) {
        if (!sockets[i].closeEmitted) {
          sockets[i].emitClose();
        }
      }
      await flush();

      const finalActive = activeSocket();
      if (finalActive) {
        if (finalActive.readyState === FakeWebSocket.OPEN) {
          if (seed % 2 === 0) {
            for (const raw of finalActive.sent) {
              const msg = JSON.parse(raw);
              if (!finalActive.answeredIds.has(msg.id)) {
                finalActive.answeredIds.add(msg.id);
                finalActive.emitMessage({
                  id: msg.id,
                  result: { settled: true, callIdx: msg.args.callIdx },
                });
              }
            }
            await flush();
          } else if (!finalActive.closeEmitted) {
            finalActive.emitClose();
            await flush();
          }
        } else if (!finalActive.closeEmitted) {
          finalActive.emitClose();
          await flush();
        }
      }

      stats.totalSockets += sockets.length;
      const hung = calls.filter((c) => c.status === 'pending');
      assert.equal(
        hung.length,
        0,
        ctx(
          `found ${hung.length} hung hubCall promise(s): ${JSON.stringify(
            hung.map((c) => ({ callIdx: c.callIdx, wireId: c.wireId, sockId: c.sockId })),
          )}`,
        ),
      );
    }

    // Prove all WebSocket chaos paths actually fired across the 100 seeds.
    assert.ok(stats.totalCalls >= 500, `expected >= 500 totalCalls, got ${JSON.stringify(stats)}`);
    assert.ok(stats.staleCloseWhileActiveOpen > 0, `expected staleCloseWhileActiveOpen > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.staleMessagesBlocked > 0, `expected staleMessagesBlocked > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.outOfOrderResponses > 0, `expected outOfOrderResponses > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.sendThrows > 0, `expected sendThrows > 0, got ${JSON.stringify(stats)}`);
    assert.ok(stats.timersFired > 0, `expected timersFired > 0, got ${JSON.stringify(stats)}`);
  });
});
