import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import ts from 'typescript';
import * as sessionStreamMod from '../src/sessionStream.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

const BUS_TS = fs.readFileSync(path.join(APP_SRC, 'store/bus.ts'), 'utf8');
const STREAMS_TS = fs.readFileSync(path.join(APP_SRC, 'store/streams.ts'), 'utf8');

function transpileCjs(src) {
  return ts.transpileModule(src, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
    },
  }).outputText;
}

const COMPILED_BUS_JS = transpileCjs(BUS_TS);
const COMPILED_STREAMS_JS = transpileCjs(STREAMS_TS);

function createFakeClock(startMs = 1_000) {
  let nowMs = startMs;
  let nextId = 1;
  const timers = new Map();

  const setTimer = (fn, ms) => {
    const id = nextId++;
    const delay = Math.max(0, Number(ms) || 0);
    timers.set(id, { id, fn, fireAt: nowMs + delay, cleared: false });
    return id;
  };

  const clearTimer = (id) => {
    const entry = timers.get(id);
    if (entry) {
      entry.cleared = true;
      timers.delete(id);
    }
  };

  const advanceBy = (deltaMs) => {
    const target = nowMs + deltaMs;
    while (true) {
      let next = null;
      for (const entry of timers.values()) {
        if (entry.cleared || entry.fireAt > target) continue;
        if (!next || entry.fireAt < next.fireAt || (entry.fireAt === next.fireAt && entry.id < next.id)) {
          next = entry;
        }
      }
      if (!next) break;
      timers.delete(next.id);
      nowMs = Math.max(nowMs, next.fireAt);
      next.fn();
    }
    nowMs = target;
  };

  const setNow = (ms) => {
    nowMs = ms;
  };

  const FakeDate = Object.assign(
    function FakeDate(...args) {
      return args.length === 0 ? new Date(nowMs) : new Date(...args);
    },
    { now: () => nowMs },
  );

  return {
    now: () => nowMs,
    setNow,
    setTimer,
    clearTimer,
    advanceBy,
    pendingCount: () => timers.size,
    FakeDate,
  };
}

function createStreamsHarness({ useRealTimers = false, rpcImpl } = {}) {
  const clock = useRealTimers ? null : createFakeClock(10_000);
  const timerSet = useRealTimers ? globalThis.setTimeout : clock.setTimer;
  const timerClear = useRealTimers ? globalThis.clearTimeout : clock.clearTimer;
  const dateObj = useRealTimers ? globalThis.Date : clock.FakeDate;

  const hostStatuses = new Map([
    ['h1', { status: 'connected' }],
    ['h2', { status: 'connected' }],
  ]);
  const sessionInfos = new Map();
  const stateObj = {
    hosts: [
      { config: { id: 'h1', kind: 'remote' }, status: { status: 'connected' } },
      { config: { id: 'h2', kind: 'remote' }, status: { status: 'connected' } },
    ],
    view: { kind: 'home' },
    sessions: {},
    client: null,
  };

  const hookCalls = [];
  let renderSlots = null;
  let slotCursor = 0;

  const depsEqual = (a, b) =>
    Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((v, i) => Object.is(v, b[i]));

  const withComponentSlots = (slots, fn) => {
    renderSlots = slots;
    slotCursor = 0;
    try {
      return fn();
    } finally {
      renderSlots = null;
    }
  };

  const fakeReact = {
    useCallback(fn, deps) {
      if (!renderSlots) return fn;
      const idx = slotCursor++;
      const prev = renderSlots[idx];
      if (prev && depsEqual(prev.deps, deps)) return prev.fn;
      renderSlots[idx] = { fn, deps };
      return fn;
    },
    useSyncExternalStore(subscribe, getSnapshot) {
      const snap = getSnapshot();
      hookCalls.push({ subscribe, getSnapshot, snap });
      return snap;
    },
  };

  const busExports = {};
  const busRequire = (id) => {
    if (id === '../transport') return { rpc: async () => ({}) };
    if (id === '../botNotify') {
      return {
        createBotNotifyDeduper: () => ({
          shouldNotify: () => true,
          clearHost: () => {},
          clearAll: () => {},
        }),
      };
    }
    throw new Error(`Unexpected bus require: ${id}`);
  };
  new Function('exports', 'require', 'setTimeout', 'clearTimeout', 'Date', COMPILED_BUS_JS)(
    busExports,
    busRequire,
    timerSet,
    timerClear,
    dateObj,
  );

  const defaultRpc = async () => ({ events: [], hasMore: false, reset: false });
  const streamsExports = {};
  const streamsRequire = (id) => {
    if (id === 'react') return fakeReact;
    if (id === '../util') return { lsGet: (_k, d) => d, lsSet: () => {} };
    if (id === '../chatScrollState') return { deleteChatScrollState: () => {}, deleteReviewPaneState: () => {} };
    if (id === '../composerState') return { dismissComposerReedit: () => {} };
    if (id === '../sessionStream') return sessionStreamMod;
    if (id === '../i18n') return { getLang: () => 'en', getT: () => (k) => k };
    if (id === '../rpcError') return { isUnknownMethod: () => false };
    if (id === '../transport') return { hubCall: async () => ({}), rpc: rpcImpl ?? defaultRpc };
    if (id === '../overview') return { markSeen: () => {}, unseenTurn: () => false };
    if (id === '../androidBridge') return { getAndroidBridge: () => null, hasAndroidBg: () => false };
    if (id === './state') {
      return {
        DEFAULT_BACKGROUND: { enabled: true, backToBackground: true, excludeFromRecents: false },
        DEFAULT_NOTIFY: { enabled: true, onTurnEnd: true, onPermission: true, when: 'away', showPreview: true },
        DEFAULT_SESSION_CACHE: { maxMb: 100 },
        errText: (e) => (e instanceof Error ? e.message : String(e)),
        isMobile: false,
        setState: () => {},
        skey: (h, s) => `${h}::${s}`,
        state: stateObj,
        syncUiState: () => {},
        toast: () => () => {},
        visibleChildSessions: new Map(),
      };
    }
    if (id === './agents') {
      return {
        hostStatus: (hostId) => hostStatuses.get(hostId) ?? { status: 'disconnected' },
        sessionInfo: (hostId, sid) => sessionInfos.get(`${hostId}::${sid}`),
        upsertSession: () => {},
      };
    }
    if (id === './bus') return busExports;
    throw new Error(`Unexpected streams require: ${id}`);
  };
  new Function('exports', 'require', 'setTimeout', 'clearTimeout', 'Date', COMPILED_STREAMS_JS)(
    streamsExports,
    streamsRequire,
    timerSet,
    timerClear,
    dateObj,
  );

  return {
    bus: busExports,
    streams: streamsExports,
    clock,
    hostStatuses,
    sessionInfos,
    stateObj,
    hookCalls,
    withComponentSlots,
  };
}

