import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  FILE_PANEL_POOL,
  PARKED_TTL_MS,
  RESIDENT_POOL,
  browserSessionIdFromPoolKey,
  createNativeWebPool,
  parseBrowserSessionPoolKey,
  shouldCloseBrowserPoolKeyForSession,
  shouldCloseBrowserPoolKeyOnSync,
} from '../src/nativeWebPool.ts';

function createFakeClock() {
  let nextId = 1;
  let now = 0;
  const timers = new Map();
  return {
    setTimer(fn, ms) {
      const id = nextId++;
      timers.set(id, { fn, due: now + ms });
      return id;
    },
    clearTimer(id) {
      timers.delete(id);
    },
    advance(ms) {
      now += ms;
      while (true) {
        let earliestId = null;
        let earliest = null;
        for (const [id, rec] of timers.entries()) {
          if (rec.due <= now && (!earliest || rec.due < earliest.due)) {
            earliestId = id;
            earliest = rec;
          }
        }
        if (earliestId === null) break;
        timers.delete(earliestId);
        earliest.fn();
      }
    },
    pendingCount() {
      return timers.size;
    },
  };
}

describe('nativeWebPool', () => {
  test('exposes expected pool capacities and TTL defaults', () => {
    assert.equal(FILE_PANEL_POOL, 5);
    assert.equal(RESIDENT_POOL, 16);
    assert.equal(PARKED_TTL_MS, 10 * 60_000);
  });

  test('FilePanel transient pool keeps 5 tabs, evicts oldest LRU on 6th, and expires after 10 min', () => {
    const clock = createFakeClock();
    const evicted = [];
    const pool = createNativeWebPool({
      onEvict: (entry, key) => evicted.push({ label: entry.label, key }),
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });

    for (let i = 1; i <= 5; i++) {
      pool.park(`local|web:https://tab${i}.example/`, { label: `fp-${i}` }, false);
    }
    assert.deepEqual(pool.sizes(), { resident: 0, transient: 5 });
    assert.equal(evicted.length, 0);

    // 6th transient tab evicts fp-1 (oldest) and cancels its timer
    pool.park('local|web:https://tab6.example/', { label: 'fp-6' }, false);
    assert.deepEqual(pool.sizes(), { resident: 0, transient: 5 });
    assert.deepEqual(evicted, [{ label: 'fp-1', key: 'local|web:https://tab1.example/' }]);
    assert.equal(clock.pendingCount(), 5);

    // Taking fp-2 removes it and cancels its idle timer
    const taken = pool.take('local|web:https://tab2.example/');
    assert.deepEqual(taken, { label: 'fp-2' });
    assert.equal(clock.pendingCount(), 4);

    // Advancing 10 minutes evicts the remaining 4 parked FilePanel tabs
    clock.advance(PARKED_TTL_MS);
    assert.deepEqual(pool.sizes(), { resident: 0, transient: 0 });
    assert.deepEqual(
      evicted.map((x) => x.label),
      ['fp-1', 'fp-3', 'fp-4', 'fp-5', 'fp-6'],
    );
    assert.equal(clock.pendingCount(), 0);
  });

  test('resident Browser Session pool never times out, is isolated from FilePanel, and enforces 16-tab LRU cap', () => {
    const clock = createFakeClock();
    const evicted = [];
    const pool = createNativeWebPool({
      onEvict: (entry, key) => evicted.push({ label: entry.label, key }),
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });

    // Park 8 resident Browser Session tabs (zero timers scheduled)
    for (let i = 1; i <= 8; i++) {
      pool.park(`bs:local:s${i}:bp-1:tab-1`, { label: `bs-${i}` }, true);
    }
    assert.equal(clock.pendingCount(), 0);

    // Flooding FilePanel with 10 tabs never evicts any resident Browser Session tab
    for (let i = 1; i <= 10; i++) {
      pool.park(`local|web:https://fp${i}.example/`, { label: `fp-${i}` }, false);
    }
    assert.deepEqual(pool.sizes(), { resident: 8, transient: 5 });
    assert.equal(
      evicted.some((x) => x.label.startsWith('bs-')),
      false,
    );

    // Even after 24 hours, all resident Browser Session tabs remain parked while FilePanel tabs expired
    clock.advance(24 * 60 * 60_000);
    assert.deepEqual(pool.sizes(), { resident: 8, transient: 0 });
    assert.equal(
      evicted.some((x) => x.label.startsWith('bs-')),
      false,
    );

    // Revisit bs-1 so it becomes most-recently-used before filling past RESIDENT_POOL (16)
    const bs1 = pool.take('bs:local:s1:bp-1:tab-1');
    assert.deepEqual(bs1, { label: 'bs-1' });
    pool.park('bs:local:s1:bp-1:tab-1', bs1, true);

    for (let i = 9; i <= 17; i++) {
      pool.park(`bs:local:s${i}:bp-1:tab-1`, { label: `bs-${i}` }, true);
    }
    assert.deepEqual(pool.sizes(), { resident: 16, transient: 0 });
    // bs-2 was oldest untouched, so bs-2 is evicted while bs-1 stays
    assert.equal(pool.has('bs:local:s1:bp-1:tab-1'), true);
    assert.equal(pool.has('bs:local:s2:bp-1:tab-1'), false);
    assert.equal(evicted[evicted.length - 1].label, 'bs-2');
  });

  test('evictByLabel, closeClosedTabs, and closeMatching operate across both pools', () => {
    const clock = createFakeClock();
    const evicted = [];
    const pool = createNativeWebPool({
      onEvict: (entry, key) => evicted.push({ label: entry.label, key }),
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });

    pool.park('bs:local:s1:bp-1:tab-1', { label: 'bs-1a' }, true);
    pool.park('bs:local:s1:bp-1:tab-2', { label: 'bs-1b' }, true);
    pool.park('bs:local:s2:bp-1:tab-1', { label: 'bs-2a' }, true);
    pool.park('local|web:https://a.example/', { label: 'fp-a' }, false);
    pool.park('local|web:https://b.example/', { label: 'fp-b' }, false);

    // Crashed parked resident webview is evicted by label
    assert.deepEqual(pool.evictByLabel('bs-1a'), { label: 'bs-1a' });
    assert.equal(pool.has('bs:local:s1:bp-1:tab-1'), false);

    // Closing a tab in registerWebTabs closes it from either pool
    const closedTabs = pool.closeClosedTabs(
      ['bs:local:s1:bp-1:tab-2', 'local|web:https://a.example/'],
      (k) => k === 'local|web:https://a.example/',
    );
    assert.equal(closedTabs, 1);
    assert.equal(pool.has('bs:local:s1:bp-1:tab-2'), false);
    assert.equal(pool.has('local|web:https://a.example/'), true);

    // Switching engine Native -> CDP or deleting session s2 clears all matching resident entries
    pool.park('bs:local:s2:bp-1:tab-2', { label: 'bs-2b' }, true);
    const closedEngineSwitch = pool.closeMatching((k) => k.startsWith('bs:local:s2:'));
    assert.equal(closedEngineSwitch, 2);
    assert.deepEqual(pool.sizes(), { resident: 0, transient: 2 });

    // Host eviction clears both remaining FilePanel tabs and their timers
    const closedHost = pool.closeMatching((k) => k.startsWith('bs:local:') || k.startsWith('local|'));
    assert.equal(closedHost, 2);
    assert.deepEqual(pool.sizes(), { resident: 0, transient: 0 });
    assert.equal(clock.pendingCount(), 0);
  });

  test('browserSessionIdFromPoolKey parses session IDs for session-list reconciliation', () => {
    assert.equal(browserSessionIdFromPoolKey('bs:local:sid-123:bp-abc:tab-1', 'local'), 'sid-123');
    assert.equal(browserSessionIdFromPoolKey('bs:remote:1:sid-456:bp-abc:tab-1', 'remote:1'), 'sid-456');
    assert.equal(browserSessionIdFromPoolKey('bs:other:sid-123:bp-abc:tab-1', 'local'), null);
    assert.equal(browserSessionIdFromPoolKey('local|web:https://example.com/', 'local'), null);

    const clock = createFakeClock();
    const evicted = [];
    const pool = createNativeWebPool({
      onEvict: (entry) => evicted.push(entry.label),
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });
    pool.park('bs:local:live-1:bp-1:tab-1', { label: 'live' }, true);
    pool.park('bs:local:gone-2:bp-1:tab-1', { label: 'gone' }, true);
    pool.park('local|web:https://keep.example/', { label: 'fp' }, false);

    const liveIds = new Set(['live-1']);
    pool.closeMatching((k) => {
      const sid = browserSessionIdFromPoolKey(k, 'local');
      return !!sid && !liveIds.has(sid);
    });
    assert.deepEqual(evicted, ['gone']);
    assert.equal(pool.has('bs:local:live-1:bp-1:tab-1'), true);
    assert.equal(pool.has('local|web:https://keep.example/'), true);
  });

  test('cross-client engine switch to CDP or profile switch invalidates parked resident webviews', () => {
    assert.deepEqual(parseBrowserSessionPoolKey('bs:local:sid-1:bp-a:tab-1', 'local'), {
      sessionId: 'sid-1',
      profileId: 'bp-a',
    });
    assert.equal(parseBrowserSessionPoolKey('local|web:https://example.com/', 'local'), null);

    const clock = createFakeClock();
    const evicted = [];
    const pool = createNativeWebPool({
      onEvict: (entry) => evicted.push(entry.label),
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
    });
    pool.park('bs:local:s1:bp-a:tab-1', { label: 's1-a1' }, true);
    pool.park('bs:local:s1:bp-a:tab-2', { label: 's1-a2' }, true);
    pool.park('bs:local:s2:bp-a:tab-1', { label: 's2-a1' }, true);
    pool.park('bs:local:s3:bp-old:tab-1', { label: 's3-old' }, true);
    pool.park('local|web:https://keep.example/', { label: 'fp-1' }, false);

    // Same native engine + same profile keeps s1 resident
    pool.closeMatching((k) =>
      shouldCloseBrowserPoolKeyForSession(k, 'local', {
        id: 's1',
        tool: 'browser',
        browser: { engine: 'native', profileId: 'bp-a' },
      }),
    );
    assert.deepEqual(evicted, []);

    // Another client (mobile / yi-web) switches s1 -> cdp: both parked tabs of s1 are closed
    pool.closeMatching((k) =>
      shouldCloseBrowserPoolKeyForSession(k, 'local', {
        id: 's1',
        tool: 'browser',
        browser: { engine: 'cdp', profileId: 'bp-a' },
      }),
    );
    assert.deepEqual(evicted, ['s1-a1', 's1-a2']);
    assert.equal(pool.has('bs:local:s1:bp-a:tab-1'), false);
    assert.equal(pool.has('bs:local:s2:bp-a:tab-1'), true);

    // Container switch on s3 closes old profile bp-old while leaving s2 and FilePanel intact
    pool.closeMatching((k) =>
      shouldCloseBrowserPoolKeyForSession(k, 'local', {
        id: 's3',
        tool: 'browser',
        browser: { engine: 'native', profileId: 'bp-new' },
      }),
    );
    assert.deepEqual(evicted, ['s1-a1', 's1-a2', 's3-old']);
    assert.equal(pool.has('bs:local:s3:bp-old:tab-1'), false);
    assert.equal(pool.has('bs:local:s2:bp-a:tab-1'), true);
    assert.equal(pool.has('local|web:https://keep.example/'), true);

    // Full host session.list sync catches offline deletion, CDP switch, and profile switch
    pool.park('bs:local:s4:bp-a:tab-1', { label: 's4-cdp' }, true);
    pool.park('bs:local:s5:bp-a:tab-1', { label: 's5-moved' }, true);
    pool.park('bs:local:s6:bp-a:tab-1', { label: 's6-deleted' }, true);
    const byId = new Map([
      ['s2', { id: 's2', tool: 'browser', browser: { engine: 'native', profileId: 'bp-a' } }],
      ['s4', { id: 's4', tool: 'browser', browser: { engine: 'cdp', profileId: 'bp-a' } }],
      ['s5', { id: 's5', tool: 'browser', browser: { engine: 'native', profileId: 'bp-b' } }],
    ]);
    pool.closeMatching((k) => shouldCloseBrowserPoolKeyOnSync(k, 'local', byId));
    assert.deepEqual(evicted, ['s1-a1', 's1-a2', 's3-old', 's4-cdp', 's5-moved', 's6-deleted']);
    assert.equal(pool.has('bs:local:s2:bp-a:tab-1'), true);
    assert.equal(pool.has('local|web:https://keep.example/'), true);
  });
});
