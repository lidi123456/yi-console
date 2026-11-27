import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  pickDefaultHostId,
  pickPreviousSession,
  pruneViewHistory,
  RECENT_SESSION_LIMIT,
  recordSessionVisit,
  resolveAfterSessionRemoval,
  sameNavView,
} from '../src/sessionNav.ts';

const sView = (hostId, sessionId, seq) =>
  seq !== undefined ? { kind: 'session', hostId, sessionId, seq } : { kind: 'session', hostId, sessionId };
const newView = () => ({ kind: 'new' });
const homeView = () => ({ kind: 'home' });
const prefsView = () => ({ kind: 'prefs' });

describe('sessionNav', () => {
  test('recordSessionVisit deduplicates, reorders, and enforces limit', () => {
    let recent = [];
    recent = recordSessionVisit(recent, { hostId: 'h1', sessionId: 's1' });
    recent = recordSessionVisit(recent, { hostId: 'h1', sessionId: 's2' });
    recent = recordSessionVisit(recent, { hostId: 'h1', sessionId: 's1' });
    assert.deepEqual(recent, [
      { hostId: 'h1', sessionId: 's2' },
      { hostId: 'h1', sessionId: 's1' },
    ]);

    // Ignores empty ids
    assert.deepEqual(recordSessionVisit(recent, { hostId: '', sessionId: 's3' }), recent);

    // Enforces limit cap from oldest end
    let capped = [];
    for (let i = 0; i < RECENT_SESSION_LIMIT + 5; i++) {
      capped = recordSessionVisit(capped, { hostId: 'h1', sessionId: `s${i}` });
    }
    assert.equal(capped.length, RECENT_SESSION_LIMIT);
    assert.equal(capped[0].sessionId, 's5');
    assert.equal(capped[capped.length - 1].sessionId, `s${RECENT_SESSION_LIMIT + 4}`);
  });

  test('single and sequential deletions return to previous visited sessions', () => {
    // Visit A -> B, delete B -> returns to A
    const r1 = resolveAfterSessionRemoval({
      recent: [
        { hostId: 'h1', sessionId: 'A' },
        { hostId: 'h1', sessionId: 'B' },
      ],
      past: [newView(), sView('h1', 'A')],
      future: [],
      currentView: sView('h1', 'B'),
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'B',
      isValidFallback: () => true,
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(r1.changedView, true);
    assert.deepEqual(r1.nextView, sView('h1', 'A'));
    assert.deepEqual(r1.recent, [{ hostId: 'h1', sessionId: 'A' }]);
    assert.deepEqual(r1.past, [newView()]);
    assert.deepEqual(r1.future, []);

    // Sequential: A -> B -> C, delete C -> B, then delete B -> A
    const rC = resolveAfterSessionRemoval({
      recent: [
        { hostId: 'h1', sessionId: 'A' },
        { hostId: 'h1', sessionId: 'B' },
        { hostId: 'h1', sessionId: 'C' },
      ],
      past: [newView(), sView('h1', 'A'), sView('h1', 'B')],
      future: [],
      currentView: sView('h1', 'C'),
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'C',
      isValidFallback: () => true,
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(rC.changedView, true);
    assert.deepEqual(rC.nextView, sView('h1', 'B'));
    assert.deepEqual(rC.past, [newView(), sView('h1', 'A')]);

    const rB = resolveAfterSessionRemoval({
      recent: rC.recent,
      past: rC.past,
      future: rC.future,
      currentView: rC.nextView,
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'B',
      isValidFallback: () => true,
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(rB.changedView, true);
    assert.deepEqual(rB.nextView, sView('h1', 'A'));
    assert.deepEqual(rB.past, [newView()]);
  });

  test('returns to previous session even when non-session views were visited in between', () => {
    const res = resolveAfterSessionRemoval({
      recent: [
        { hostId: 'h1', sessionId: 'A' },
        { hostId: 'h1', sessionId: 'B' },
      ],
      past: [newView(), sView('h1', 'A'), prefsView(), homeView()],
      future: [],
      currentView: sView('h1', 'B'),
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'B',
      isValidFallback: () => true,
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(res.changedView, true);
    assert.deepEqual(res.nextView, sView('h1', 'A'));
    assert.deepEqual(res.past, [newView(), sView('h1', 'A'), prefsView(), homeView()]);
  });

  test('deleting a non-current session keeps current view and prunes MRU and stacks', () => {
    const res = resolveAfterSessionRemoval({
      recent: [
        { hostId: 'h1', sessionId: 'A' },
        { hostId: 'h1', sessionId: 'X' },
        { hostId: 'h1', sessionId: 'A' },
        { hostId: 'h1', sessionId: 'B' },
      ].reduce((acc, x) => recordSessionVisit(acc, x), []),
      past: [newView(), sView('h1', 'A'), sView('h1', 'X'), sView('h1', 'A')],
      future: [sView('h1', 'X')],
      currentView: sView('h1', 'B'),
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'X',
      isValidFallback: () => true,
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(res.changedView, false);
    assert.deepEqual(res.nextView, sView('h1', 'B'));
    assert.deepEqual(res.recent, [
      { hostId: 'h1', sessionId: 'A' },
      { hostId: 'h1', sessionId: 'B' },
    ]);
    assert.deepEqual(res.past, [newView(), sView('h1', 'A')]);
    assert.deepEqual(res.future, []);
  });

  test('deleting current session after goBack returns to previous active session and cleans future', () => {
    // Visited A -> B -> C, backed to B, backed to A (recent ends with C, B, A; past=[New], future=[C, B])
    const res = resolveAfterSessionRemoval({
      recent: [
        { hostId: 'h1', sessionId: 'C' },
        { hostId: 'h1', sessionId: 'B' },
        { hostId: 'h1', sessionId: 'A' },
      ],
      past: [newView()],
      future: [sView('h1', 'C'), sView('h1', 'B')],
      currentView: sView('h1', 'A'),
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'A',
      isValidFallback: () => true,
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(res.changedView, true);
    assert.deepEqual(res.nextView, sView('h1', 'B'));
    assert.deepEqual(res.past, [newView()]);
    assert.deepEqual(res.future, [sView('h1', 'C')]);
  });

  test('prunes and deduplicates session views visited with seq from search', () => {
    assert.equal(sameNavView(sView('h1', 'A', 42), sView('h1', 'A')), true);
    assert.equal(sameNavView(sView('h1', 'A', 42), sView('h1', 'B', 42)), false);

    const searchView = { kind: 'search', q: 'bug' };
    const res = resolveAfterSessionRemoval({
      recent: [
        { hostId: 'h1', sessionId: 'A' },
        { hostId: 'h1', sessionId: 'B' },
      ],
      past: [newView(), searchView, sView('h1', 'A', 42)],
      future: [sView('h1', 'B', 99)],
      currentView: sView('h1', 'B'),
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'B',
      isValidFallback: () => true,
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(res.changedView, true);
    assert.deepEqual(res.nextView, sView('h1', 'A'));
    assert.deepEqual(res.past, [newView(), searchView]);
    assert.deepEqual(res.future, []);

    const cleaned = pruneViewHistory(
      [newView(), sView('h1', 'A', 1), sView('h1', 'X'), sView('h1', 'A', 2)],
      [],
      sView('h1', 'B'),
      (v) => v.kind === 'session' && v.sessionId === 'X',
    );
    assert.deepEqual(cleaned.past, [newView(), sView('h1', 'A', 1)]);
  });

  test('falls back to New Session when no valid previous session remains', () => {
    const res = resolveAfterSessionRemoval({
      recent: [
        { hostId: 'h1', sessionId: 'disconnected' },
        { hostId: 'h1', sessionId: 'deleting' },
        { hostId: 'h1', sessionId: 'A' },
      ],
      past: [newView()],
      future: [],
      currentView: sView('h1', 'A'),
      isRemovedSession: (r) => r.hostId === 'h1' && r.sessionId === 'A',
      isValidFallback: (r) => r.sessionId !== 'disconnected' && r.sessionId !== 'deleting',
      makeSessionView: (r) => sView(r.hostId, r.sessionId),
      fallbackView: newView(),
    });
    assert.equal(res.changedView, true);
    assert.deepEqual(res.nextView, newView());
    assert.deepEqual(res.past, []);
    assert.equal(
      pickPreviousSession([{ hostId: 'h1', sessionId: 'disconnected' }], () => false),
      null,
    );
  });

  test('pickDefaultHostId prefers connected lastHostId and falls back cleanly', () => {
    assert.equal(
      pickDefaultHostId(
        [
          { id: 'local', connected: true },
          { id: 'remote', connected: true },
        ],
        'remote',
      ),
      'remote',
    );
    assert.equal(
      pickDefaultHostId(
        [
          { id: 'local', connected: true },
          { id: 'remote', connected: false },
        ],
        'remote',
      ),
      'local',
    );
    assert.equal(
      pickDefaultHostId(
        [
          { id: 'local', connected: false },
          { id: 'remote', connected: false },
        ],
        'local',
      ),
      '',
    );
  });
});