const deltaEv = (kind, id, delta, deltaSeq, afterSeq = 1, ts = 10_000 + deltaSeq) => ({
  kind,
  seq: 0,
  ts,
  id,
  delta,
  deltaSeq,
  afterSeq,
});

describe('createDeltaCoalescer (bus.ts)', () => {
  test('coalesces 50 rapid notifications within 5ms into <= 2 flushes at 32ms window', () => {
    const { bus, clock } = createStreamsHarness();
    assert.equal(bus.LIVE_DELTA_COALESCE_MS, 32);
    const notified = [];
    const coalescer = bus.createDeltaCoalescer((k) => notified.push({ k, at: clock.now() }), {
      windowMs: bus.LIVE_DELTA_COALESCE_MS,
      now: clock.now,
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });

    for (let i = 0; i < 50; i++) {
      coalescer.schedule('h1::s1');
      if (i % 10 === 9) clock.advanceBy(1);
    }
    assert.equal(notified.length, 1, 'leading edge fires immediately');
    assert.equal(coalescer.hasPending('h1::s1'), true);

    clock.advanceBy(31);
    assert.equal(notified.length, 2, 'trailing edge coalesces remaining 49 ticks into one flush');
    assert.equal(coalescer.hasPending('h1::s1'), false);
    assert.ok(notified[1].at - notified[0].at >= 32);

    // No extra flush after quiescence
    clock.advanceBy(100);
    assert.equal(notified.length, 2);
  });

  test('throttles sustained 1ms token stream to at most once per 32ms window and handles backward clock jump', () => {
    const { bus, clock } = createStreamsHarness();
    const notified = [];
    const coalescer = bus.createDeltaCoalescer((k) => notified.push({ k, at: clock.now() }), {
      windowMs: 32,
      now: clock.now,
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });

    for (let ms = 0; ms < 100; ms++) {
      coalescer.schedule('h1::s1');
      clock.advanceBy(1);
    }
    clock.advanceBy(50);
    assert.ok(notified.length <= 5, `expected <= 5 flushes over 100ms, got ${notified.length}`);

    // Backward clock jump should flush immediately rather than arming a giant timer
    clock.setNow(clock.now() - 60_000);
    const before = notified.length;
    coalescer.schedule('h1::s1');
    assert.equal(notified.length, before + 1);
  });

  test('cancel and cancelPrefix prevent pending trailing flushes cleanly', () => {
    const { bus, clock } = createStreamsHarness();
    const notified = [];
    const coalescer = bus.createDeltaCoalescer((k) => notified.push(k), {
      windowMs: 32,
      now: clock.now,
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });

    coalescer.schedule('h1::s1');
    coalescer.schedule('h1::s1');
    coalescer.schedule('h1::s2');
    coalescer.schedule('h1::s2');
    coalescer.schedule('h2::s1');
    coalescer.schedule('h2::s1');
    assert.equal(notified.length, 3);

    const cancelledHost1 = coalescer.cancelPrefix('h1::');
    assert.equal(cancelledHost1, 2);
    assert.equal(coalescer.hasPending('h1::s1'), false);
    assert.equal(coalescer.hasPending('h1::s2'), false);
    assert.equal(coalescer.hasPending('h2::s1'), true);

    clock.advanceBy(50);
    assert.deepEqual(notified.slice(3), ['h2::s1']);
  });
});

