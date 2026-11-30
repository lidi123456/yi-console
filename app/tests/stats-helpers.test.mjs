import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  buildChartBuckets,
  buildHeatmapGrid,
  buildStatsRpcParams,
  fmtTokens,
  formatRangeShort,
  mergeHostStats,
  normalizeHostStats,
  quickCustomRange,
  resolveRangeBounds,
} from '../src/statsCore.ts';

describe('fmtTokens', () => {
  test('scales cleanly across raw, k, M, B, and T boundaries', () => {
    assert.equal(fmtTokens(0), '0');
    assert.equal(fmtTokens(-5), '0');
    assert.equal(fmtTokens(850), '850');
    assert.equal(fmtTokens(1250), '1.3k');
    assert.equal(fmtTokens(999_950), '1.0M');
    assert.equal(fmtTokens(74_600_000), '74.6M');
    assert.equal(fmtTokens(999_950_000), '1.00B');
    assert.equal(fmtTokens(1_234_567_890), '1.23B');
    assert.equal(fmtTokens(12_340_000_000), '12.3B');
    assert.equal(fmtTokens(999_950_000_000), '1.00T');
    assert.equal(fmtTokens(1_500_000_000_000), '1.50T');
    assert.equal(fmtTokens(14_200_000_000_000), '14.2T');
  });
});

describe('date range & RPC params', () => {
  test('resolveRangeBounds and quickCustomRange normalize bounds and presets', () => {
    const today = '2026-11-27'; // Friday
    assert.deepEqual(resolveRangeBounds({ preset: '7d' }, today), {
      from: '2026-11-21',
      to: '2026-11-27',
      all: false,
      spanDays: 7,
      key: '7d',
    });
    assert.deepEqual(resolveRangeBounds({ preset: '30d' }, today), {
      from: '2026-10-29',
      to: '2026-11-27',
      all: false,
      spanDays: 30,
      key: '30d',
    });
    assert.deepEqual(resolveRangeBounds({ preset: 'all' }, today), {
      from: null,
      to: '2026-11-27',
      all: true,
      spanDays: null,
      key: 'all',
    });
    // Swaps reversed custom dates
    assert.deepEqual(
      resolveRangeBounds({ preset: 'custom', from: '2026-11-20', to: '2026-11-05' }, today),
      {
        from: '2026-11-05',
        to: '2026-11-20',
        all: false,
        spanDays: 16,
        key: 'custom:2026-11-05:2026-11-20',
      },
    );

    assert.deepEqual(quickCustomRange('thisWeek', today), { from: '2026-11-23', to: '2026-11-27' });
    assert.deepEqual(quickCustomRange('lastWeek', today), { from: '2026-11-16', to: '2026-11-22' });
    assert.deepEqual(quickCustomRange('thisMonth', today), { from: '2026-11-01', to: '2026-11-27' });
    assert.deepEqual(quickCustomRange('lastMonth', today), { from: '2026-10-01', to: '2026-10-31' });
    assert.deepEqual(quickCustomRange('last90', today), { from: '2026-08-30', to: '2026-11-27' });

    assert.equal(formatRangeShort({ preset: 'custom', from: '2026-11-01', to: '2026-11-20' }, today), '11-01 ~ 11-20');
    assert.equal(formatRangeShort({ preset: 'custom', from: '2025-12-20', to: '2026-01-10' }, today), '2025-12-20 ~ 2026-01-10');
  });

  test('buildStatsRpcParams includes backward-compatible days fallback', () => {
    const today = '2026-11-27';
    const custom = buildStatsRpcParams({ preset: 'custom', from: '2026-11-01', to: '2026-11-20' }, '/repo/a', today, 480);
    assert.equal(custom.from, '2026-11-01');
    assert.equal(custom.to, '2026-11-20');
    assert.equal(custom.days, 27);
    assert.equal(custom.cwd, '/repo/a');
    assert.equal(custom.tzOffset, 480);

    const allParams = buildStatsRpcParams({ preset: 'all' }, undefined, today, 480);
    assert.equal(allParams.all, true);
    assert.equal(allParams.days, 3650);
  });

  test('normalizeHostStats slices daily and recomputes totals for legacy daemons without range field', () => {
    const legacy = {
      daily: [
        {
          day: '2026-11-01',
          tool: 'claude',
          usage: { inputTokens: 100, outputTokens: 20, cacheReadTokens: 800, cacheWriteTokens: 0, costUsd: 0.5, credits: 0 },
        },
        {
          day: '2026-11-15',
          tool: 'claude',
          usage: { inputTokens: 50, outputTokens: 10, cacheReadTokens: 400, cacheWriteTokens: 0, costUsd: 0.25, credits: 0 },
        },
        {
          day: '2026-11-25',
          tool: 'claude',
          usage: { inputTokens: 999, outputTokens: 999, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 9.0, credits: 0 },
        },
      ],
      totals: {
        claude: { inputTokens: 1149, outputTokens: 1029, cacheReadTokens: 1200, cacheWriteTokens: 0, costUsd: 9.75, credits: 0 },
      },
    };
    const sliced = normalizeHostStats(legacy, { preset: 'custom', from: '2026-11-01', to: '2026-11-20' }, '2026-11-27');
    assert.equal(sliced.daily.length, 2);
    assert.equal(sliced.totals.claude.inputTokens, 150);
    assert.equal(sliced.totals.claude.cacheReadTokens, 1200);
    assert.equal(sliced.totals.claude.costUsd, 0.75);
  });
});

