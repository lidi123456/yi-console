import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  HostSingleFlightRunner,
  SessionSearchCache,
  buildCrossHostMessageMatches,
  buildHostMessageMatches,
  extractHostLastSeqSignature,
  normalizeSearchQueryKey,
  shouldTriggerContentSearch,
  splitHighlightSegments,
  tokenizeSearchQuery,
} from '../src/sessionContentSearchCore.ts';

function makeSession(overrides = {}) {
  return {
    id: 's1',
    tool: 'shell',
    mode: 'structured',
    cwd: '/repo/yi-console',
    title: 'Gateway timeout',
    status: 'idle',
    externalId: 'e1',
    createdAt: 1000,
    updatedAt: 2000,
    lastSeq: 10,
    pendingPermissions: 0,
    usage: {
      inputTokens: 0,
      outputTokens: 0,
      cacheReadTokens: 0,
      cacheWriteTokens: 0,
      costUsd: 0,
      credits: 0,
    },
    ...overrides,
  };
}

describe('sessionContentSearchCore', () => {
  test('tokenizeSearchQuery splits, deduplicates, lowercases, and caps at 8', () => {
    assert.deepEqual(tokenizeSearchQuery('  Nginx  超时   nginx  502 '), ['nginx', '超时', '502']);
    assert.equal(normalizeSearchQueryKey('  NGINX   502 '), 'nginx 502');
    assert.equal(tokenizeSearchQuery('a b c d e f g h i j').length, 8);
  });

  test('shouldTriggerContentSearch enforces >= 2 code points on at least one token', () => {
    assert.equal(shouldTriggerContentSearch(''), false);
    assert.equal(shouldTriggerContentSearch('a'), false);
    assert.equal(shouldTriggerContentSearch('的'), false);
    assert.equal(shouldTriggerContentSearch('🔥'), false);
    assert.equal(shouldTriggerContentSearch('a b'), false);
    assert.equal(shouldTriggerContentSearch('db'), true);
    assert.equal(shouldTriggerContentSearch('登录'), true);
    assert.equal(shouldTriggerContentSearch('a nginx'), true);
    assert.equal(shouldTriggerContentSearch('🔥🔥'), true);
  });

  test('splitHighlightSegments merges overlapping multi-term matches and handles Turkish I', () => {
    const segs = splitHighlightSegments('排查 Nginx upstream 超时配置', 'nginx 超时');
    assert.deepEqual(segs, [
      { text: '排查 ', hit: false },
      { text: 'Nginx', hit: true },
      { text: ' upstream ', hit: false },
      { text: '超时', hit: true },
      { text: '配置', hit: false },
    ]);

    // Overlapping/adjacent tokens merge into one highlight span
    const merged = splitHighlightSegments('foobar', 'foo oob');
    assert.deepEqual(merged, [
      { text: 'foob', hit: true },
      { text: 'ar', hit: false },
    ]);

    // Rare Unicode case-folding that changes UTF-16 length (U+0130)
    const turkish = splitHighlightSegments('İstanbul nginx', 'nginx');
    assert.deepEqual(turkish, [
      { text: 'İstanbul ', hit: false },
      { text: 'nginx', hit: true },
    ]);
  });

  test('extractHostLastSeqSignature ignores streaming metadata churn and array reorders, invalidating on lastSeq/count changes', () => {
    const base = [makeSession({ id: 'a', lastSeq: 5, updatedAt: 100 }), makeSession({ id: 'b', lastSeq: 8, updatedAt: 200 })];
    const streamingUpdate = [
      makeSession({ id: 'b', lastSeq: 8, updatedAt: 200 }),
      makeSession({ id: 'a', lastSeq: 5, updatedAt: 999, status: 'running' }),
    ];
    assert.equal(extractHostLastSeqSignature(base), extractHostLastSeqSignature(streamingUpdate));

    const committed = [makeSession({ id: 'a', lastSeq: 6, updatedAt: 999 }), makeSession({ id: 'b', lastSeq: 8, updatedAt: 200 })];
    assert.notEqual(extractHostLastSeqSignature(base), extractHostLastSeqSignature(committed));

    const removed = [makeSession({ id: 'b', lastSeq: 8, updatedAt: 200 })];
    assert.notEqual(extractHostLastSeqSignature(base), extractHostLastSeqSignature(removed));
  });

  test('buildHostMessageMatches deduplicates upper hits, filters by predicate, and sorts ts DESC', () => {
    const s1 = makeSession({ id: 's1', status: 'running' });
    const s2 = makeSession({ id: 's2', status: 'idle' });
    const s3 = makeSession({ id: 's3', status: 'running' });
    const hits = [
      { sessionId: 's1', seq: 4, ts: 100, snippet: 'hit 1', matchCount: 1 },
      { sessionId: 's2', seq: 9, ts: 300, snippet: 'hit 2', matchCount: 3 },
      { sessionId: 's3', seq: 7, ts: 250, snippet: 'hit 3', matchCount: 2 },
    ];
    const matched = buildHostMessageMatches(hits, [s1, s2, s3], new Set(['s1']), (s) => s.status === 'running');
    assert.deepEqual(
      matched.map((m) => m.session.id),
      ['s3'],
    );

    const allRunningAndIdle = buildHostMessageMatches(hits, [s1, s2, s3], new Set(['s1']), () => true);
    assert.deepEqual(
      allRunningAndIdle.map((m) => m.session.id),
      ['s2', 's3'],
    );
  });

  test('buildCrossHostMessageMatches deduplicates both sessions and Bot sessionIds across hosts', () => {
    const localSess = [makeSession({ id: 'l1' }), makeSession({ id: 'bot-s1' })];
    const gpuSess = [makeSession({ id: 'g1' })];
    const hitsByHost = {
      local: [
        { sessionId: 'l1', seq: 2, ts: 100, snippet: 'local hit', matchCount: 1 },
        { sessionId: 'bot-s1', seq: 5, ts: 500, snippet: 'bot hit', matchCount: 2 },
      ],
      gpu: [{ sessionId: 'g1', seq: 8, ts: 300, snippet: 'gpu hit', matchCount: 4 }],
    };
    // Exclude bot-s1 because the Bot card already matched in the upper section
    const excluded = new Set(['local::bot-s1']);
    const merged = buildCrossHostMessageMatches(
      hitsByHost,
      { local: localSess, gpu: gpuSess },
      excluded,
      () => true,
      10,
    );
    assert.deepEqual(
      merged.map((m) => `${m.hostId}::${m.session.id}`),
      ['gpu::g1', 'local::l1'],
    );
  });

  test('SessionSearchCache enforces TTL, lastSeq invalidation, limit coverage, LRU cap, and reconnect reset', () => {
    const cache = new SessionSearchCache({ maxPerBucket: 2, ttlMs: 1000 });
    const h = [{ sessionId: 's1', seq: 1, ts: 10, snippet: 'x', matchCount: 1 }];
    cache.set('local', 'host', 'q1', 'sig1', 50, h, 1000);
    cache.set('local', 'host', 'q2', 'sig1', 50, h, 1000);
    assert.deepEqual(cache.get('local', 'host', 'q1', 'sig1', 50, 1500), h);
    // Adding q3 evicts LRU (q2, since q1 was just touched)
    cache.set('local', 'host', 'q3', 'sig1', 50, h, 1500);
    assert.equal(cache.get('local', 'host', 'q2', 'sig1', 50, 1500), null);
    assert.deepEqual(cache.get('local', 'host', 'q1', 'sig1', 50, 1500), h);
    // TTL expiry
    assert.equal(cache.get('local', 'host', 'q1', 'sig1', 50, 2501), null);
    // Signature invalidation
    assert.equal(cache.get('local', 'host', 'q3', 'sig2', 50, 1600), null);

    // Limit coverage: truncated Palette result (20 of 20) must NOT satisfy Sidebar limit=50
    const twenty = Array.from({ length: 20 }, (_, i) => ({
      sessionId: `s${i}`,
      seq: i + 1,
      ts: 1000 - i,
      snippet: 'hit',
      matchCount: 1,
    }));
    cache.set('local', 'host', 'trunc', 'sig3', 20, twenty, 2000);
    assert.equal(cache.get('local', 'host', 'trunc', 'sig3', 20, 2100)?.length, 20);
    assert.equal(cache.get('local', 'host', 'trunc', 'sig3', 50, 2100), null);

    // Exhaustive smaller-limit result (3 < 20) DOES satisfy larger limit=50
    cache.set('local', 'host', 'small', 'sig3', 20, twenty.slice(0, 3), 2000);
    assert.equal(cache.get('local', 'host', 'small', 'sig3', 50, 2100)?.length, 3);

    // Larger-limit result (50) satisfies smaller limit=20 (sliced) and resists downgrade
    const thirty = Array.from({ length: 30 }, (_, i) => ({
      sessionId: `b${i}`,
      seq: i + 1,
      ts: 2000 - i,
      snippet: 'hit',
      matchCount: 1,
    }));
    cache.set('local', 'host', 'trunc', 'sig3', 50, thirty, 2200);
    assert.equal(cache.get('local', 'host', 'trunc', 'sig3', 50, 2250)?.length, 30);
    assert.equal(cache.get('local', 'host', 'trunc', 'sig3', 20, 2250)?.length, 20);
    cache.set('local', 'host', 'trunc', 'sig3', 20, twenty, 2260);
    assert.equal(cache.get('local', 'host', 'trunc', 'sig3', 50, 2270)?.length, 30);

    // Unsupported daemon flag clears automatically when connection version changes
    cache.markUnsupported('ssh1', 'connected:0.9.0');
    assert.equal(cache.isUnsupported('ssh1', 'connected:0.9.0'), true);
    assert.equal(cache.isUnsupported('ssh1', 'connected:0.12.0'), false);
  });

  test('HostSingleFlightRunner serializes requests per host and collapses intermediate queries', async () => {
    const started = [];
    const resolvers = [];
    const completed = [];
    const runner = new HostSingleFlightRunner(
      (hostId, _scope, job) => {
        started.push(`${hostId}:${job.query}:${job.runId}`);
        return new Promise((resolve) => {
          resolvers.push(() => resolve([{ sessionId: 's1', seq: 1, ts: 1, snippet: job.query, matchCount: 1 }]));
        });
      },
      (_hostId, _scope, job, hits) => {
        if (hits) completed.push(`${job.query}:${job.runId}`);
      },
    );

    const makeJob = (query, runId) => ({ runId, query, queryKey: query, limit: 50, signature: 'sig', connKey: 'c1' });
    runner.enqueue('local', 'host', makeJob('ng', 1));
    runner.enqueue('local', 'host', makeJob('ngi', 2));
    runner.enqueue('local', 'host', makeJob('nginx', 3));

    // Strictly 1 request in flight while 'ng' has not resolved
    assert.deepEqual(started, ['local:ng:1']);
    resolvers.shift()();
    await new Promise((r) => setTimeout(r, 0));

    // Intermediate 'ngi' was collapsed; only latest 'nginx' runs next
    assert.deepEqual(started, ['local:ng:1', 'local:nginx:3']);
    resolvers.shift()();
    await new Promise((r) => setTimeout(r, 0));

    assert.deepEqual(completed, ['ng:1', 'nginx:3']);
  });
});