describe('streams.ts 32ms delta coalescing & narrow subscription isolation', () => {
  test('50 assistant_delta events within 5ms trigger <= 2 live notifications, 0 structural notifications, and preserve exact text', () => {
    const { streams, clock } = createStreamsHarness();
    const key = 'h1::s1';
    streams.addEvents(key, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'hello' }], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    streams.getSession(key).loaded = true;

    let liveNotifs = 0;
    let structNotifs = 0;
    let fullNotifs = 0;
    const unsubLive = streams.subscribeSessionLive(key, () => liveNotifs++);
    const unsubStruct = streams.subscribeSessionStructure(key, () => structNotifs++);
    const unsubFull = streams.subscribeSessionData(key, () => fullNotifs++);

    const structVerBefore = streams.getSessionStructureVersion(key);
    const fullVerBefore = streams.getSession(key).version;
    let expected = '';
    for (let i = 1; i <= 50; i++) {
      const chunk = `tok${i} `;
      expected += chunk;
      streams.addEvents(key, [deltaEv('assistant_delta', 'm1', chunk, i, 1)]);
      if (i % 10 === 0) clock.advanceBy(1);
    }

    // Underlying delta buffer updates synchronously with zero data loss
    assert.equal(streams.getSession(key).live.get('m1'), expected);
    assert.equal(liveNotifs, 1);
    assert.equal(fullNotifs, 1);
    assert.equal(structNotifs, 0);
    assert.equal(streams.getSessionStructureVersion(key), structVerBefore);

    // Advance past 32ms coalescing window -> single trailing flush
    clock.advanceBy(35);
    assert.equal(liveNotifs, 2);
    assert.equal(fullNotifs, 2);
    assert.equal(structNotifs, 0);
    assert.equal(streams.getSessionStructureVersion(key), structVerBefore);
    assert.equal(streams.getSession(key).version, fullVerBefore + 2);
    assert.equal(streams.getSession(key).live.get('m1'), expected);

    // Duplicate deltaSeq causes zero notifications and arms no timer
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'dup', 50, 1)]);
    assert.equal(streams.hasPendingLiveDelta(key), false);
    clock.advanceBy(50);
    assert.equal(liveNotifs, 2);
    assert.equal(structNotifs, 0);

    unsubLive();
    unsubStruct();
    unsubFull();
    streams.cancelInactiveCleanup(key);
  });

  test('50 thinking_delta events coalesce to <= 2 live notifications with 0 structural notifications', () => {
    const { streams, clock } = createStreamsHarness();
    const key = 'h1::s-think';
    streams.addEvents(key, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'think' }], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });

    let liveNotifs = 0;
    let structNotifs = 0;
    const unsubLive = streams.subscribeSessionLive(key, () => liveNotifs++);
    const unsubStruct = streams.subscribeSessionStructure(key, () => structNotifs++);

    let expected = '';
    for (let i = 1; i <= 50; i++) {
      const chunk = `step-${i};`;
      expected += chunk;
      streams.addEvents(key, [deltaEv('thinking_delta', 't1', chunk, i, 1)]);
    }

    assert.equal(streams.getSession(key).liveThinking.get('t1'), expected);
    assert.equal(liveNotifs, 1);
    assert.equal(structNotifs, 0);

    clock.advanceBy(40);
    assert.equal(liveNotifs, 2);
    assert.equal(structNotifs, 0);

    unsubLive();
    unsubStruct();
    streams.cancelInactiveCleanup(key);
  });

  test('real setTimeout burst of 50 assistant_delta events within 5ms triggers <= 2 live notifications and preserves exact text', async () => {
    const { streams } = createStreamsHarness({ useRealTimers: true });
    const key = 'h1::s-real';
    streams.addEvents(key, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'real' }], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });

    let liveNotifs = 0;
    let structNotifs = 0;
    const unsubLive = streams.subscribeSessionLive(key, () => liveNotifs++);
    const unsubStruct = streams.subscribeSessionStructure(key, () => structNotifs++);

    try {
      let expected = '';
      const t0 = Date.now();
      for (let i = 1; i <= 50; i++) {
        const chunk = `[${i}]`;
        expected += chunk;
        streams.addEvents(key, [deltaEv('assistant_delta', 'm-real', chunk, i, 1)]);
      }
      assert.ok(Date.now() - t0 < 30, '50 synchronous delta additions should complete rapidly');
      assert.equal(streams.getSession(key).live.get('m-real'), expected);
      assert.equal(structNotifs, 0);

      await new Promise((resolve) => setTimeout(resolve, 65));
      assert.ok(liveNotifs >= 1 && liveNotifs <= 2, `expected 1..2 coalesced live notifications, got ${liveNotifs}`);
      assert.equal(structNotifs, 0);
      assert.equal(streams.getSession(key).live.get('m-real'), expected);
    } finally {
      unsubLive();
      unsubStruct();
      streams.cancelLiveDeltaTimer(key);
      streams.cancelInactiveCleanup(key);
    }
  });
});

