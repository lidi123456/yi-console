import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  autoResolvableAttentionIds,
  createBotAttentionAutoResolver,
  isChatBackedAttention,
  isDocumentForeground,
  isLegacyIdsUnsupportedError,
  isMobileUserAgent,
  MAX_RESOLVE_BATCH_SIZE,
  resolveAttentionIds,
  shouldAutoResolveBotAttention,
} from '../src/botAttention.ts';

describe('botAttention helpers', () => {
  test('autoResolvableAttentionIds keeps only chat-backed notify/legacy items without taskId', () => {
    assert.deepEqual(autoResolvableAttentionIds(undefined), []);
    assert.deepEqual(autoResolvableAttentionIds([]), []);
    assert.equal(isChatBackedAttention({ taskId: null, source: 'notify' }), true);
    assert.equal(isChatBackedAttention({ taskId: null, source: undefined }), true);
    assert.equal(isChatBackedAttention({ taskId: null, source: 'system' }), false);
    assert.equal(isChatBackedAttention({ taskId: 'tk_1', source: 'notify' }), false);

    assert.deepEqual(
      autoResolvableAttentionIds([
        { id: 'at_1', taskId: null, source: 'notify' },
        { id: 'at_sys', taskId: null, source: 'system' },
        { id: 'at_task', taskId: 'tk_1', source: 'task' },
        { id: 'at_legacy', taskId: null },
        { id: ' at_1 ', taskId: undefined, source: 'notify' },
        { id: '  ', taskId: null, source: 'notify' },
        { id: 'at_empty_src', taskId: '', source: '' },
      ]),
      ['at_1', 'at_legacy', 'at_empty_src'],
    );
  });

  test('isMobileUserAgent and isDocumentForeground handle desktop, mobile, and iPadOS 13+ desktop UA', () => {
    assert.equal(isMobileUserAgent({ userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)', platform: 'Win32', maxTouchPoints: 0 }), false);
    assert.equal(isMobileUserAgent({ userAgent: 'Mozilla/5.0 (Linux; Android 14)', platform: 'Linux armv8l', maxTouchPoints: 5 }), true);
    assert.equal(isMobileUserAgent({ userAgent: 'Mozilla/5.0 (iPod touch; CPU iPhone OS 15_0)', platform: 'iPod', maxTouchPoints: 5 }), true);
    assert.equal(
      isMobileUserAgent({
        userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15',
        platform: 'MacIntel',
        maxTouchPoints: 5,
      }),
      true,
    );
    assert.equal(
      isMobileUserAgent({
        userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15',
        platform: 'MacIntel',
        maxTouchPoints: 0,
      }),
      false,
    );

    assert.equal(isDocumentForeground({ visibilityState: 'visible', hasFocus: () => true }, true), true);
    assert.equal(isDocumentForeground({ visibilityState: 'visible', hasFocus: () => false }, true), false);
    assert.equal(isDocumentForeground({ visibilityState: 'hidden', hasFocus: () => true }, true), false);
    assert.equal(isDocumentForeground({ visibilityState: 'visible', hasFocus: () => false }, false), true);
    assert.equal(isDocumentForeground({ visibilityState: 'hidden', hasFocus: () => false }, false), false);
  });

  test('shouldAutoResolveBotAttention requires foreground, chatReady, unobstructed, and exact active bot session', () => {
    assert.equal(
      shouldAutoResolveBotAttention({ sessionId: 's1', botSessionId: 's1', foreground: true, chatReady: true, obstructed: false }),
      true,
    );
    // Never auto-resolve when bot.session is null (e.g. restarting/disabled bot)
    assert.equal(
      shouldAutoResolveBotAttention({ sessionId: 's1', botSessionId: null, foreground: true, chatReady: true }),
      false,
    );
    assert.equal(
      shouldAutoResolveBotAttention({ sessionId: 's_old', botSessionId: 's_new', foreground: true, chatReady: true }),
      false,
    );
    assert.equal(
      shouldAutoResolveBotAttention({ sessionId: 's1', botSessionId: 's1', foreground: false, chatReady: true }),
      false,
    );
    assert.equal(
      shouldAutoResolveBotAttention({ sessionId: 's1', botSessionId: 's1', foreground: true, chatReady: false }),
      false,
    );
    assert.equal(
      shouldAutoResolveBotAttention({ sessionId: 's1', botSessionId: 's1', foreground: true, chatReady: true, obstructed: true }),
      false,
    );
    assert.equal(
      shouldAutoResolveBotAttention({ sessionId: '', botSessionId: 's1', foreground: true, chatReady: true }),
      false,
    );
  });

  test('isLegacyIdsUnsupportedError matches only pre-ids daemon errors, never new daemon errors mentioning ids', () => {
    assert.equal(isLegacyIdsUnsupportedError(new Error('Provide `id`, `taskId`, or `botId` to resolve attention')), true);
    assert.equal(
      isLegacyIdsUnsupportedError(new Error('Provide `id`, `ids`, `taskId`, or `botId` to resolve attention')),
      false,
    );
    assert.equal(isLegacyIdsUnsupportedError(new Error('host disconnected')), false);
  });

  test('resolveAttentionIds uses single id for one item, ids for batches, and bounded fallback for legacy daemons', async () => {
    const calls = [];
    const call = async (cmd, args, src) => {
      calls.push({ cmd, args, src });
      return { ok: true };
    };

    assert.deepEqual(await resolveAttentionIds('local', [], call), []);
    assert.deepEqual(await resolveAttentionIds('local', ['at_1'], call), ['at_1']);
    assert.deepEqual(await resolveAttentionIds('remote-1', ['at_2', 'at_3'], call), ['at_2', 'at_3']);
    assert.deepEqual(calls, [
      { cmd: 'bots.resolve', args: { id: 'at_1' }, src: 'local' },
      { cmd: 'bots.resolve', args: { ids: ['at_2', 'at_3'] }, src: 'remote-1' },
    ]);

    // Bounded concurrency legacy fallback + partial failure handling
    let active = 0;
    let peak = 0;
    let legacyNotified = 0;
    const legacyCall = async (_cmd, args) => {
      if ('ids' in args) {
        throw new Error('Provide `id`, `taskId`, or `botId` to resolve attention');
      }
      active += 1;
      peak = Math.max(peak, active);
      await new Promise((r) => setTimeout(r, 5));
      active -= 1;
      if (args.id === 'at_bad') throw new Error('sqlite busy');
      return { ok: true };
    };
    const ids = ['at_1', 'at_2', 'at_bad', 'at_3', 'at_4', 'at_5'];
    const resolved = await resolveAttentionIds('old-host', ids, legacyCall, {
      maxFallbackConcurrency: 2,
      onLegacyIdsUnsupported: () => {
        legacyNotified += 1;
      },
    });
    assert.deepEqual(resolved.sort(), ['at_1', 'at_2', 'at_3', 'at_4', 'at_5']);
    assert.equal(peak <= 2, true, `expected peak concurrency <= 2, got ${peak}`);
    assert.equal(legacyNotified, 1);

    // New daemon error mentioning `ids` must NOT fan out into per-item calls
    let attempts = 0;
    await assert.rejects(
      () =>
        resolveAttentionIds('new-host', ['at_1', 'at_2'], async () => {
          attempts += 1;
          throw new Error('Provide `id`, `ids`, `taskId`, or `botId` to resolve attention');
        }),
      /ids/,
    );
    assert.equal(attempts, 1);

    // Batches exceeding MAX_RESOLVE_BATCH_SIZE (500) chunk cleanly and preserve partial chunk progress on failure
    const huge = Array.from({ length: MAX_RESOLVE_BATCH_SIZE + 2 }, (_, i) => `at_${i}`);
    const chunkCalls = [];
    const chunkResolved = await resolveAttentionIds('local', huge, async (_cmd, args) => {
      chunkCalls.push(args);
      return { ok: true };
    });
    assert.equal(chunkResolved.length, MAX_RESOLVE_BATCH_SIZE + 2);
    assert.equal(chunkCalls.length, 2);
    assert.equal(chunkCalls[0].ids.length, MAX_RESOLVE_BATCH_SIZE);
    assert.deepEqual(chunkCalls[1].ids, [`at_${MAX_RESOLVE_BATCH_SIZE}`, `at_${MAX_RESOLVE_BATCH_SIZE + 1}`]);

    // Exact remainder of 1 uses `{ id }` and failure on chunk 2 preserves chunk 1's resolved IDs
    const hugePlusOne = Array.from({ length: MAX_RESOLVE_BATCH_SIZE + 1 }, (_, i) => `at_p_${i}`);
    let chunkAttempt = 0;
    const partialChunkResolved = await resolveAttentionIds('local', hugePlusOne, async (_cmd, args) => {
      chunkAttempt += 1;
      if (chunkAttempt === 2) {
        assert.equal(args.id, `at_p_${MAX_RESOLVE_BATCH_SIZE}`);
        throw new Error('transient timeout on second chunk');
      }
      return { ok: true };
    });
    assert.equal(partialChunkResolved.length, MAX_RESOLVE_BATCH_SIZE);
  });

  test('createBotAttentionAutoResolver handles single-call dedupe, stale bots.list filtering, retry/force, and epoch resets', async () => {
    let clock = 1_000;
    let releaseFirst;
    const calls = [];
    const pruned = [];
    let failMode = null;

    const resolver = createBotAttentionAutoResolver({
      now: () => clock,
      retryCooldownMs: 5_000,
      resolvedGuardMs: 10_000,
      onResolved: (hostId, botId, ids) => pruned.push({ hostId, botId, ids }),
      call: async (cmd, args, src) => {
        calls.push({ cmd, args, src });
        if (failMode === 'all') {
          throw new Error('network timeout');
        }
        if (failMode === 'legacy-partial') {
          if ('ids' in args) {
            throw new Error('Provide `id`, `taskId`, or `botId` to resolve attention');
          }
          if (args.id === 'at_p2') throw new Error('busy');
          return { ok: true };
        }
        if (args.id === 'at_1') {
          await new Promise((r) => {
            releaseFirst = r;
          });
        }
        return { ok: true };
      },
    });

    // 1. Single-call duplicate IDs collapse to single-id fast path; concurrent calls deduplicate.
    const p1 = resolver.resolve('local', 'bot_1', ['at_1', ' at_1 ']);
    const pDup = resolver.resolve('local', 'bot_1', ['at_1']);
    const p2 = resolver.resolve('local', 'bot_1', ['at_1', 'at_2']);
    assert.deepEqual(await pDup, { resolved: [], failed: [], retryAfterMs: null });
    assert.deepEqual(await p2, { resolved: ['at_2'], failed: [], retryAfterMs: null });
    releaseFirst();
    assert.deepEqual(await p1, { resolved: ['at_1'], failed: [], retryAfterMs: null });
    assert.deepEqual(
      calls.map((c) => c.args),
      [{ id: 'at_1' }, { id: 'at_2' }],
    );
    assert.deepEqual(pruned, [
      { hostId: 'local', botId: 'bot_1', ids: ['at_2'] },
      { hostId: 'local', botId: 'bot_1', ids: ['at_1'] },
    ]);

    // 2. Stale bots.list started BEFORE resolve settled (e.g. t=900) strips at_1 & at_2;
    //    newer bots.list started AFTER resolve settled (t=1500) keeps any fresh rows.
    const staleFiltered = resolver.filterStaleAttention('local', 900, [
      { id: 'at_1', taskId: null },
      { id: 'at_fresh', taskId: null },
    ]);
    assert.deepEqual(staleFiltered.map((x) => x.id), ['at_fresh']);
    const freshKept = resolver.filterStaleAttention('local', 1_500, [{ id: 'at_1', taskId: null }]);
    assert.deepEqual(freshKept.map((x) => x.id), ['at_1']);

    // Manual recordResolved also protects against stale bots.list overwrite
    clock = 2_000;
    resolver.recordResolved('local', ['at_manual']);
    assert.deepEqual(resolver.filterStaleAttention('local', 1_900, [{ id: 'at_manual' }]), []);

    // 3. Transient failure returns retryAfterMs; non-forced call respects cooldown; explicit force bypasses cooldown.
    failMode = 'all';
    const failRes = await resolver.resolve('local', 'bot_1', ['at_3']);
    assert.deepEqual(failRes, { resolved: [], failed: ['at_3'], retryAfterMs: 5_000 });
    clock += 1_000;
    const coolingRes = await resolver.resolve('local', 'bot_1', ['at_3']);
    assert.deepEqual(coolingRes, { resolved: [], failed: [], retryAfterMs: 4_000 });
    failMode = null;
    const forcedRes = await resolver.resolve('local', 'bot_1', ['at_3'], { force: true });
    assert.deepEqual(forcedRes, { resolved: ['at_3'], failed: [], retryAfterMs: null });

    // 4. Legacy partial failure remembers legacy host, returns failed + retryAfterMs, and next batch skips { ids }.
    failMode = 'legacy-partial';
    const partialRes = await resolver.resolve('old-host', 'bot_2', ['at_p1', 'at_p2']);
    assert.deepEqual(partialRes, { resolved: ['at_p1'], failed: ['at_p2'], retryAfterMs: 5_000 });
    failMode = null;
    const beforeCalls = calls.length;
    const nextBatch = await resolver.resolve('old-host', 'bot_2', ['at_p2', 'at_p3'], { force: true });
    assert.deepEqual(nextBatch, { resolved: ['at_p2', 'at_p3'], failed: [], retryAfterMs: null });
    assert.equal(
      calls.slice(beforeCalls).every((c) => 'id' in c.args && !('ids' in c.args)),
      true,
      'remembered legacy host should skip { ids } probe until resetHost',
    );

    // 5. Epoch isolation on resetHost: hung RPC before disconnect neither blocks new host nor poisons cooldown on late reject.
    let rejectHung;
    let hangCallCount = 0;
    const prunedEpoch = [];
    const epochResolver = createBotAttentionAutoResolver({
      now: () => clock,
      retryCooldownMs: 5_000,
      onResolved: (_h, _b, ids) => prunedEpoch.push(...ids),
      call: async (_cmd, args) => {
        hangCallCount += 1;
        if (hangCallCount === 1) {
          await new Promise((_res, rej) => {
            rejectHung = rej;
          });
        }
        return { ok: true, id: args.id };
      },
    });

    const staleAttempt = epochResolver.resolve('remote-x', 'bot_9', ['at_hang']);
    epochResolver.resetHost('remote-x');
    const reconnectedAttempt = await epochResolver.resolve('remote-x', 'bot_9', ['at_hang']);
    assert.deepEqual(reconnectedAttempt, { resolved: ['at_hang'], failed: [], retryAfterMs: null });
    assert.deepEqual(prunedEpoch, ['at_hang']);

    // Late rejection from pre-reset RPC is ignored completely and does not set cooldown.
    rejectHung(new Error('old socket closed'));
    assert.deepEqual(await staleAttempt, { resolved: [], failed: [], retryAfterMs: null });
    clock += 11_000; // past resolvedGuardMs; should still resolve immediately without cooldown
    assert.deepEqual(await epochResolver.resolve('remote-x', 'bot_9', ['at_hang']), {
      resolved: ['at_hang'],
      failed: [],
      retryAfterMs: null,
    });
  });
});
