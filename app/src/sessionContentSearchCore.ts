// Pure, framework-free helpers for session user-message content search (Plan B split view,
// Command Palette, and SearchView multi-term highlighting).
import type { SearchSessionScope, SessionInfo, SessionSearchHit } from './types.ts';

const MAX_SEARCH_TOKENS = 8;

/** Split a search query on whitespace into deduplicated lowercase terms (matching daemon tokenization). */
export function tokenizeSearchQuery(query: string): string[] {
  const out: string[] = [];
  for (const raw of query.trim().split(/\s+/)) {
    const tok = raw.toLowerCase();
    if (!tok || out.includes(tok)) continue;
    out.push(tok);
    if (out.length >= MAX_SEARCH_TOKENS) break;
  }
  return out;
}

/** Canonical cache key for a query (whitespace-normalized lowercase). */
export function normalizeSearchQueryKey(query: string): string {
  return tokenizeSearchQuery(query).join(' ');
}

/**
 * Only fire remote user-message content search when at least one whitespace-separated token
 * has >= 2 Unicode code points (handles 2-char CJK words and 2-char ASCII terms while avoiding
 * single-character noise like `"a"`, a single CJK ideograph, a single emoji, or `"a b"`).
 */
export function shouldTriggerContentSearch(query: string): boolean {
  return tokenizeSearchQuery(query).some((tok) => Array.from(tok).length >= 2);
}

export interface HighlightSegment {
  text: string;
  hit: boolean;
}

/**
 * Split `text` into plain / highlighted segments matching all query tokens (case-insensitive).
 * Overlapping or adjacent matches are merged into contiguous highlighted spans.
 */
export function splitHighlightSegments(text: string, query: string): HighlightSegment[] {
  if (!text) return [];
  const tokens = tokenizeSearchQuery(query);
  if (tokens.length === 0) return [{ text, hit: false }];

  const lower = text.toLowerCase();
  // Guard rare Unicode case-foldings that alter UTF-16 code unit length (e.g. U+0130 'İ' -> "i\u0307")
  const lengthStable = lower.length === text.length;
  const ranges: [number, number][] = [];

  if (lengthStable) {
    for (const tok of tokens) {
      let from = 0;
      for (;;) {
        const idx = lower.indexOf(tok, from);
        if (idx < 0) break;
        ranges.push([idx, idx + tok.length]);
        from = idx + tok.length;
      }
    }
  } else {
    // Fallback: map lowered code-point indices back to original string offsets
    const chars = Array.from(text);
    const cpStarts: number[] = [];
    let offset = 0;
    let lowered = '';
    const loweredToOrigStart: number[] = [];
    const loweredToOrigEnd: number[] = [];
    for (const ch of chars) {
      const start = offset;
      const end = offset + ch.length;
      cpStarts.push(start);
      const lc = ch.toLowerCase();
      for (let k = 0; k < lc.length; k++) {
        loweredToOrigStart.push(start);
        loweredToOrigEnd.push(end);
      }
      lowered += lc;
      offset = end;
    }
    for (const tok of tokens) {
      let from = 0;
      for (;;) {
        const idx = lowered.indexOf(tok, from);
        if (idx < 0) break;
        const origStart = loweredToOrigStart[idx];
        const origEnd = loweredToOrigEnd[idx + tok.length - 1];
        if (origStart !== undefined && origEnd !== undefined && origEnd > origStart) {
          ranges.push([origStart, origEnd]);
        }
        from = idx + tok.length;
      }
    }
  }

  if (ranges.length === 0) return [{ text, hit: false }];

  ranges.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  const merged: [number, number][] = [];
  for (const [s, e] of ranges) {
    const prev = merged[merged.length - 1];
    if (prev && s <= prev[1]) {
      if (e > prev[1]) prev[1] = e;
    } else {
      merged.push([s, e]);
    }
  }

  const out: HighlightSegment[] = [];
  let pos = 0;
  for (const [s, e] of merged) {
    if (s > pos) out.push({ text: text.slice(pos, s), hit: false });
    out.push({ text: text.slice(s, e), hit: true });
    pos = e;
  }
  if (pos < text.length) out.push({ text: text.slice(pos), hit: false });
  return out;
}

/**
 * Compact, order-independent per-host invalidation fingerprint based strictly on session presence
 * and `lastSeq`. Immune to streaming-only `session.updated` broadcasts and `updatedAt` reorders
 * while invalidating immediately on new persisted messages, `/clear`, `rewind`, imports, and deletions.
 */