describe('ordering invariants: immediate cancel/flush on non-delta barriers, resets, sync, eviction, and disconnect', () => {
  const barrierEvents = [
    { name: 'assistant_text', ev: { kind: 'assistant_text', seq: 2, ts: 2000, id: 'm1', text: 'final' }, clearsLive: true },
    { name: 'thinking', ev: { kind: 'thinking', seq: 2, ts: 2000, id: 't1', text: 'done thought' }, clearsLive: false },
    { name: 'turn_end', ev: { kind: 'turn_end', seq: 2, ts: 2000 }, clearsLive: true },
    { name: 'interrupted', ev: { kind: 'interrupted', seq: 2, ts: 2000, reason: 'user' }, clearsLive: true },
    { name: 'error', ev: { kind: 'error', seq: 2, ts: 2000, message: 'boom' }, clearsLive: true },
    { name: 'status(exited)', ev: { kind: 'status', seq: 2, ts: 2000, status: 'exited' }, clearsLive: true },
    { name: 'status(running)', ev: { kind: 'status', seq: 2, ts: 2000, status: 'running' }, clearsLive: false },
    { name: 'tool_call', ev: { kind: 'tool_call', seq: 2, ts: 2000, id: 'tc1', name: 'Read', title: 'Read' }, clearsLive: true },
    { name: 'tool_result', ev: { kind: 'tool_result', seq: 2, ts: 2000, id: 'tc1', output: 'ok', isError: false }, clearsLive: false },
    { name: 'user_message', ev: { kind: 'user_message', seq: 2, ts: 2000, text: 'steer' }, clearsLive: false },
    { name: 'cleared', ev: { kind: 'cleared', seq: 2, ts: 2000 }, clearsLive: true },
    { name: 'rewound', ev: { kind: 'rewound', seq: 2, ts: 2000, toSeq: 1, turn: 1, filesRestored: false }, clearsLive: true },
  ];

  for (const tc of barrierEvents) {
    test(`cancels pending coalesced delta timer immediately on ${tc.name} with zero stale post-barrier firing`, () => {
      const { streams, clock } = createStreamsHarness();
      const key = `h1::barrier-${tc.name}`;
      streams.addEvents(key, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'start' }], {
        authoritative: true,
        sinceSeq: 0,
        reset: true,
      });

      let liveNotifs = 0;
      let structNotifs = 0;
      const unsubLive = streams.subscribeSessionLive(key, () => liveNotifs++);
      const unsubStruct = streams.subscribeSessionStructure(key, () => structNotifs++);

      // Delta 1 fires leading edge; Delta 2 arms the 32ms trailing timer
      streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'A', 1, 1)]);
      streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'B', 2, 1)]);
      assert.equal(streams.hasPendingLiveDelta(key), true);
      assert.equal(liveNotifs, 1);
      assert.equal(structNotifs, 0);

      // Non-delta barrier arrives at t+5ms
      clock.advanceBy(5);
      streams.addEvents(key, [tc.ev]);
      assert.equal(streams.hasPendingLiveDelta(key), false, `${tc.name} must cancel pending delta timer`);
      assert.equal(structNotifs, 1, `${tc.name} must notify structural subscriber immediately`);
      assert.equal(liveNotifs, 2, `${tc.name} must notify live subscriber immediately`);
      if (tc.clearsLive) {
        assert.equal(streams.getSession(key).live.size, 0, `${tc.name} should clear live buffer`);
      }

      // Advance well past 32ms -> ZERO stale timers fire
      const liveAfter = liveNotifs;
      const structAfter = structNotifs;
      clock.advanceBy(100);
      assert.equal(liveNotifs, liveAfter, `stale timer fired after ${tc.name}`);
      assert.equal(structNotifs, structAfter);

      unsubLive();
      unsubStruct();
      streams.cancelInactiveCleanup(key);
    });
  }

  test('duplicate non-delta event and unchanged-live addSnapshotEvents still flush pending buffered deltas synchronously', () => {
    const { streams, clock } = createStreamsHarness();
    const key = 'h1::dup-barrier';
    streams.addEvents(key, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'start' }], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });

    let liveNotifs = 0;
    let structNotifs = 0;
    const unsubLive = streams.subscribeSessionLive(key, () => liveNotifs++);
    const unsubStruct = streams.subscribeSessionStructure(key, () => structNotifs++);

    // 1) Duplicate seq=1 non-delta arrives while trailing delta timer is pending
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'A', 1, 1)]);
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'B', 2, 1)]);
    assert.equal(streams.hasPendingLiveDelta(key), true);
    assert.equal(liveNotifs, 1);

    streams.addEvents(key, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'start' }]);
    assert.equal(streams.hasPendingLiveDelta(key), false);
    assert.equal(liveNotifs, 2, 'pending delta must flush immediately at duplicate non-delta barrier');
    assert.equal(structNotifs, 0);
    assert.equal(streams.getSession(key).live.get('m1'), 'AB');

    clock.advanceBy(60);
    assert.equal(liveNotifs, 2);

    // 2) addSnapshotEvents with identical live state while trailing delta timer is pending
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'C', 3, 1)]);
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'D', 4, 1)]);
    assert.equal(streams.hasPendingLiveDelta(key), true);
    assert.equal(liveNotifs, 3);

    const d = streams.getSession(key);
    d.subscribed = true;
    const meta = d.liveMeta.get('m1');
    streams.addSnapshotEvents(key, [], {
      authoritative: true,
      sinceSeq: 1,
      reset: false,
      infoStatus: 'running',
      infoLastSeq: 1,
      live: {
        text: [{ id: 'm1', text: 'ABCD', seq: 4, afterSeq: 1, startedAt: meta.startedAt }],
      },
    });
    assert.equal(streams.hasPendingLiveDelta(key), false);
    assert.equal(liveNotifs, 4, 'pending delta must flush even when snapshot live fingerprint matches buffered text');

    clock.advanceBy(60);
    assert.equal(liveNotifs, 4);

    unsubLive();
    unsubStruct();
    streams.cancelInactiveCleanup(key);
  });

  test('loadSession, catchUp, releaseInactiveStream, eviction, and host disconnect cancel pending delta timers', async () => {
    let resolveRpc;
    const { bus, streams, clock } = createStreamsHarness({
      rpcImpl: () =>
        new Promise((res) => {
          resolveRpc = res;
        }),
    });

    // 1) loadSession cancels pending timer immediately
    const kLoad = 'h1::load';
    let loadLive = 0;
    const unsubLoad = streams.subscribeSessionLive(kLoad, () => loadLive++);
    streams.addEvents(kLoad, [deltaEv('assistant_delta', 'm1', 'A', 1, 0)]);
    streams.addEvents(kLoad, [deltaEv('assistant_delta', 'm1', 'B', 2, 0)]);
    assert.equal(streams.hasPendingLiveDelta(kLoad), true);
    const loadP = streams.loadSession('h1', 'load', true);
    assert.equal(streams.hasPendingLiveDelta(kLoad), false);
    const loadLiveBefore = loadLive;
    clock.advanceBy(100);
    assert.equal(loadLive, loadLiveBefore);
    resolveRpc({ events: [], hasMore: false, reset: true });
    await loadP;
    unsubLoad();
    streams.cancelInactiveCleanup(kLoad);

    // 2) catchUp cancels pending timer immediately
    const kCatch = 'h1::catch';
    streams.getSession(kCatch).loaded = true;
    let catchLive = 0;
    const unsubCatch = streams.subscribeSessionLive(kCatch, () => catchLive++);
    streams.addEvents(kCatch, [deltaEv('assistant_delta', 'm1', 'A', 1, 0)]);
    streams.addEvents(kCatch, [deltaEv('assistant_delta', 'm1', 'B', 2, 0)]);
    assert.equal(streams.hasPendingLiveDelta(kCatch), true);
    const catchP = streams.catchUp('h1', 'catch');
    assert.equal(streams.hasPendingLiveDelta(kCatch), false);
    const catchLiveBefore = catchLive;
    clock.advanceBy(100);
    assert.equal(catchLive, catchLiveBefore);
    resolveRpc({ events: [], hasMore: false, reset: false });
    await catchP;
    unsubCatch();
    streams.cancelInactiveCleanup(kCatch);

    // 3) releaseInactiveStream cancels pending timer immediately
    const kRel = 'h1::rel';
    streams.addEvents(kRel, [deltaEv('assistant_delta', 'm1', 'A', 1, 0)]);
    streams.addEvents(kRel, [deltaEv('assistant_delta', 'm1', 'B', 2, 0)]);
    assert.equal(streams.hasPendingLiveDelta(kRel), true);
    streams.releaseInactiveStream(kRel, false);
    assert.equal(streams.hasPendingLiveDelta(kRel), false);

    // 4) onSessionEvicted cancels pending timer and cleans up subscriber/version maps
    const kEvict = 'h1::evict';
    let evictLive = 0;
    streams.subscribeSessionLive(kEvict, () => evictLive++);
    streams.addEvents(kEvict, [deltaEv('assistant_delta', 'm1', 'A', 1, 0)]);
    streams.addEvents(kEvict, [deltaEv('assistant_delta', 'm1', 'B', 2, 0)]);
    assert.equal(streams.hasPendingLiveDelta(kEvict), true);
    for (const fn of bus.sessionEvictListeners) fn('h1', 'evict');
    assert.equal(streams.hasPendingLiveDelta(kEvict), false);
    assert.equal(streams.sessionLiveSubs.has(kEvict), false);
    const evictLiveAfter = evictLive;
    clock.advanceBy(100);
    assert.equal(evictLive, evictLiveAfter);

    // 5) Host disconnect cancels only target host timers, preserving other hosts
    const kH1 = 'h1::disc';
    const kH2 = 'h2::stay';
    let h1Live = 0;
    let h2Live = 0;
    const u1 = streams.subscribeSessionLive(kH1, () => h1Live++);
    const u2 = streams.subscribeSessionLive(kH2, () => h2Live++);
    streams.addEvents(kH1, [deltaEv('assistant_delta', 'm1', 'A', 1, 0)]);
    streams.addEvents(kH1, [deltaEv('assistant_delta', 'm1', 'B', 2, 0)]);
    streams.addEvents(kH2, [deltaEv('assistant_delta', 'm2', 'X', 1, 0)]);
    streams.addEvents(kH2, [deltaEv('assistant_delta', 'm2', 'Y', 2, 0)]);
    assert.equal(streams.hasPendingLiveDelta(kH1), true);
    assert.equal(streams.hasPendingLiveDelta(kH2), true);

    streams.cancelHostLiveDeltaTimers('h1');
    assert.equal(streams.hasPendingLiveDelta(kH1), false);
    assert.equal(streams.hasPendingLiveDelta(kH2), true);

    clock.advanceBy(50);
    assert.equal(h1Live, 1, 'disconnected host h1 must not fire stale trailing timer');
    assert.equal(h2Live, 2, 'connected host h2 must still receive its coalesced trailing flush');

    // 6) onHostEvicted clears all timers and maps for host
    streams.addEvents(kH2, [deltaEv('assistant_delta', 'm2', 'Z', 3, 0)]);
    streams.addEvents(kH2, [deltaEv('assistant_delta', 'm2', 'W', 4, 0)]);
    assert.equal(streams.hasPendingLiveDelta(kH2), true);
    for (const fn of bus.hostEvictListeners) fn('h2');
    assert.equal(streams.hasPendingLiveDelta(kH2), false);
    assert.equal(streams.sessionLiveSubs.has(kH2), false);
    const h2After = h2Live;
    clock.advanceBy(100);
    assert.equal(h2Live, h2After);

    u1();
    u2();
    streams.cancelInactiveCleanup(kH1);
    streams.cancelInactiveCleanup(kH2);
  });
});