describe('multi-host merge, chart buckets & heatmap', () => {
  const hostA = {
    hostId: 'h1',
    hostName: 'Local',
    home: '/home/u',
    data: {
      daily: [
        {
          day: '2026-11-25',
          tool: 'claude',
          usage: { inputTokens: 100, outputTokens: 50, cacheReadTokens: 900, cacheWriteTokens: 0, costUsd: 1.2, credits: 0 },
        },
        {
          day: '2026-11-26',
          tool: 'codex',
          usage: { inputTokens: 200, outputTokens: 100, cacheReadTokens: 800, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
        },
      ],
      totals: {
        claude: { inputTokens: 100, outputTokens: 50, cacheReadTokens: 900, cacheWriteTokens: 0, costUsd: 1.2, credits: 0 },
        codex: { inputTokens: 200, outputTokens: 100, cacheReadTokens: 800, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
      },
      models: {
        claude: { 'claude-opus-4-6': 1050 },
        codex: { 'gpt-5.4': 1100 },
      },
      fromLogs: ['claude', 'codex'],
      summary: {
        sessions: 2,
        messages: 20,
        activeDays: 2,
        cacheHitRate: 0.85,
        topModel: 'gpt-5.4',
        topModelTool: 'codex',
      },
      projects: [{ cwd: '/home/u/yi-console', weight: 2150 }],
      range: { from: '2026-11-21', to: '2026-11-27', all: false },
    },
  };

  const hostB = {
    hostId: 'h2',
    hostName: 'Cloud',
    home: '/root',
    data: {
      daily: [
        // Same day 11-26 as hostA (activeDays union should be 3, not 4!)
        {
          day: '2026-11-26',
          tool: 'claude',
          usage: { inputTokens: 1000, outputTokens: 500, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 2.0, credits: 0 },
        },
        {
          day: '2026-11-27',
          tool: 'antigravity',
          usage: { inputTokens: 500, outputTokens: 200, cacheReadTokens: 300, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
        },
      ],
      totals: {
        claude: { inputTokens: 1000, outputTokens: 500, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 2.0, credits: 0 },
        antigravity: { inputTokens: 500, outputTokens: 200, cacheReadTokens: 300, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
      },
      models: {
        claude: { 'claude-opus-4-6': 1500 },
        antigravity: { 'gemini-4': 1000 },
      },
      fromLogs: ['claude'],
      summary: {
        sessions: 3,
        messages: 35,
        activeDays: 2,
        cacheHitRate: 0.15,
        topModel: 'claude-opus-4-6',
        topModelTool: 'claude',
      },
      projects: [{ cwd: '/root/cloud-gw', weight: 2500 }],
      range: { from: '2026-11-21', to: '2026-11-27', all: false },
    },
  };

  test('mergeHostStats recomputes weighted cacheHitRate, union activeDays, and global topModel', () => {
    const merged = mergeHostStats([hostA, hostB], { preset: '7d' }, '2026-11-27');
    assert.equal(merged.sessions, 5);
    assert.equal(merged.messages, 55);
    assert.equal(merged.activeDays, 3); // 11-25, 11-26, 11-27
    // Total cacheRead = 900 + 800 + 0 + 300 = 2000; denom = (100+200+1000+500) + 2000 = 3800
    assert.ok(Math.abs(merged.cacheHitRate - 2000 / 3800) < 1e-9);
    assert.equal(merged.topModel, 'claude-opus-4-6'); // 1050 + 1500 = 2550 > 1100
    assert.equal(merged.topModelTool, 'claude');
    assert.equal(merged.projects[0].label, '~/cloud-gw');
    assert.equal(merged.projects[1].label, '~/yi-console');
  });

  test('buildChartBuckets switches from daily (<=62d) to weekly (>62d) and buildHeatmapGrid scales levels', () => {
    const merged = mergeHostStats([hostA, hostB], { preset: '7d' }, '2026-11-27');
    const dailyChart = buildChartBuckets(merged, { preset: '7d' }, 'tokens', '2026-11-27');
    assert.equal(dailyChart.granularity, 'day');
    assert.equal(dailyChart.buckets.length, 7);
    assert.equal(dailyChart.buckets[5].total, 2600); // 11-26: codex 1100 + claude 1500

    const weeklyChart = buildChartBuckets(merged, { preset: '90d' }, 'tokens', '2026-11-27');
    assert.equal(weeklyChart.granularity, 'week');
    assert.ok(weeklyChart.buckets.length >= 13 && weeklyChart.buckets.length <= 15);

    const grid = buildHeatmapGrid(merged, { preset: '7d' }, 24, '2026-11-27');
    assert.equal(grid.cells.length, 24 * 7);
    const cell26 = grid.cells.find((c) => c.day === '2026-11-26');
    const cell10 = grid.cells.find((c) => c.day === '2026-11-10');
    const cell28 = grid.cells.find((c) => c.day === '2026-11-28');
    assert.equal(cell26.inRange, true);
    assert.equal(cell26.level, 4);
    assert.equal(cell10.inRange, false);
    assert.equal(cell10.level, 0);
    assert.equal(cell28.future, true);
  });

  test('mergeHostStats separates token and credit models within the same tool via modelUnits', () => {
    const hostMixed = {
      hostId: 'hm',
      hostName: 'Mixed',
      home: '/home/u',
      data: {
        daily: [
          {
            day: '2026-11-27',
            tool: 'qoder',
            usage: { inputTokens: 300, outputTokens: 100, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 1.5 },
          },
        ],
        totals: {
          qoder: { inputTokens: 300, outputTokens: 100, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 1.5 },
        },
        models: {
          qoder: { Sonus: 1.5, 'custom-byok': 400 },
        },
        modelUnits: {
          qoder: { Sonus: 'credits', 'custom-byok': 'tokens' },
        },
        range: { from: '2026-11-21', to: '2026-11-27', all: false },
      },
    };
    const merged = mergeHostStats([hostMixed], { preset: '7d' }, '2026-11-27');
    const byok = merged.modelRanking.find((m) => m.model === 'custom-byok');
    const sonus = merged.modelRanking.find((m) => m.model === 'Sonus');
    assert.equal(byok?.unit, 'tokens');
    assert.equal(byok?.value, 400);
    assert.equal(sonus?.unit, 'credits');
    assert.equal(sonus?.value, 1.5);
    assert.equal(merged.topModel, 'custom-byok');
  });
});
