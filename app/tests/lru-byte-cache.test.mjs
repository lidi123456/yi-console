import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { createPromiseByteLru } from '../src/lruByteCache.ts';

describe('lruByteCache', () => {
  test('enforces entry count LRU with touch-on-get and prefix cleanup', async () => {
    let calls = 0;
    const cache = createPromiseByteLru({
      maxEntries: 2,
      maxBytes: 1024,
      sizeOf: (v) => v.length,
    });

    assert.equal(await cache.getOrLoad('h1/s1/a', async () => `v${++calls}`), 'v1');
    assert.equal(await cache.getOrLoad('h1/s1/b', async () => `v${++calls}`), 'v2');
    // Touch 'a' so 'b' becomes oldest
    assert.equal(await cache.getOrLoad('h1/s1/a', async () => `v${++calls}`), 'v1');
    assert.equal(calls, 2);

    assert.equal(await cache.getOrLoad('h2/s2/c', async () => `v${++calls}`), 'v3');
    assert.equal(cache.get('h1/s1/a') !== undefined, true);
    assert.equal(cache.get('h1/s1/b'), undefined);
    assert.equal(cache.get('h2/s2/c') !== undefined, true);
    assert.equal(cache.stats().entries, 2);

    assert.equal(cache.deletePrefix('h1/s1/'), 1);
    assert.equal(cache.get('h1/s1/a'), undefined);
    assert.equal(cache.get('h2/s2/c') !== undefined, true);
    assert.equal(cache.stats().entries, 1);
  });

  test('getSync returns undefined while in-flight and returns resolved values synchronously without flashing', async () => {
    const cache = createPromiseByteLru({
      maxEntries: 4,
      maxBytes: 1024,
      sizeOf: (v) => v.length,
    });

    let resolvePending;
    const deferred = new Promise((resolve) => {
      resolvePending = resolve;
    });
    const p = cache.getOrLoad('img1', () => deferred);
    assert.equal(cache.getSync('img1'), undefined, 'in-flight entry must not report a sync value yet');
    resolvePending('data:image/png;base64,AAA');
    assert.equal(await p, 'data:image/png;base64,AAA');
    assert.equal(cache.getSync('img1'), 'data:image/png;base64,AAA');

    cache.delete('img1');
    assert.equal(cache.getSync('img1'), undefined);
  });

  test('enforces byte budget, drops oversized single items, and evicts rejected promises', async () => {
    const cache = createPromiseByteLru({
      maxEntries: 10,
      maxBytes: 10,
      sizeOf: (v) => v.length,
    });

    await cache.getOrLoad('k1', async () => '123456'); // 6 bytes
    await cache.getOrLoad('k2', async () => '123456'); // 6 bytes -> evicts k1
    assert.equal(cache.get('k1'), undefined);
    assert.equal(cache.get('k2') !== undefined, true);
    assert.equal(cache.stats().bytes, 6);

    // Oversized single item resolves cleanly to caller without staying pinned in cache
    const huge = await cache.getOrLoad('huge', async () => 'x'.repeat(20));
    assert.equal(huge.length, 20);
    assert.equal(cache.get('huge'), undefined);
    assert.equal(cache.stats().entries, 1);
    assert.equal(cache.stats().bytes, 6);

    // Rejected load removes itself so a subsequent attempt retries
    let attempt = 0;
    await assert.rejects(
      () =>
        cache.getOrLoad('flaky', async () => {
          attempt++;
          throw new Error('boom');
        }),
      /boom/,
    );
    assert.equal(cache.get('flaky'), undefined);
    assert.equal(
      await cache.getOrLoad('flaky', async () => {
        attempt++;
        return 'ok';
      }),
      'ok',
    );
    assert.equal(attempt, 2);
  });
});
