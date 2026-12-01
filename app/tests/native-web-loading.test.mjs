import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { createNativeWebStateTracker } from '../src/nativeWebState.ts';

describe('nativeWebState tracker', () => {
  test('tracks fresh open until loaded event clears loading', () => {
    const s = createNativeWebStateTracker();
    s.markLoading('webtab-1', true);
    assert.equal(s.isLoading('webtab-1'), true);

    s.recordEvent('webtab-1', { kind: 'loading', url: 'https://gemini.google.com/app' });
    assert.equal(s.isLoading('webtab-1'), true);
    assert.equal(s.lastUrl('webtab-1'), 'https://gemini.google.com/app');

    s.recordEvent('webtab-1', { kind: 'loaded', url: 'https://gemini.google.com/app' });
    assert.equal(s.isLoading('webtab-1'), false);
    assert.equal(s.lastUrl('webtab-1'), 'https://gemini.google.com/app');
  });

  test('preserves settled state and SPA pushState URL/title across park and reuse', () => {
    const s = createNativeWebStateTracker();
    s.markLoading('webtab-2', true);
    s.recordEvent('webtab-2', { kind: 'loaded', url: 'https://gemini.google.com/app', title: 'Gemini' });
    s.recordEvent('webtab-2', {
      kind: 'title',
      url: 'https://gemini.google.com/app/b4c72e42936e201d?utm_source=deepmind.google',
      title: '问候交流 - Google Gemini',
    });

    assert.equal(s.isLoading('webtab-2'), false);
    assert.equal(
      s.lastUrl('webtab-2'),
      'https://gemini.google.com/app/b4c72e42936e201d?utm_source=deepmind.google',
    );
    assert.equal(s.lastTitle('webtab-2'), '问候交流 - Google Gemini');
  });

  test('clears loading when parked webview finishes in background', () => {
    const s = createNativeWebStateTracker();
    s.markLoading('webtab-3', true);
    assert.equal(s.isLoading('webtab-3'), true);

    s.recordEvent('webtab-3', { kind: 'loaded', url: 'https://example.com/done', title: 'Done Page' });
    assert.equal(s.isLoading('webtab-3'), false);
    assert.equal(s.lastUrl('webtab-3'), 'https://example.com/done');
    assert.equal(s.lastTitle('webtab-3'), 'Done Page');
  });

  test('blocked and error events clear loading and deleteLabel/clearAll reset state', () => {
    const s = createNativeWebStateTracker();
    s.markLoading('webtab-4', true);
    s.recordEvent('webtab-4', { kind: 'blocked', url: 'http://tauri.localhost/' });
    assert.equal(s.isLoading('webtab-4'), false);

    s.markLoading('webtab-4', true);
    s.recordEvent('webtab-4', { kind: 'error' });
    assert.equal(s.isLoading('webtab-4'), false);

    s.recordEvent('webtab-4', { kind: 'loading', url: 'https://example.com/', title: 'Example', zoom: 1.25 });
    s.recordEvent('webtab-4', { kind: 'zoom', zoom: 1.5 });
    assert.equal(s.lastZoom('webtab-4'), 1.5);
    s.setZoom('webtab-4', 0.9);
    assert.equal(s.lastZoom('webtab-4'), 0.9);
    s.deleteLabel('webtab-4');
    assert.equal(s.isLoading('webtab-4'), false);
    assert.equal(s.lastUrl('webtab-4'), undefined);
    assert.equal(s.lastTitle('webtab-4'), undefined);
    assert.equal(s.lastZoom('webtab-4'), undefined);

    s.recordEvent('webtab-5', { kind: 'loading', url: 'https://example.org/', title: 'Org' });
    s.setZoom('webtab-5', 1.25);
    s.clearAll();
    assert.equal(s.isLoading('webtab-5'), false);
    assert.equal(s.lastUrl('webtab-5'), undefined);
    assert.equal(s.lastTitle('webtab-5'), undefined);
    assert.equal(s.lastZoom('webtab-5'), undefined);
  });

  test('prioritizes pending explicit navigation over stale parked replay on reuse', () => {
    const s = createNativeWebStateTracker();
    s.setRequestedSrc('webtab-nav', 'https://old.example.com/');
    s.recordEvent('webtab-nav', { kind: 'loaded', url: 'https://old.example.com/home', title: 'Old Home' });

    // Returning to the same tab without a new explicit navigation replays settled URL/title without re-navigating
    assert.equal(s.shouldNavigateOnReuse('webtab-nav', 'https://old.example.com/'), false);
    assert.equal(s.shouldNavigateOnReuse('webtab-nav', 'https://old.example.com/home'), false);

    // Returning with a new resolved URL (e.g. forwarded localhost) navigates instead of replaying old state
    assert.equal(s.shouldNavigateOnReuse('webtab-nav', 'http://localhost:54321/'), true);
    s.setRequestedSrc('webtab-nav', 'http://localhost:54321/');
    assert.equal(s.lastRequestedSrc('webtab-nav'), 'http://localhost:54321/');
    assert.equal(s.shouldNavigateOnReuse('webtab-nav', 'http://localhost:54321/'), false);
  });

  test('explicit navSeq forces navigation back to A even after in-page navigation A -> B -> parked A', () => {
    const s = createNativeWebStateTracker();
    s.setRequestedSrc('webtab-seq', 'https://a.example/');
    s.consumeNavSeq('webtab-seq', 1);
    s.recordEvent('webtab-seq', { kind: 'loaded', url: 'https://b.example/', title: 'B Page' });

    // Revisit without a newer navSeq replays B without re-navigating
    assert.equal(s.shouldNavigateOnReuse('webtab-seq', 'https://a.example/', 1), false);
    // Explicit user navigation re-entering A increments navSeq to 2 and forces navigation even while parked
    assert.equal(s.shouldNavigateOnReuse('webtab-seq', 'https://a.example/', 2), true);
    s.consumeNavSeq('webtab-seq', 2);
    assert.equal(s.lastConsumedNavSeq('webtab-seq'), 2);
    assert.equal(s.shouldNavigateOnReuse('webtab-seq', 'https://a.example/', 2), false);
  });

  test('in-flight nav prevents duplicate trigger while failed nav leaves navSeq unconsumed for retry', () => {
    const s = createNativeWebStateTracker();
    s.beginNav('webtab-retry', 'https://first.example/', 1);
    s.finishNav('webtab-retry', 'https://first.example/', 1, true);
    assert.equal(s.lastConsumedNavSeq('webtab-retry'), 1);

    // Explicit navSeq=2 in flight suppresses duplicate navSeq=2 trigger on immediate mount effect
    s.beginNav('webtab-retry', 'https://second.example/', 2);
    assert.equal(s.effectiveNavSeq('webtab-retry'), 2);
    assert.equal(s.shouldNavigateOnReuse('webtab-retry', 'https://second.example/', 2), false);
    assert.equal(s.shouldNavigateOnReuse('webtab-retry', 'https://third.example/', 3), true);

    // Failed invoke clears in-flight state without consuming navSeq=2, allowing retry on revisit
    s.finishNav('webtab-retry', 'https://second.example/', 2, false);
    assert.equal(s.lastConsumedNavSeq('webtab-retry'), 1);
    assert.equal(s.effectiveNavSeq('webtab-retry'), 1);
    assert.equal(s.shouldNavigateOnReuse('webtab-retry', 'https://second.example/', 2), true);

    // Successful retry consumes navSeq=2
    s.beginNav('webtab-retry', 'https://second.example/', 2);
    s.finishNav('webtab-retry', 'https://second.example/', 2, true);
    assert.equal(s.lastConsumedNavSeq('webtab-retry'), 2);
    assert.equal(s.shouldNavigateOnReuse('webtab-retry', 'https://second.example/', 2), false);
  });

  test('keeps pendingNavSeq active after webtab_nav resolves until terminal event with matching navSeq arrives', () => {
    const s = createNativeWebStateTracker();
    s.beginNav('webtab-ri4', 'https://slow-b.example/', 2);
    s.markLoading('webtab-ri4', true);
    assert.equal(s.recordEvent('webtab-ri4', { kind: 'loading', url: 'https://slow-a.example/' }), false);

    // webtab_nav IPC returns immediately, but pendingNavSeq stays 2 until native terminal event
    s.finishNav('webtab-ri4', 'https://slow-b.example/', 2, true);
    assert.equal(s.pendingNavSeq('webtab-ri4'), 2);
    assert.equal(s.isPendingNavCommitted('webtab-ri4'), false);
    assert.equal(s.recordEvent('webtab-ri4', { kind: 'title', url: 'https://slow-a.example/', title: 'Slow A' }), false);
    assert.equal(s.recordEvent('webtab-ri4', { kind: 'loaded', url: 'https://slow-a.example/', title: 'Slow A', navSeq: 1, navDone: true }), false);
    assert.equal(s.lastUrl('webtab-ri4'), undefined);
    assert.equal(s.isLoading('webtab-ri4'), true);

    // Matching navSeq events advance state and terminal event clears pendingNavSeq
    assert.equal(
      s.recordEvent('webtab-ri4', { kind: 'loading', url: 'https://slow-b.example/', navSeq: 2 }),
      true,
    );
    assert.equal(s.isPendingNavCommitted('webtab-ri4'), false);
    assert.equal(
      s.recordEvent('webtab-ri4', { kind: 'loaded', url: 'https://slow-b.example/final', title: 'Slow B', navSeq: 2, navDone: true }),
      true,
    );
    assert.equal(s.pendingNavSeq('webtab-ri4'), 0);
    assert.equal(s.lastSettledNavSeq('webtab-ri4'), 2);
    assert.equal(s.lastUrl('webtab-ri4'), 'https://slow-b.example/final');
    assert.equal(s.isLoading('webtab-ri4'), false);

    // Explicit clearPendingNav drops pending immediately (e.g. reload/back/forward)
    s.beginNav('webtab-ri4', 'https://slow-c.example/', 3);
    s.finishNav('webtab-ri4', 'https://slow-c.example/', 3, true);
    assert.equal(s.pendingNavSeq('webtab-ri4'), 3);
    s.clearPendingNav('webtab-ri4');
    assert.equal(s.pendingNavSeq('webtab-ri4'), 0);

    // Superseding loading event with navDone=true settles navSeq while keeping loading=true until C finishes
    s.beginNav('webtab-ri4', 'https://slow-d.example/', 4);
    s.finishNav('webtab-ri4', 'https://slow-d.example/', 4, true);
    assert.equal(
      s.recordEvent('webtab-ri4', { kind: 'loading', url: 'https://clicked-e.example/', navSeq: 4, navDone: true }),
      true,
    );
    assert.equal(s.pendingNavSeq('webtab-ri4'), 0);
    assert.equal(s.lastSettledNavSeq('webtab-ri4'), 4);
    assert.equal(s.lastUrl('webtab-ri4'), 'https://clicked-e.example/');
    assert.equal(s.isLoading('webtab-ri4'), true);
    assert.equal(s.recordEvent('webtab-ri4', { kind: 'loaded', url: 'https://clicked-e.example/' }), true);
    assert.equal(s.isLoading('webtab-ri4'), false);
  });
});