describe('narrow hook snapshots & session liveness contracts', () => {
  test('isSessionActive tracks sessionStructSubs and sessionLiveSubs, and stale unsub never deletes replacement set', () => {
    const { bus, streams } = createStreamsHarness();
    const key = 'h1::liveness';
    assert.equal(streams.isSessionActive(key), false);

    const unsubStruct = streams.subscribeSessionStructure(key, () => {});
    assert.equal(streams.isSessionActive(key), true);
    unsubStruct();
    assert.equal(streams.isSessionActive(key), false);
    streams.cancelInactiveCleanup(key);

    const unsubLive = streams.subscribeSessionLive(key, () => {});
    assert.equal(streams.isSessionActive(key), true);

    // Simulate eviction followed by new live subscriber on same key, then stale unsub
    for (const fn of bus.sessionEvictListeners) fn('h1', 'liveness');
    const unsubNew = streams.subscribeSessionLive(key, () => {});
    unsubLive();
    assert.equal(streams.isSessionActive(key), true, 'stale unsub must not delete replacement subscriber set');
    unsubNew();
    assert.equal(streams.isSessionActive(key), false);
    streams.cancelInactiveCleanup(key);
  });

  test('useSessionStructure, useSessionLive, and useSessionData expose independent stable snapshots', () => {
    const { streams, hookCalls } = createStreamsHarness();
    const key = 'h1::hooks';

    streams.useSessionStructure(key, true);
    const structHook = hookCalls.pop();
    streams.useSessionLive(key, true);
    const liveHook = hookCalls.pop();
    streams.useSessionData(key, true);
    const fullHook = hookCalls.pop();

    const s0 = structHook.getSnapshot();
    const l0 = liveHook.getSnapshot();
    const f0 = fullHook.getSnapshot();

    // Pure live delta increments live + full snapshots, NOT structural snapshot
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'hi', 1, 0)]);
    assert.equal(structHook.getSnapshot(), s0);
    assert.equal(liveHook.getSnapshot(), l0 + 1);
    assert.equal(fullHook.getSnapshot(), f0 + 1);

    // Structural event increments all three snapshots
    streams.addEvents(key, [{ kind: 'assistant_text', seq: 1, ts: 1000, id: 'm1', text: 'hi' }]);
    assert.equal(structHook.getSnapshot(), s0 + 1);
    assert.equal(liveHook.getSnapshot(), l0 + 2);
    assert.equal(fullHook.getSnapshot(), f0 + 2);
  });

  test('useSessionLive / useSessionStructure / useSessionData / useSessionDiffEvents memoize subscribe across live-delta ticks with zero resubscription churn', () => {
    const { streams, clock, hookCalls, withComponentSlots } = createStreamsHarness();
    const key = 'h1::stable-sub';

    // Simulate a mounted component calling useSessionLive across consecutive coalesced live-delta ticks
    const liveSlots = [];
    let activeUnsub = null;
    let currentSub = null;
    let subscribeAttachCount = 0;
    let renderCount = 0;

    const renderLiveConsumer = (k, enabled = true) => {
      renderCount++;
      const res = withComponentSlots(liveSlots, () => streams.useSessionLive(k, enabled));
      const { subscribe } = hookCalls.pop();
      if (subscribe !== currentSub) {
        if (activeUnsub) activeUnsub();
        currentSub = subscribe;
        subscribeAttachCount++;
        activeUnsub = subscribe(() => renderLiveConsumer(k, enabled));
      }
      return res;
    };

    const r0 = renderLiveConsumer(key, true);
    assert.equal(subscribeAttachCount, 1);
    assert.equal(r0.liveVersion, 0);

    // Burst 1 (leading edge + trailing coalesced flush) + Burst 2 (another 32ms window)
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'A', 1, 0)]);
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'B', 2, 0)]);
    clock.advanceBy(35);
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'C', 3, 0)]);
    streams.addEvents(key, [deltaEv('assistant_delta', 'm1', 'D', 4, 0)]);
    clock.advanceBy(35);

    assert.ok(renderCount >= 3, `expected multiple live-delta renders, got ${renderCount}`);
    assert.equal(subscribeAttachCount, 1, 'subscribe callback must stay memoized across live-delta ticks (zero resubscription churn)');
    assert.equal(streams.inactiveTimers.has(key), false, 'zero inactive cleanup timer churn during live streaming');

    // Switching session key must allocate a new subscribe callback and switch subscriptions cleanly
    renderLiveConsumer('h1::other-key', true);
    assert.equal(subscribeAttachCount, 2);
    if (activeUnsub) activeUnsub();
    streams.cancelInactiveCleanup(key);
    streams.cancelInactiveCleanup('h1::other-key');

    // Also verify subscribe stability across consecutive renders for the other 3 store hooks
    for (const [label, invoke] of [
      ['useSessionData', (k) => streams.useSessionData(k, true)],
      ['useSessionStructure', (k) => streams.useSessionStructure(k, true)],
      ['useSessionDiffEvents', (k) => streams.useSessionDiffEvents(k, true)],
    ]) {
      const slots = [];
      withComponentSlots(slots, () => invoke(key));
      const firstSub = hookCalls.pop().subscribe;
      withComponentSlots(slots, () => invoke(key));
      const secondSub = hookCalls.pop().subscribe;
      assert.equal(secondSub, firstSub, `${label} must memoize subscribe across re-renders with same [active, key]`);
      withComponentSlots(slots, () => invoke('h1::switched'));
      const switchedSub = hookCalls.pop().subscribe;
      assert.notEqual(switchedSub, firstSub, `${label} must refresh subscribe when key changes`);
    }
  });
});