export function extractHostLastSeqSignature(sessions: readonly Pick<SessionInfo, 'id' | 'lastSeq'>[] | undefined): string {
  if (!sessions || sessions.length === 0) return '';
  const parts: string[] = new Array(sessions.length);
  for (let i = 0; i < sessions.length; i++) {
    parts[i] = `${sessions[i].id}:${sessions[i].lastSeq}`;
  }
  parts.sort();
  return `${parts.length}|${parts.join('|')}`;
}

export interface HostMessageSessionMatch {
  session: SessionInfo;
  hit: SessionSearchHit;
}

/**
 * Resolve and deduplicate Plan B lower-section matches for a single host drawer.
 * Excludes sessions already shown in the upper title-match section, intersects with live sessions,
 * applies the caller's visibility/status predicate, and sorts newest matching message first.
 */
export function buildHostMessageMatches(
  hits: readonly SessionSearchHit[] | undefined,
  sessions: readonly SessionInfo[] | undefined,
  excludedIds: ReadonlySet<string>,
  predicate: (s: SessionInfo) => boolean,
): HostMessageSessionMatch[] {
  if (!hits?.length || !sessions?.length) return [];
  const byId = new Map<string, SessionInfo>();
  for (const s of sessions) byId.set(s.id, s);

  const out: HostMessageSessionMatch[] = [];
  const seen = new Set<string>();
  for (const hit of hits) {
    if (excludedIds.has(hit.sessionId) || seen.has(hit.sessionId)) continue;
    const session = byId.get(hit.sessionId);
    if (!session || !predicate(session)) continue;
    seen.add(hit.sessionId);
    out.push({ session, hit });
  }
  out.sort((a, b) => b.hit.ts - a.hit.ts || b.hit.seq - a.hit.seq);
  return out;
}

export interface CrossHostMessageMatch {
  hostId: string;
  session: SessionInfo;
  hit: SessionSearchHit;
}

/**
 * Merge and deduplicate Plan B lower-section matches across connected hosts (for Home Inbox and Command Palette).
 * `excludedKeys` uses `${hostId}::${sessionId}` (including Bot cards' underlying `sessionId`s).
 */
export function buildCrossHostMessageMatches(
  hitsByHost: Readonly<Record<string, readonly SessionSearchHit[]>>,
  sessionsByHost: Readonly<Record<string, readonly SessionInfo[] | undefined>>,
  excludedKeys: ReadonlySet<string>,
  predicate: (hostId: string, s: SessionInfo) => boolean,
  limit = 50,
): CrossHostMessageMatch[] {
  const out: CrossHostMessageMatch[] = [];
  const seen = new Set<string>();
  for (const [hostId, hits] of Object.entries(hitsByHost)) {
    if (!hits?.length) continue;
    const list = sessionsByHost[hostId];
    if (!list?.length) continue;
    const byId = new Map<string, SessionInfo>();
    for (const s of list) byId.set(s.id, s);
    for (const hit of hits) {
      const k = `${hostId}::${hit.sessionId}`;
      if (excludedKeys.has(k) || seen.has(k)) continue;
      const session = byId.get(hit.sessionId);
      if (!session || !predicate(hostId, session)) continue;
      seen.add(k);
      out.push({ hostId, session, hit });
    }
  }
  out.sort((a, b) => b.hit.ts - a.hit.ts || b.hit.seq - a.hit.seq);
  return limit > 0 ? out.slice(0, limit) : [];
}

export interface SearchCacheEntry {
  at: number;
  requestedLimit: number;
  hits: SessionSearchHit[];
}

export interface HostSearchCacheBucket {
  signature: string;
  entries: Map<string, SearchCacheEntry>;
}

/**
 * Bounded per-`(hostId, scope)` LRU cache with TTL and `lastSeq`-signature invalidation,
 * plus per-host old-daemon unsupported tracking keyed by connection identity.
 */
export class SessionSearchCache {
  private readonly buckets = new Map<string, HostSearchCacheBucket>();
  private readonly unsupported = new Map<string, string>();
  private readonly maxPerBucket: number;
  private readonly ttlMs: number;

  constructor(opts: { maxPerBucket?: number; ttlMs?: number } = {}) {
    this.maxPerBucket = opts.maxPerBucket ?? 20;
    this.ttlMs = opts.ttlMs ?? 15_000;
  }

  private bucketKey(hostId: string, scope: SearchSessionScope): string {
    return `${hostId}::${scope}`;
  }

  isUnsupported(hostId: string, connKey: string): boolean {
    const saved = this.unsupported.get(hostId);
    if (!saved) return false;
    if (saved !== connKey) {
      this.unsupported.delete(hostId);
      return false;
    }
    return true;
  }

