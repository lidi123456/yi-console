import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { charRangeToUtf16 } from '../src/gotoCols.ts';
import {
  buildGrepReplaceOpts,
  dirtyDraftSignature,
  isGrepStale,
  isGrepStaleWithLiveDirty,
} from '../src/grepState.ts';
import { createDirtyDraftCache } from '../src/draftCache.ts';

describe('charRangeToUtf16', () => {
  test('maps ASCII and BMP CJK offsets 1:1', () => {
    const line = 'const 中文 = target;';
    assert.deepEqual(charRangeToUtf16(line, 11, 6), { from: 11, to: 17 });
    assert.equal(line.slice(11, 17), 'target');
  });

  test('maps offsets past surrogate-pair emojis accurately', () => {
    const line = '🚀 emoji 🔥 target end';
    // Scalar index of 'target': '🚀'(0), ' '(1), e(2) m(3) o(4) j(5) i(6), ' '(7), '🔥'(8), ' '(9), 'target'(10..16)
    const r = charRangeToUtf16(line, 10, 6);
    assert.deepEqual(r, { from: 12, to: 18 });
    assert.equal(line.slice(r.from, r.to), 'target');
  });

  test('handles emoji inside match, zero-length caret, and clamps out-of-bounds', () => {
    const line = 'a🚀b';
    assert.deepEqual(charRangeToUtf16(line, 0, 3), { from: 0, to: 4 });
    assert.deepEqual(charRangeToUtf16(line, 2, 0), { from: 3, to: 3 });
    assert.deepEqual(charRangeToUtf16(line, 3, 0), { from: 4, to: 4 });
    assert.deepEqual(charRangeToUtf16(line, 99, 5), { from: 4, to: 4 });
    assert.deepEqual(charRangeToUtf16(line, 1, 50), { from: 1, to: 4 });
  });
});

describe('grepState', () => {
  const base = {
    root: '/repo',
    query: 'foo',
    caseSensitive: false,
    wholeWord: false,
    regex: false,
    include: '',
    exclude: '',
    openOnly: false,
    openKey: '',
    withRep: true,
    replace: 'bar',
    preserveCase: false,
    dirtyKey: '',
  };

  test('detects staleness across query, flags, replace text, and dirty edits', () => {
    assert.equal(isGrepStale(undefined, base), true);
    assert.equal(isGrepStale(base, { ...base }), false);
    assert.equal(isGrepStale(base, { ...base, query: 'baz' }), true);
    assert.equal(isGrepStale(base, { ...base, caseSensitive: true }), true);
    assert.equal(isGrepStale(base, { ...base, regex: true }), true);
    assert.equal(isGrepStale(base, { ...base, wholeWord: true }), true);
    assert.equal(isGrepStale(base, { ...base, include: '*.ts' }), true);
    assert.equal(isGrepStale(base, { ...base, exclude: 'dist' }), true);
    assert.equal(isGrepStale(base, { ...base, openOnly: true }), true);
    assert.equal(isGrepStale(base, { ...base, replace: 'qux' }), true);
    assert.equal(isGrepStale(base, { ...base, preserveCase: true }), true);
    assert.equal(isGrepStale(base, { ...base, dirtyKey: dirtyDraftSignature({ rel: 'a.ts', draft: 'x' }) }), true);
    // When replace panel is closed (withRep=false), replace string changes do not invalidate search results
    assert.equal(isGrepStale({ ...base, withRep: false }, { ...base, withRep: false, replace: 'other' }), false);

    // Synchronous live draft edits inside CodeEditor's debounce window must mark stale before React state catches up
    const v1 = { rel: 'a.ts', draft: 'foo v1' };
    const snapV1 = { ...base, dirtyKey: dirtyDraftSignature(v1) };
    assert.equal(isGrepStaleWithLiveDirty(snapV1, snapV1, v1, v1), false);
    assert.equal(isGrepStaleWithLiveDirty(snapV1, snapV1, { rel: 'a.ts', draft: 'foo v2' }, v1), true);
    // Saving/clearing the draft synchronously while React `dirty` still holds v1 must also mark stale
    assert.equal(isGrepStaleWithLiveDirty(snapV1, snapV1, null, v1), true);
  });

  test('buildGrepReplaceOpts reads only from snapshotted params', () => {
    assert.deepEqual(buildGrepReplaceOpts(base), {
      root: '/repo',
      query: 'foo',
      caseSensitive: false,
      wholeWord: false,
      regex: false,
      replace: 'bar',
      preserveCase: false,
    });
  });
});

describe('dirtyDraftCache', () => {
  test('saves, restores, removes clean entries, and evicts LRU by entry count and bytes', () => {
    const cache = createDirtyDraftCache(2, 100);
    cache.set('h1', '/a.txt', { draft: 'abc', content: 'old', modified: 10, size: 3 });
    assert.deepEqual(cache.get('h1', '/a.txt'), { draft: 'abc', content: 'old', modified: 10, size: 3 });

    // Saving clean buffer deletes existing entry
    cache.set('h1', '/a.txt', { draft: 'old', content: 'old', modified: 10, size: 3 });
    assert.equal(cache.get('h1', '/a.txt'), null);
    assert.equal(cache.stats().size, 0);

    // LRU entry-count eviction preserves most recently accessed key
    cache.set('h1', '/a.txt', { draft: '1', content: '0', modified: 1, size: 1 });
    cache.set('h1', '/b.txt', { draft: '2', content: '0', modified: 2, size: 1 });
    assert.ok(cache.get('h1', '/a.txt')); // refreshes '/a.txt'
    cache.set('h1', '/c.txt', { draft: '3', content: '0', modified: 3, size: 1 });
    assert.equal(cache.get('h1', '/b.txt'), null);
    assert.ok(cache.get('h1', '/a.txt'));
    assert.ok(cache.get('h1', '/c.txt'));

    // Byte-cap eviction (maxBytes = 100; 25+25 chars = 100 UTF-16 bytes evicts both 4-byte entries)
    cache.set('h1', '/big.txt', { draft: 'x'.repeat(25), content: 'y'.repeat(25), modified: 4, size: 25 });
    assert.equal(cache.stats().size, 1);
    assert.equal(cache.stats().totalBytes, 100);
    assert.ok(cache.get('h1', '/big.txt'));

    cache.clearHost('h1');
    assert.equal(cache.stats().size, 0);
  });
});