describe('store DAG acyclicity & SessionView / ChatView static wiring guards', () => {
  function stripComments(src) {
    return src.replace(/\/\*[\s\S]*?\*\//g, '').replace(/\/\/[^\r\n]*/g, '');
  }

  function extractRelativeImports(src) {
    const cleaned = stripComments(src);
    const specs = [];
    const re = /\b(?:import|export)\s+(?:type\s+)?[^;]*?\s+from\s+['"]([^'"]+)['"]/g;
    let m;
    while ((m = re.exec(cleaned)) !== null) {
      if (m[1].startsWith('.')) specs.push(m[1]);
    }
    return specs;
  }

  test('app/src/store/* and app/src/store.ts form a strictly acyclic import graph (cycles = [])', () => {
    const storeDir = path.join(APP_SRC, 'store');
    const storeFiles = fs
      .readdirSync(storeDir)
      .filter((f) => f.endsWith('.ts'))
      .sort()
      .map((f) => `store/${f}`);
    const nodes = ['store.ts', ...storeFiles];
    const nodeSet = new Set(nodes);
    const adj = new Map(nodes.map((n) => [n, []]));

    for (const node of nodes) {
      const fullPath = path.join(APP_SRC, node);
      const dir = path.posix.dirname(node);
      const specs = extractRelativeImports(fs.readFileSync(fullPath, 'utf8'));
      for (const spec of specs) {
        if (node.startsWith('store/') && (spec === '../store' || spec === '../store.ts')) {
          assert.fail(`${node} must not import parent barrel ${spec}`);
        }
        const resolvedBase = path.posix.normalize(path.posix.join(dir, spec));
        const resolved = resolvedBase.endsWith('.ts') ? resolvedBase : `${resolvedBase}.ts`;
        if (nodeSet.has(resolved)) {
          adj.get(node).push(resolved);
        }
      }
    }

    const color = new Map(nodes.map((n) => [n, 0]));
    const stack = [];
    const cycles = [];

    function dfs(u) {
      color.set(u, 1);
      stack.push(u);
      for (const v of adj.get(u) ?? []) {
        const c = color.get(v) ?? 0;
        if (c === 1) {
          const idx = stack.indexOf(v);
          cycles.push([...stack.slice(idx), v]);
        } else if (c === 0) {
          dfs(v);
        }
      }
      stack.pop();
      color.set(u, 2);
    }

    for (const n of nodes) {
      if (color.get(n) === 0) dfs(n);
    }
    assert.deepEqual(cycles, [], `Detected circular imports in store graph: ${JSON.stringify(cycles)}`);
  });

  test('SessionView uses useSessionStructure and delegates live streaming subscription to ChatView', () => {
    const svSrc = fs.readFileSync(path.join(APP_SRC, 'components/SessionView.tsx'), 'utf8');
    const chatSrc = fs.readFileSync(path.join(APP_SRC, 'components/ChatView.tsx'), 'utf8');
    const storeSrc = fs.readFileSync(path.join(APP_SRC, 'store.ts'), 'utf8');

    assert.match(svSrc, /useSessionStructure\(key,\s*hasInfo\)/);
    assert.doesNotMatch(svSrc, /\buseSessionData\b/);
    assert.doesNotMatch(svSrc, /\blive=\{data\.live\}/);
    assert.match(svSrc, /streamVersion=\{streamVersion\}/);

    assert.match(chatSrc, /\buseSessionLive\(/);
    assert.match(chatSrc, /live\?:\s*Map<string,\s*string>;/);
    assert.match(chatSrc, /const renderedBlocks = useMemo\(/);

    // Zero dependency-less useEffect / useLayoutEffect hooks in ChatView.tsx
    const depLessEffects = [];
    const effectRe = /\buse(?:Layout)?Effect\s*\(/g;
    let match;
    while ((match = effectRe.exec(chatSrc)) !== null) {
      let i = match.index + match[0].length;
      let depth = 1;
      let inStr = null;
      let esc = false;
      let topLevelCommas = 0;
      while (i < chatSrc.length && depth > 0) {
        const ch = chatSrc[i];
        if (inStr) {
          if (esc) esc = false;
          else if (ch === '\\') esc = true;
          else if (ch === inStr) inStr = null;
        } else if (ch === '/' && chatSrc[i + 1] === '/') {
          const nl = chatSrc.indexOf('\n', i);
          i = nl < 0 ? chatSrc.length : nl;
        } else if (ch === '/' && chatSrc[i + 1] === '*') {
          const end = chatSrc.indexOf('*/', i + 2);
          i = end < 0 ? chatSrc.length : end + 1;
        } else if (ch === "'" || ch === '"' || ch === '`') {
          inStr = ch;
        } else if (ch === '(' || ch === '{' || ch === '[') {
          depth++;
        } else if (ch === ')' || ch === '}' || ch === ']') {
          depth--;
        } else if (ch === ',' && depth === 1) {
          topLevelCommas++;
        }
        i++;
      }
      if (topLevelCommas === 0) {
        const lineNo = chatSrc.slice(0, match.index).split('\n').length;
        depLessEffects.push(`${match[0]} at line ${lineNo}`);
      }
    }
    assert.deepEqual(depLessEffects, [], `ChatView.tsx has dependency-less effects: ${depLessEffects.join(', ')}`);

    // store.ts cancels host live delta timers on disconnect and re-exports narrow hooks
    const hostStatusBlock = storeSrc.slice(
      storeSrc.indexOf("case 'host.status':"),
      storeSrc.indexOf("case 'hosts.changed':"),
    );
    assert.match(hostStatusBlock, /cancelHostLiveDeltaTimers\(hostId\);/);
    assert.match(storeSrc, /\buseSessionStructure\b/);
    assert.match(storeSrc, /\buseSessionLive\b/);
    assert.match(storeSrc, /\bLIVE_DELTA_COALESCE_MS\b/);
    assert.match(storeSrc, /\bcreateDeltaCoalescer\b/);
  });
});
