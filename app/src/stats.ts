// Shared reactive cache and React hook for multi-host usage statistics.
import { useEffect, useMemo, useRef, useState } from 'react';
import { usePageVisible } from './overview';
import {
  buildStatsRpcParams,
  dayKey,
  mergeHostStats,
  resolveRangeBounds,
  type HostStatsData,
  type MergedStats,
  type ProjectOption,
  type StatsRange,
} from './statsCore';
import type { HostEntry } from './store';
import { rpc } from './transport';

export * from './statsCore';

export const STATS_TTL = 10 * 60_000;

interface CacheEntry {
  at: number;
  v: HostStatsData | null;
  err?: string;
}

const statsCache = new Map<string, CacheEntry>();
const statsInflight = new Set<string>();
/** Remember unfiltered project lists per host+range so selecting one project doesn't hide the other projects */
const projectsCache = new Map<string, ProjectOption[]>();
const listeners = new Set<() => void>();

function notify() {
  listeners.forEach((f) => f());
}

function cacheKey(hostId: string, rangeKey: string, cwd: string, today: string) {
  return `${hostId}::${rangeKey}::${today}::${cwd || '*'}`;
}

export function clearStatsCache() {
  statsCache.clear();
  projectsCache.clear();
  notify();
}

export function useMultiHostStats({
  hosts,
  range,
  projectKey,
  enabled,
  force = 0,
}: {
  hosts: HostEntry[];
  range: StatsRange;
  projectKey: string | null;
  enabled: boolean;
  force?: number;
}): {
  merged: MergedStats | null;
  projects: ProjectOption[];
  loading: boolean;
  loadedCount: number;
  errorCount: number;
} {
  const [, setTick] = useState(0);
  const visible = usePageVisible();
  const today = dayKey(new Date());
  const bounds = resolveRangeBounds(range, today);
  const rangeKey = bounds.key;

  useEffect(() => {
    const fn = () => setTick((n) => n + 1);
    listeners.add(fn);
    return () => {
      listeners.delete(fn);
    };
  }, []);

  const connected = useMemo(() => hosts.filter((h) => h.status.status === 'connected'), [hosts]);

  // Parse selected projectKey ("hostId::cwd")
  const selected = useMemo(() => {
    if (!projectKey) return null;
    const sep = projectKey.indexOf('::');
    if (sep <= 0) return null;
    return { hostId: projectKey.slice(0, sep), cwd: projectKey.slice(sep + 2) };
  }, [projectKey]);

  const targetHosts = useMemo(() => {
    if (!selected) return connected;
    const match = connected.find((h) => h.config.id === selected.hostId);
    return match ? [match] : [];
  }, [connected, selected]);

  // Keep refs fresh inside async callbacks without retriggering effects
  const rangeRef = useRef(range);
  rangeRef.current = range;

  useEffect(() => {
    if (!enabled || !visible || !targetHosts.length) return;
    for (const h of targetHosts) {
      const cwd = selected ? selected.cwd : '';
      const key = cacheKey(h.config.id, rangeKey, cwd, today);
      const c = statsCache.get(key);
      const stale = !c || Date.now() - c.at >= STATS_TTL || (force > 0 && c.at < force);
      if (!stale || statsInflight.has(key)) continue;
      statsInflight.add(key);
      const params = buildStatsRpcParams(rangeRef.current, cwd || undefined, today);
      rpc<HostStatsData>(h.config.id, 'stats.usage', params)
        .then(
          (v) => {
            statsCache.set(key, { at: Date.now(), v });
            if (!cwd && v?.projects) {
              const home = h.status.hello?.home;
              const opts: ProjectOption[] = v.projects.map((p) => {
                const label = home && p.cwd.startsWith(home) ? '~' + p.cwd.slice(home.length) : p.cwd;
                const parts = p.cwd.split(/[\\/]/).filter(Boolean);
                return {
                  key: `${h.config.id}::${p.cwd}`,
                  hostId: h.config.id,
                  hostName: h.config.name,
                  cwd: p.cwd,
                  label,
                  baseName: parts[parts.length - 1] ?? p.cwd,
                  weight: p.weight,
                };
              });
              projectsCache.set(`${h.config.id}::${rangeKey}::${today}`, opts);
            }
          },
          (e) => {
            statsCache.set(key, { at: Date.now(), v: null, err: String((e as Error)?.message ?? e) });
          },
        )
        .finally(() => {
          statsInflight.delete(key);
          notify();
        });
    }
  }, [enabled, visible, targetHosts, rangeKey, today, selected, force]);

  const cwd = selected ? selected.cwd : '';
  const loadedEntries: Array<{ hostId: string; hostName: string; home?: string; data: HostStatsData }> = [];
  let errorCount = 0;
  let pendingCount = 0;

  for (const h of targetHosts) {
    const key = cacheKey(h.config.id, rangeKey, cwd, today);
    const c = statsCache.get(key);
    if (!c) {
      if (statsInflight.has(key) || (enabled && visible)) pendingCount++;
    } else if (c.v) {
      loadedEntries.push({
        hostId: h.config.id,
        hostName: h.config.name,
        home: h.status.hello?.home,
        data: c.v,
      });
    } else {
      errorCount++;
    }
  }

  const merged = loadedEntries.length > 0 ? mergeHostStats(loadedEntries, range, today) : null;

  // Build full project dropdown options across all connected hosts (survives filtering to one project)
  const allProjects: ProjectOption[] = [];
  for (const h of connected) {
    const cachedList = projectsCache.get(`${h.config.id}::${rangeKey}::${today}`);
    if (cachedList) {
      allProjects.push(...cachedList.map((p) => (p.hostName === h.config.name ? p : { ...p, hostName: h.config.name })));
    }
  }
  allProjects.sort((a, b) => b.weight - a.weight || a.cwd.localeCompare(b.cwd));

  return {
    merged,
    projects: allProjects.length > 0 ? allProjects : merged?.projects ?? [],
    loading: targetHosts.length > 0 && loadedEntries.length === 0 && (pendingCount > 0 || (enabled && errorCount === 0)),
    loadedCount: loadedEntries.length,
    errorCount,
  };
}
