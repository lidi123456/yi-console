import { useEffect, useMemo, useRef, useState } from 'react';
import { isUnknownMethod } from './rpcError';
import { getState, useStore } from './store';
import { rpc } from './transport';
import type { SearchSessionScope, SessionSearchHit } from './types';
import {
  HostSingleFlightRunner,
  SessionSearchCache,
  extractHostLastSeqSignature,
  normalizeSearchQueryKey,
  shouldTriggerContentSearch,
  splitHighlightSegments,
  type SingleFlightJob,
} from './sessionContentSearchCore';

export {
  buildCrossHostMessageMatches,
  buildHostMessageMatches,
  shouldTriggerContentSearch,
  splitHighlightSegments,
  tokenizeSearchQuery,
  type CrossHostMessageMatch,
  type HostMessageSessionMatch,
} from './sessionContentSearchCore';

const DEBOUNCE_MS = 180;
const sharedCache = new SessionSearchCache({ maxPerBucket: 20, ttlMs: 15_000 });

/** Safe React multi-keyword highlight renderer (zero innerHTML). */
export function HighlightText({ text, query }: { text: string; query: string }) {
  const segs = splitHighlightSegments(text, query);
  if (segs.length === 0) return null;
  if (segs.length === 1 && !segs[0].hit) return <>{segs[0].text}</>;
  return (
    <>
      {segs.map((seg, i) => (seg.hit ? <mark key={i}>{seg.text}</mark> : seg.text))}
    </>
  );
}

export interface SessionContentSearchState {
  hitsByHost: Record<string, SessionSearchHit[]>;
  loading: boolean;
  /** True when the current query meets the minimum length threshold for remote content search */
  active: boolean;
}

/**
 * Shared debounced, per-host single-flight, `lastSeq`-cached hook for `search.sessions`.
 * Silently degrades on disconnected hosts and older daemons that return `unknown method`.
 */
export function useSessionContentSearch(opts: {
  hostIds: readonly string[];
  query: string;
  scope: SearchSessionScope;
  limit?: number;
  enabled?: boolean;
}): SessionContentSearchState {
  const { query, scope, limit = 50, enabled = true } = opts;
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);

  const trimmed = query.trim();
  const active = enabled && shouldTriggerContentSearch(trimmed);
  const queryKey = active ? normalizeSearchQueryKey(trimmed) : '';

  const hostIdsKey = opts.hostIds.join('\0');
  const targets = useMemo(() => {
    const out: { hostId: string; connKey: string; signature: string }[] = [];
    if (!hostIdsKey) return out;
    const wanted = new Set(hostIdsKey.split('\0').filter(Boolean));
    for (const h of hosts) {
      if (!wanted.has(h.config.id)) continue;
      if (h.status.status !== 'connected') continue;
      const connKey = `${h.status.status}:${h.status.hello?.daemonVersion ?? ''}`;
      out.push({
        hostId: h.config.id,
        connKey,
        signature: extractHostLastSeqSignature(sessions[h.config.id]),
      });
    }
    return out;
  }, [hostIdsKey, hosts, sessions]);

  const targetsSig = useMemo(
    () => targets.map((t) => `${t.hostId}\x1f${t.connKey}\x1f${t.signature}`).join('\x1e'),
    [targets],
  );

  const [hitsByHost, setHitsByHost] = useState<Record<string, SessionSearchHit[]>>({});
  const [loading, setLoading] = useState(false);

  const runIdRef = useRef(0);
  const activeTargetHostsRef = useRef<Set<string>>(new Set());
  const pendingHostsRef = useRef<Set<string>>(new Set());
  const mountedRef = useRef(true);
  const runnerRef = useRef<HostSingleFlightRunner | null>(null);

  if (!runnerRef.current) {
    runnerRef.current = new HostSingleFlightRunner(
      (hostId, sc, job: SingleFlightJob) => {
        if (sharedCache.isUnsupported(hostId, job.connKey)) {
          return Promise.resolve([]);
        }
        const cached = sharedCache.get(hostId, sc, job.queryKey, job.signature, job.limit);
        if (cached) return Promise.resolve(cached);
        return rpc<SessionSearchHit[]>(hostId, 'search.sessions', {
          query: job.query,
          scope: sc,
          limit: job.limit,
        });
      },
      (hostId, sc, job, hits, err) => {
        const liveState = getState();
        const liveHost = liveState.hosts.find((h) => h.config.id === hostId);
        const liveConnKey =
          liveHost?.status.status === 'connected'
            ? `${liveHost.status.status}:${liveHost.status.hello?.daemonVersion ?? ''}`
            : null;
        const liveSig = extractHostLastSeqSignature(liveState.sessions[hostId]);
        const connMatches = liveConnKey === job.connKey;
        const sigMatches = connMatches && liveSig === job.signature;

        if (err) {
          if (connMatches && isUnknownMethod(err)) {
            sharedCache.markUnsupported(hostId, job.connKey);
          }
        } else if (hits && sigMatches && !sharedCache.isUnsupported(hostId, job.connKey)) {
          sharedCache.set(hostId, sc, job.queryKey, job.signature, job.limit, hits);
        }

        if (
          !mountedRef.current ||
          job.runId !== runIdRef.current ||
          !activeTargetHostsRef.current.has(hostId)
        ) {
          return;
        }
        pendingHostsRef.current.delete(hostId);
        if (hits && sigMatches) {
          setHitsByHost((prev) => ({ ...prev, [hostId]: hits }));
        }
        if (pendingHostsRef.current.size === 0) {
          setLoading(false);
        }
      },
    );
  }

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      runIdRef.current += 1;
      activeTargetHostsRef.current.clear();
      runnerRef.current?.cancelAll();
    };
  }, []);

  useEffect(() => {
    const runId = ++runIdRef.current;
    activeTargetHostsRef.current = new Set(targets.map((t) => t.hostId));
    pendingHostsRef.current.clear();

    if (!active || targets.length === 0) {
      runnerRef.current?.cancelAll();
      setHitsByHost({});
      setLoading(false);
      return;
    }

    const immediate: Record<string, SessionSearchHit[]> = {};
    const toFetch: typeof targets = [];
    const now = Date.now();

    for (const t of targets) {
      if (sharedCache.isUnsupported(t.hostId, t.connKey)) continue;
      const cached = sharedCache.get(t.hostId, scope, queryKey, t.signature, limit, now);
      if (cached) {
        immediate[t.hostId] = cached;
      } else {
        toFetch.push(t);
      }
    }

    setHitsByHost(immediate);
    if (toFetch.length === 0) {
      setLoading(false);
      return;
    }

    setLoading(true);
    const timer = setTimeout(() => {
      if (!mountedRef.current || runIdRef.current !== runId) return;
      for (const t of toFetch) {
        pendingHostsRef.current.add(t.hostId);
        runnerRef.current?.enqueue(t.hostId, scope, {
          runId,
          query: trimmed,
          queryKey,
          limit,
          signature: t.signature,
          connKey: t.connKey,
        });
      }
    }, DEBOUNCE_MS);

    return () => {
      clearTimeout(timer);
      for (const t of toFetch) {
        runnerRef.current?.cancel(t.hostId, scope);
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [active, queryKey, trimmed, scope, limit, targetsSig]);

  return { hitsByHost, loading, active };
}
