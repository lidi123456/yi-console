import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  buildChartBuckets,
  buildHeatmapGrid,
  buildStatsRpcParams,
  filterStatsHosts,
  fmtTokens,
  formatRangeShort,
  HEATMAP_DAYS,
  mergeHostStats,
  nextProjectKeyOnHostChange,
  normalizeHostStats,
  projectHostId,
  quickCustomRange,
  reconcileProjectKeyForHost,
  resolveRangeBounds,
  resolveSelectedProject,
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
    assert.deepEqual(resolveRangeBounds({ preset: 'today' }, today), {
      from: '2026-11-27',
      to: '2026-11-27',
      all: false,
      spanDays: 1,
      key: 'today',
    });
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
    assert.deepEqual(resolveRangeBounds({ preset: '365d' }, today), {
      from: '2025-11-28',
      to: '2026-11-27',
      all: false,
      spanDays: 365,
      key: '365d',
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

    const yearParams = buildStatsRpcParams({ preset: '365d' }, undefined, today, 480);
    assert.equal(yearParams.days, 365);
    assert.equal(yearParams.tzOffset, 480);

    const todayParams = buildStatsRpcParams({ preset: 'today' }, '/repo/a', today, 480);
    assert.deepEqual(todayParams, { tzOffset: 480, cwd: '/repo/a', days: 1 });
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

    const todaySliced = normalizeHostStats(legacy, { preset: 'today' }, '2026-11-25');
    assert.equal(todaySliced.daily.length, 1);
    assert.equal(todaySliced.daily[0].day, '2026-11-25');
    assert.equal(todaySliced.totals.claude.inputTokens, 999);
    assert.equal(todaySliced.totals.claude.costUsd, 9.0);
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

  test('buildChartBuckets switches from daily (<=62d) to weekly (>62d) and buildHeatmapGrid covers exact 365 days across 53 weeks', () => {
    const merged = mergeHostStats([hostA, hostB], { preset: '7d' }, '2026-11-27');
    const dailyChart = buildChartBuckets(merged, { preset: '7d' }, 'tokens', '2026-11-27');
    assert.equal(dailyChart.granularity, 'day');
    assert.equal(dailyChart.buckets.length, 7);
    assert.equal(dailyChart.buckets[5].total, 2600); // 11-26: codex 1100 + claude 1500

    const weeklyChart = buildChartBuckets(merged, { preset: '90d' }, 'tokens', '2026-11-27');
    assert.equal(weeklyChart.granularity, 'week');
    assert.ok(weeklyChart.buckets.length >= 13 && weeklyChart.buckets.length <= 15);

    const yearMerged = mergeHostStats(
      [
        hostA,
        {
          ...hostB,
          data: {
            ...hostB.data,
            daily: [
              ...hostB.data.daily,
              {
                day: '2025-11-28',
                tool: 'claude',
                usage: { inputTokens: 900, outputTokens: 200, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
              },
              {
                day: '2026-06-15',
                tool: 'claude',
                usage: { inputTokens: 800, outputTokens: 200, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
              },
            ],
            range: { from: '2025-11-28', to: '2026-11-27', all: false },
          },
        },
      ],
      { preset: '365d' },
      '2026-11-27',
    );
    const grid = buildHeatmapGrid(yearMerged, HEATMAP_DAYS, '2026-11-27');
    assert.equal(grid.weeks, 53);
    assert.equal(grid.cells.length, 53 * 7);
    assert.equal(grid.cells.filter((c) => c.inRange && !c.hidden).length, 365);

    const cellStart = grid.cells.find((c) => c.day === '2025-11-28');
    const cellLead = grid.cells.find((c) => c.day === '2025-11-27');
    const cell26 = grid.cells.find((c) => c.day === '2026-11-26');
    const cellJun = grid.cells.find((c) => c.day === '2026-06-15');
    const cell10 = grid.cells.find((c) => c.day === '2026-11-10');
    const cell28 = grid.cells.find((c) => c.day === '2026-11-28');
    assert.equal(cellStart.inRange, true);
    assert.equal(cellStart.hidden, false);
    assert.ok(cellStart.level > 0);
    assert.equal(cellLead.hidden, true);
    assert.equal(cellLead.inRange, false);
    assert.equal(cellLead.future, false);
    assert.equal(cell26.inRange, true);
    assert.equal(cell26.level, 4);
    assert.equal(cellJun.inRange, true);
    assert.ok(cellJun.level > 0);
    assert.equal(cell10.inRange, true);
    assert.equal(cell10.level, 0);
    assert.equal(cell28.future, true);
    assert.equal(cell28.hidden, true);
    assert.equal(cell28.inRange, false);

    const emptyGrid = buildHeatmapGrid(null, HEATMAP_DAYS, '2026-11-27');
    assert.equal(emptyGrid.weeks, 53);
    assert.equal(emptyGrid.cells.length, 53 * 7);
    assert.ok(emptyGrid.cells.every((c) => c.level === 0));
  });

  test('buildHeatmapGrid normalizes tokens, credits, and fallback costUsd independently', () => {
    const mixedHost = {
      hostId: 'mix',
      hostName: 'Mix',
      home: '/home/u',
      data: {
        daily: [
          {
            day: '2026-11-20',
            tool: 'codex',
            usage: { inputTokens: 10000, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
          },
          {
            day: '2026-11-21',
            tool: 'claude',
            usage: { inputTokens: 1000, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 10, credits: 0 },
          },
          {
            day: '2026-11-22',
            tool: 'qoder',
            usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 20 },
          },
          {
            day: '2026-11-23',
            tool: 'claude',
            usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 2, credits: 0 },
          },
        ],
        totals: {
          codex: { inputTokens: 10000, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
          claude: { inputTokens: 1000, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 12, credits: 0 },
          qoder: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 20 },
        },
        range: { from: '2025-11-28', to: '2026-11-27', all: false },
      },
    };
    const merged = mergeHostStats([mixedHost], { preset: '365d' }, '2026-11-27');
    const grid = buildHeatmapGrid(merged, HEATMAP_DAYS, '2026-11-27');
    const cTokMax = grid.cells.find((c) => c.day === '2026-11-20');
    const cTokMedCostHigh = grid.cells.find((c) => c.day === '2026-11-21');
    const cCreditsOnly = grid.cells.find((c) => c.day === '2026-11-22');
    const cCostOnly = grid.cells.find((c) => c.day === '2026-11-23');
    assert.equal(cTokMax.level, 4);
    assert.equal(cTokMedCostHigh.level, 2); // sqrt(1000/10000) = 0.316 -> level 2, not distorted by $10
    assert.equal(cCreditsOnly.level, 4); // normalized by maxCredits independently
    assert.ok(cCostOnly.level >= 1);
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

  test('filterStatsHosts and reconcileProjectKeyForHost keep host/project filters consistent', () => {
    const hosts = [
      { config: { id: 'h1', name: 'Local' } },
      { config: { id: 'h2', name: 'Cloud' } },
    ];
    assert.deepEqual(
      filterStatsHosts(hosts, null).map((h) => h.config.id),
      ['h1', 'h2'],
    );
    assert.deepEqual(
      filterStatsHosts(hosts, 'h2').map((h) => h.config.id),
      ['h2'],
    );
    // Falls back to all connected hosts when filtered host disconnects
    assert.deepEqual(
      filterStatsHosts(hosts, 'h-gone').map((h) => h.config.id),
      ['h1', 'h2'],
    );

    assert.equal(projectHostId('h1::/repo/a'), 'h1');
    assert.equal(projectHostId(null), null);
    assert.equal(projectHostId('invalid'), null);

    // Project survives when All hosts or matching host is selected
    assert.equal(reconcileProjectKeyForHost('h1::/repo/a', null, ['h1', 'h2']), 'h1::/repo/a');
    assert.equal(reconcileProjectKeyForHost('h1::/repo/a', 'h1', ['h1', 'h2']), 'h1::/repo/a');
    // Cleared when switching to another host or when project host disconnects
    assert.equal(reconcileProjectKeyForHost('h1::/repo/a', 'h2', ['h1', 'h2']), null);
    assert.equal(reconcileProjectKeyForHost('h1::/repo/a', null, ['h2']), null);

    // Explicit host change clears project when returning to All hosts or switching to another host
    assert.equal(nextProjectKeyOnHostChange('h1::/repo/a', null), null);
    assert.equal(nextProjectKeyOnHostChange('h1::/repo/a', 'h2'), null);
    assert.equal(nextProjectKeyOnHostChange('h1::/repo/a', 'h1'), 'h1::/repo/a');
    assert.equal(nextProjectKeyOnHostChange(null, 'h1'), null);
  });

  test('resolveSelectedProject falls back to parsed hostId::cwd when missing from current range projects', () => {
    const hosts = [
      { config: { id: 'h1', name: 'Local' }, status: { hello: { home: '/home/u' } } },
      { config: { id: 'h2', name: 'Win' }, status: { hello: { home: 'C:\\Users\\dev' } } },
    ];
    const inRange = [
      {
        key: 'h1::/home/u/active-repo',
        hostId: 'h1',
        hostName: 'Local',
        cwd: '/home/u/active-repo',
        label: '~/active-repo',
        baseName: 'active-repo',
        weight: 500,
      },
    ];

    // Exact match returns the existing option
    assert.equal(resolveSelectedProject('h1::/home/u/active-repo', inRange, hosts), inRange[0]);
    assert.equal(resolveSelectedProject(null, inRange, hosts), null);

    // Missing from today's projects: derives baseName, home-shortened label, and hostName
    assert.deepEqual(resolveSelectedProject('h1::/home/u/quiet-repo', inRange, hosts), {
      key: 'h1::/home/u/quiet-repo',
      hostId: 'h1',
      hostName: 'Local',
      cwd: '/home/u/quiet-repo',
      label: '~/quiet-repo',
      baseName: 'quiet-repo',
      weight: 0,
    });

    // Handles Windows paths cleanly
    assert.deepEqual(resolveSelectedProject('h2::C:\\Users\\dev\\my-app', inRange, hosts), {
      key: 'h2::C:\\Users\\dev\\my-app',
      hostId: 'h2',
      hostName: 'Win',
      cwd: 'C:\\Users\\dev\\my-app',
      label: '~\\my-app',
      baseName: 'my-app',
      weight: 0,
    });
  });
});