  markUnsupported(hostId: string, connKey: string): void {
    this.unsupported.set(hostId, connKey);
  }

  get(
    hostId: string,
    scope: SearchSessionScope,
    queryKey: string,
    signature: string,
    limit: number,
    now = Date.now(),
  ): SessionSearchHit[] | null {
    if (limit <= 0) return [];
    const bk = this.bucketKey(hostId, scope);
    const bucket = this.buckets.get(bk);
    if (!bucket) return null;
    if (bucket.signature !== signature) {
      this.buckets.delete(bk);
      return null;
    }
    const entry = bucket.entries.get(queryKey);
    if (!entry) return null;
    if (now - entry.at > this.ttlMs) {
      bucket.entries.delete(queryKey);
      return null;
    }
    // Only reuse cached hits if they were fetched with at least `limit` or proved exhaustive.
    if (entry.requestedLimit < limit && entry.hits.length >= entry.requestedLimit) {
      return null;
    }
    // Refresh LRU recency
    bucket.entries.delete(queryKey);
    bucket.entries.set(queryKey, entry);
    return entry.hits.length > limit ? entry.hits.slice(0, limit) : entry.hits;
  }

  set(
    hostId: string,
    scope: SearchSessionScope,
    queryKey: string,
    signature: string,
    requestedLimit: number,
    hits: SessionSearchHit[],
    now = Date.now(),
  ): void {
    const bk = this.bucketKey(hostId, scope);
    let bucket = this.buckets.get(bk);
    if (!bucket || bucket.signature !== signature) {
      bucket = { signature, entries: new Map() };
      this.buckets.set(bk, bucket);
    }
    const existing = bucket.entries.get(queryKey);
    if (existing && now - existing.at <= this.ttlMs && existing.requestedLimit > requestedLimit) {
      return;
    }
    bucket.entries.delete(queryKey);
    bucket.entries.set(queryKey, { at: now, requestedLimit, hits });
    while (bucket.entries.size > this.maxPerBucket) {
      const oldest = bucket.entries.keys().next().value;
      if (oldest === undefined) break;
      bucket.entries.delete(oldest);
    }
  }

  clear(): void {
    this.buckets.clear();
    this.unsupported.clear();
  }
}

export interface SingleFlightJob {
  runId: number;
  query: string;
  queryKey: string;
  limit: number;
  signature: string;
  connKey: string;
}

/**
 * Per-host single-flight scheduler: at most one RPC per `(hostId, scope)` may be in flight;
 * newer queries arriving while busy overwrite `pending` and run immediately when the current
 * request settles, preventing read-pool saturation during fast typing.
 */
export class HostSingleFlightRunner {
  private readonly inFlight = new Set<string>();
  private readonly pending = new Map<string, SingleFlightJob>();
  private readonly fetcher: (
    hostId: string,
    scope: SearchSessionScope,
    job: SingleFlightJob,
  ) => Promise<SessionSearchHit[]>;
  private readonly onResult: (
    hostId: string,
    scope: SearchSessionScope,
    job: SingleFlightJob,
    hits: SessionSearchHit[] | null,
    err?: unknown,
  ) => void;

  constructor(
    fetcher: (hostId: string, scope: SearchSessionScope, job: SingleFlightJob) => Promise<SessionSearchHit[]>,
    onResult: (
      hostId: string,
      scope: SearchSessionScope,
      job: SingleFlightJob,
      hits: SessionSearchHit[] | null,
      err?: unknown,
    ) => void,
  ) {
    this.fetcher = fetcher;
    this.onResult = onResult;
  }

  enqueue(hostId: string, scope: SearchSessionScope, job: SingleFlightJob): void {
    const key = `${hostId}::${scope}`;
    if (this.inFlight.has(key)) {
      this.pending.set(key, job);
      return;
    }
    void this.run(key, hostId, scope, job);
  }

  cancel(hostId: string, scope: SearchSessionScope): void {
    this.pending.delete(`${hostId}::${scope}`);
  }

  cancelAll(): void {
    this.pending.clear();
  }

  private async run(key: string, hostId: string, scope: SearchSessionScope, initial: SingleFlightJob): Promise<void> {
    this.inFlight.add(key);
    let current: SingleFlightJob | undefined = initial;
    try {
      while (current) {
        const job = current;
        try {
          const hits = await this.fetcher(hostId, scope, job);
          this.onResult(hostId, scope, job, hits);
        } catch (err) {
          this.onResult(hostId, scope, job, null, err);
        }
        current = this.pending.get(key);
        if (current) this.pending.delete(key);
      }
    } finally {
      this.inFlight.delete(key);
    }
  }
}
