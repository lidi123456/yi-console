import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  canPumpQuotaHost,
  completeQuotaProbe,
  computeRevealedQuotaTools,
  dequeueNextQuotaProbes,
  enqueueQuotaProbe,
  isQuotaProbeCurrent,
  mergeProbeFlags,
  partitionQuotaTools,
  QUOTA_MAX_CONCURRENCY,
} from '../src/quotaScheduler.ts';
import {
  buildHoverBreakdown,
  buildTopNChartData,
  OTHER_TOOL_KEY,
  rankUsageToolsByMetric,
} from '../src/statsCore.ts';

describe('quotaScheduler and stats Top-N pure modules', () => {
  test('partitionQuotaTools handles configured accounts, currentTool promotion, and zero-account fallbacks', () => {
    const all = ['t1', 't2', 't3', 't4', 't5'];

    // Configured accounts go to primary, unconfigured fold to secondary.
    const normal = partitionQuotaTools({
      allQuotaTools: all,
      configuredIds: new Set(['t2', 't4']),
    });
    assert.deepEqual(normal.primaryTools, ['t2', 't4']);
    assert.deepEqual(normal.secondaryTools, ['t1', 't3', 't5']);

    // Explicit currentTool promotes to front of primary even if unconfigured.
    const withCurrent = partitionQuotaTools({
      allQuotaTools: all,
      configuredIds: new Set(['t2', 't4']),
      currentTool: 't5',
    });
    assert.deepEqual(withCurrent.primaryTools, ['t5', 't2', 't4']);
    assert.deepEqual(withCurrent.secondaryTools, ['t1', 't3']);

    // Zero accounts and <= 3 tools: show all without folding.
    const zeroSmall = partitionQuotaTools({
      allQuotaTools: ['t1', 't2', 't3'],
      configuredIds: new Set(),
    });
    assert.deepEqual(zeroSmall.primaryTools, ['t1', 't2', 't3']);
    assert.deepEqual(zeroSmall.secondaryTools, []);

    // Zero accounts and > 3 tools: promote currentTool / preferredTool / first to prevent empty primary.
    const zeroLargePreferred = partitionQuotaTools({
      allQuotaTools: all,
      configuredIds: new Set(),
      preferredTool: 't3',
    });
    assert.deepEqual(zeroLargePreferred.primaryTools, ['t3']);
    assert.deepEqual(zeroLargePreferred.secondaryTools, ['t1', 't2', 't4', 't5']);

    const zeroLargeFallback = partitionQuotaTools({
      allQuotaTools: all,
      configuredIds: new Set(),
    });
    assert.deepEqual(zeroLargeFallback.primaryTools, ['t1']);
    assert.deepEqual(zeroLargeFallback.secondaryTools, ['t2', 't3', 't4', 't5']);
  });

  test('mergeProbeFlags & queue/reloadWanted preserve refreshInactive: true across overlapping probes', () => {
    assert.deepEqual(
      mergeProbeFlags({ refresh: false, refreshInactive: false }, { refresh: true, refreshInactive: true }),
      { refresh: true, refreshInactive: true },
    );
    assert.deepEqual(
      mergeProbeFlags({ refresh: true, refreshInactive: true }, { refresh: true, refreshInactive: false }),
      { refresh: true, refreshInactive: true },
    );

    const queue = new Map();
    const inFlight = new Set();
    const reloadWanted = new Map();

    for (const t of ['t1', 't2', 't3', 't4', 't5']) {
      enqueueQuotaProbe(queue, inFlight, reloadWanted, t, { refresh: false, refreshInactive: false });
    }
    const batch1 = dequeueNextQuotaProbes(queue, inFlight, QUOTA_MAX_CONCURRENCY);
    assert.deepEqual(batch1.map((x) => x.tool), ['t1', 't2', 't3']);
    assert.equal(inFlight.size, 3);
    assert.deepEqual([...queue.keys()], ['t4', 't5']);

    // Overlapping refresh(true) hits both in-flight t1 and queued t4, followed by account update refresh(false).
    enqueueQuotaProbe(queue, inFlight, reloadWanted, 't1', { refresh: true, refreshInactive: true });
    enqueueQuotaProbe(queue, inFlight, reloadWanted, 't1', { refresh: true, refreshInactive: false });
    enqueueQuotaProbe(queue, inFlight, reloadWanted, 't4', { refresh: true, refreshInactive: true });
    enqueueQuotaProbe(queue, inFlight, reloadWanted, 't4', { refresh: false, refreshInactive: false });

    assert.deepEqual(queue.get('t4'), { refresh: true, refreshInactive: true });
    assert.deepEqual(reloadWanted.get('t1'), { refresh: true, refreshInactive: true });

    // Completing t1 re-queues it with preserved refreshInactive: true.
    const requeued = completeQuotaProbe(queue, inFlight, reloadWanted, 't1');
    assert.equal(requeued, true);
    assert.deepEqual(queue.get('t1'), { refresh: true, refreshInactive: true });
    assert.equal(reloadWanted.has('t1'), false);

    // Next dequeue respects FIFO (t4 before t5 before re-queued t1) and max concurrency 3.
    const batch2 = dequeueNextQuotaProbes(queue, inFlight, QUOTA_MAX_CONCURRENCY);
    assert.deepEqual(batch2, [{ tool: 't4', flags: { refresh: true, refreshInactive: true } }]);
  });

  test('computeRevealedQuotaTools gates Expand all button visibility cleanly', () => {
    assert.deepEqual(computeRevealedQuotaTools(['t1'], ['t2', 't3'], false), ['t1']);
    assert.equal(computeRevealedQuotaTools(['t1'], ['t2', 't3'], false).length > 1, false);
    assert.deepEqual(computeRevealedQuotaTools(['t1'], ['t2', 't3'], true), ['t1', 't2', 't3']);
    assert.equal(computeRevealedQuotaTools(['t1'], ['t2', 't3'], true).length > 1, true);
  });

  test('rankUsageToolsByMetric and buildTopNChartData rank by active metric and conserve tail sums', () => {
    const u = (tok, credits, costUsd) => ({
      inputTokens: tok,
      outputTokens: 0,
      cacheReadTokens: 0,
      cacheWriteTokens: 0,
      credits,
      costUsd,
    });
    const totals = {
      a: u(100, 10, 5),
      b: u(500, 1, 1),
      c: u(200, 50, 2),
      d: u(300, 5, 20),
    };
    assert.deepEqual(rankUsageToolsByMetric(totals, 'tokens'), ['b', 'd', 'c', 'a']);
    assert.deepEqual(rankUsageToolsByMetric(totals, 'credits'), ['c', 'a', 'd', 'b']);
    assert.deepEqual(rankUsageToolsByMetric(totals, 'cost'), ['d', 'a', 'c', 'b']);

    // 9 tools across 2 days -> Top 6 + __other__ (3 tail tools), totals conserved.
    const tools = ['t1', 't2', 't3', 't4', 't5', 't6', 't7', 't8', 't9'];
    const buckets = [
      {
        key: '2026-12-01',
        label: '12-01',
        rangeText: '2026-12-01',
        total: 450,
        byTool: { t1: 10, t2: 20, t3: 30, t4: 40, t5: 50, t6: 60, t7: 70, t8: 80, t9: 90 },
      },
      {
        key: '2026-12-02',
        label: '12-02',
        rangeText: '2026-12-02',
        total: 250,
        byTool: { t1: 100, t2: 5, t3: 5, t4: 10, t5: 10, t6: 20, t7: 30, t8: 30, t9: 40 },
      },
    ];
    const chart = buildTopNChartData(buckets, tools, 6);
    assert.deepEqual(chart.topTools, ['t9', 't1', 't8', 't7', 't6', 't5']);
    assert.deepEqual(chart.tailTools, ['t4', 't3', 't2']);
    assert.equal(chart.tailTotal, 50 + 35 + 25);
    assert.equal(chart.buckets[0].otherValue, 40 + 30 + 20);
    assert.equal(chart.buckets[0].byTool[OTHER_TOOL_KEY], 90);
    assert.equal(chart.buckets[1].otherValue, 10 + 5 + 5);

    // Hover breakdown for day 1 shows top 6 real tools of that day + Other (+3).
    const hover = buildHoverBreakdown(buckets[0], tools, 6);
    assert.deepEqual(
      hover.items.map((x) => x.tool),
      ['t9', 't8', 't7', 't6', 't5', 't4'],
    );
    assert.equal(hover.other?.count, 3);
    assert.equal(hover.other?.value, 10 + 20 + 30);
  });

  test('host-switch render -> microtask -> effect guard prevents cross-host queue drain and stale settlement', () => {
    // Steady state on hostA at epoch 0.
    const steadyA = { mounted: true, currentHostId: 'hostA', settledHostId: 'hostA', currentEpoch: 0 };
    assert.equal(canPumpQuotaHost(steadyA), true);
    assert.equal(isQuotaProbeCurrent(steadyA, 'hostA', 0), true);
    assert.equal(isQuotaProbeCurrent(steadyA, 'hostB', 0), false);

    // Render switched hostId to hostB, but useEffect has not reset epoch/queue yet (microtask race window).
    const renderWindow = { mounted: true, currentHostId: 'hostB', settledHostId: 'hostA', currentEpoch: 0 };
    assert.equal(isQuotaProbeCurrent(renderWindow, 'hostA', 0), false);
    assert.equal(isQuotaProbeCurrent(renderWindow, 'hostB', 0), false);
    assert.equal(canPumpQuotaHost(renderWindow), false);

    // Effect commits host switch: settledHostId catches up to hostB and epoch increments to 1.
    const settledB = { mounted: true, currentHostId: 'hostB', settledHostId: 'hostB', currentEpoch: 1 };
    assert.equal(canPumpQuotaHost(settledB), true);
    assert.equal(isQuotaProbeCurrent(settledB, 'hostA', 0), false);
    assert.equal(isQuotaProbeCurrent(settledB, 'hostB', 1), true);

    // Switching back to hostA increments epoch to 2; late epoch-0 hostA response is still rejected.
    const backToA = { mounted: true, currentHostId: 'hostA', settledHostId: 'hostA', currentEpoch: 2 };
    assert.equal(isQuotaProbeCurrent(backToA, 'hostA', 0), false);
    assert.equal(isQuotaProbeCurrent(backToA, 'hostA', 2), true);

    // Unmounted hook always rejects.
    const unmounted = { mounted: false, currentHostId: 'hostA', settledHostId: 'hostA', currentEpoch: 2 };
    assert.equal(canPumpQuotaHost(unmounted), false);
    assert.equal(isQuotaProbeCurrent(unmounted, 'hostA', 2), false);
  });
});
