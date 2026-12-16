// Pure helpers and deduplicating controller for auto-resolving chat-backed Bot attention
// reminders (`notify_human` without `taskId`) once the owner views that Bot's active chat session
// in the foreground. Background engine system alerts (`source === 'system'`) and task-bound items
// (`taskId` present) are never auto-dismissed by viewing chat.

export interface AttentionLike {
  id: string;
  taskId?: string | null;
  source?: string | null;
}

export interface ForegroundDocLike {
  visibilityState?: string;
  hasFocus?: () => boolean;
}

export interface NavigatorLike {
  userAgent?: string;
  platform?: string;
  maxTouchPoints?: number;
}

export type BotResolveCaller = <T = unknown>(
  cmd: string,
  args: Record<string, unknown>,
  src: string,
) => Promise<T>;

/** Whether an attention item is chat-backed (`notify_human` / legacy migrated row) rather than a task or system-only alert. */
export function isChatBackedAttention(a: Pick<AttentionLike, 'taskId' | 'source'>): boolean {
  if (a.taskId) return false;
  const src = a.source?.trim();
  return !src || src === 'notify';
}

/** Return unique trimmed IDs of chat-backed attention items eligible for auto-resolve when viewed in Bot chat. */
export function autoResolvableAttentionIds(attention?: readonly AttentionLike[] | null): string[] {
  if (!attention?.length) return [];
  const seen = new Set<string>();
  const out: string[] = [];
  for (const a of attention) {
    if (!isChatBackedAttention(a)) continue;
    const id = a.id?.trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    out.push(id);
  }
  return out;
}

/** Detect mobile/tablet WebViews (including iPadOS 13+ desktop-class User-Agent) where `document.hasFocus()` can lag behind foreground visibility. */
export function isMobileUserAgent(
  nav: NavigatorLike | undefined = typeof navigator === 'undefined' ? undefined : navigator,
): boolean {
  if (!nav) return false;
  const ua = nav.userAgent ?? '';
  if (/Android|iPhone|iPad|iPod/i.test(ua)) return true;
  return nav.platform === 'MacIntel' && (nav.maxTouchPoints ?? 0) > 1;
}

/**
 * Whether the app window is actively foregrounded so viewing a Bot session counts as reading its
 * chat-backed notifications. Desktop requires window focus so an unfocused window behind another
 * app does not silently dismiss scheduled alerts before the user looks back; mobile/iPadOS WebViews
 * check `visibilityState === 'visible'`.
 */
export function isDocumentForeground(
  doc: ForegroundDocLike | undefined = typeof document === 'undefined' ? undefined : document,
  requireFocus = !isMobileUserAgent(),
): boolean {
  if (!doc) return true;
  if (doc.visibilityState !== 'visible') return false;
  if (!requireFocus) return true;
  return typeof doc.hasFocus !== 'function' || doc.hasFocus();
}

/** Whether viewing `sessionId` should auto-resolve chat-backed attention for the Bot's active session. */
export function shouldAutoResolveBotAttention(params: {
  sessionId: string;
  botSessionId?: string | null;
  foreground: boolean;
  chatReady?: boolean;
  obstructed?: boolean;
}): boolean {
  if (!params.foreground || params.obstructed || params.chatReady === false) return false;
  if (!params.sessionId || !params.botSessionId) return false;
  return params.botSessionId === params.sessionId;
}

/** Match ONLY pre-`ids` daemon error (`Provide `id`, `taskId`, or `botId` to resolve attention`), never the new daemon's error mentioning `ids`. */
export function isLegacyIdsUnsupportedError(err: unknown): boolean {
  const msg = String((err as { message?: unknown })?.message ?? err);
  return /provide .*resolve attention/i.test(msg) && !/\bids\b/i.test(msg);
}

const DEFAULT_FALLBACK_CONCURRENCY = 4;
/** Mirrors backend `MAX_RESOLVE_IDS` so large offline backlogs chunk cleanly instead of failing validation. */
export const MAX_RESOLVE_BATCH_SIZE = 500;

async function resolveIndividuallyBounded(
  hostId: string,
  ids: readonly string[],
  call: BotResolveCaller,
  concurrency: number,
): Promise<string[]> {
  const limit = Math.max(1, Math.min(concurrency, ids.length));
  const resolved: string[] = [];
  let cursor = 0;

  const worker = async () => {
    while (cursor < ids.length) {
      const idx = cursor++;
      const id = ids[idx];
      try {
        await call('bots.resolve', { id }, hostId);
        resolved.push(id);
      } catch {
        /* individual failure tracked by caller via missing ID */
      }
    }
  };

  await Promise.all(Array.from({ length: limit }, () => worker()));
  return resolved;
}

/**
 * Resolve specific attention IDs against `bots.resolve`.
 * Uses `{ id }` for single items and chunks batches to `<= MAX_RESOLVE_BATCH_SIZE` (`500`) for
 * `{ ids }`, transparently falling back to bounded-concurrency per-item `{ id }` calls only when
 * talking to an older daemon that does not recognize `ids`. If a later chunk fails after earlier
 * chunks succeeded, returns the already-resolved IDs so callers preserve partial progress.
 */
export async function resolveAttentionIds(
  hostId: string,
  ids: readonly string[],
  call: BotResolveCaller,
  opts?: {
    forceSingle?: boolean;
    maxFallbackConcurrency?: number;
    maxBatchSize?: number;
    onLegacyIdsUnsupported?: () => void;
  },
): Promise<string[]> {
  if (ids.length === 0) return [];
  if (ids.length === 1) {
    await call('bots.resolve', { id: ids[0] }, hostId);
    return [ids[0]];
  }
  const concurrency = opts?.maxFallbackConcurrency ?? DEFAULT_FALLBACK_CONCURRENCY;
  const batchSize = Math.max(1, Math.min(opts?.maxBatchSize ?? MAX_RESOLVE_BATCH_SIZE, MAX_RESOLVE_BATCH_SIZE));
  let useSingle = !!opts?.forceSingle;
  if (useSingle) {
    return resolveIndividuallyBounded(hostId, ids, call, concurrency);
  }
  const resolved: string[] = [];
  for (let offset = 0; offset < ids.length; offset += batchSize) {
    const chunk = ids.slice(offset, offset + batchSize);
    if (useSingle) {
      resolved.push(...(await resolveIndividuallyBounded(hostId, chunk, call, concurrency)));
      continue;
    }
    if (chunk.length === 1) {
      try {
        await call('bots.resolve', { id: chunk[0] }, hostId);
        resolved.push(chunk[0]);
      } catch (e) {
        if (resolved.length > 0) return resolved;
        throw e;
      }
      continue;
    }
    try {
      await call('bots.resolve', { ids: chunk }, hostId);
      resolved.push(...chunk);
    } catch (e) {
      if (isLegacyIdsUnsupportedError(e)) {
        useSingle = true;
        opts?.onLegacyIdsUnsupported?.();
        resolved.push(...(await resolveIndividuallyBounded(hostId, chunk, call, concurrency)));
        continue;
      }
      if (resolved.length > 0) return resolved;
      throw e;
    }
  }
  return resolved;
}

export interface AutoResolveResult {
  resolved: string[];
  failed: string[];
  /** Suggested delay in ms before retrying failed/cooling items, or `null` if nothing needs retry. */
  retryAfterMs: number | null;
}

export interface BotAttentionAutoResolver {
  resolve(hostId: string, botId: string, ids: readonly string[], opts?: { force?: boolean }): Promise<AutoResolveResult>;
  recordResolved(hostId: string, ids: readonly string[]): void;
  filterStaleAttention<T extends AttentionLike>(hostId: string, listStartedAt: number, attention?: readonly T[] | null): T[];
  resetHost(hostId: string): void;
  resetAll(): void;
}

const DEFAULT_RETRY_COOLDOWN_MS = 5_000;
const DEFAULT_RESOLVED_GUARD_MS = 10_000;

/**
 * Create an epoch-safe deduplicating auto-resolver that:
 * - avoids duplicate in-flight RPCs and deduplicates repeated IDs within one call,
 * - remembers per-host legacy daemon fallback,
 * - filters out recently resolved IDs from older concurrent `bots.list` responses (zero badge flicker),
 * - backs off on transient failures while returning `retryAfterMs` and supporting explicit `force` retries,
 * - isolates reconnects via per-host epochs so stale in-flight RPCs cannot block or poison a reconnected host.
 */
export function createBotAttentionAutoResolver(deps: {
  call: BotResolveCaller;
  onResolved?: (hostId: string, botId: string, resolvedIds: string[]) => void;
  now?: () => number;
  retryCooldownMs?: number;
  resolvedGuardMs?: number;
  maxFallbackConcurrency?: number;
}): BotAttentionAutoResolver {
  const epochs = new Map<string, number>();
  const inFlight = new Set<string>();
  const cooldownUntil = new Map<string, number>();
  const resolvedAt = new Map<string, number>();
  const legacyHosts = new Set<string>();
  const now = deps.now ?? (() => Date.now());
  const retryCooldownMs = deps.retryCooldownMs ?? DEFAULT_RETRY_COOLDOWN_MS;
  const resolvedGuardMs = deps.resolvedGuardMs ?? DEFAULT_RESOLVED_GUARD_MS;

  const keyOf = (hostId: string, id: string) => `${hostId}::${id}`;
  const epochOf = (hostId: string) => epochs.get(hostId) ?? 0;

  const evictExpired = (ts: number) => {
    for (const [k, until] of cooldownUntil) {
      if (until <= ts) cooldownUntil.delete(k);
    }
    for (const [k, at] of resolvedAt) {
      if (resolvedGuardMs <= 0 || ts - at > resolvedGuardMs) resolvedAt.delete(k);
    }
  };

  return {
    async resolve(
      hostId: string,
      botId: string,
      ids: readonly string[],
      opts?: { force?: boolean },
    ): Promise<AutoResolveResult> {
      const ts = now();
      evictExpired(ts);

      const seen = new Set<string>();
      const pending: string[] = [];
      let minRemainingCooldown: number | null = null;

      for (const raw of ids) {
        const id = raw?.trim();
        if (!id || seen.has(id)) continue;
        seen.add(id);
        const k = keyOf(hostId, id);
        if (inFlight.has(k)) continue;
        const at = resolvedAt.get(k);
        if (at !== undefined && ts - at <= resolvedGuardMs) continue;
        const until = cooldownUntil.get(k);
        if (until !== undefined && until > ts) {
          if (opts?.force) {
            cooldownUntil.delete(k);
          } else {
            const rem = Math.max(1, until - ts);
            minRemainingCooldown = minRemainingCooldown === null ? rem : Math.min(minRemainingCooldown, rem);
            continue;
          }
        }
        pending.push(id);
      }

      if (pending.length === 0) {
        return { resolved: [], failed: [], retryAfterMs: minRemainingCooldown };
      }

      const myEpoch = epochOf(hostId);
      for (const id of pending) inFlight.add(keyOf(hostId, id));

      try {
        const resolved = await resolveAttentionIds(hostId, pending, deps.call, {
          forceSingle: legacyHosts.has(hostId),
          maxFallbackConcurrency: deps.maxFallbackConcurrency,
          onLegacyIdsUnsupported: () => {
            if (epochOf(hostId) === myEpoch) legacyHosts.add(hostId);
          },
        });
        if (epochOf(hostId) !== myEpoch) {
          return { resolved: [], failed: [], retryAfterMs: null };
        }
        const resolvedSet = new Set(resolved);
        const failed = pending.filter((id) => !resolvedSet.has(id));
        const settledAt = now();
        const retryAt = settledAt + retryCooldownMs;
        for (const id of resolved) {
          const k = keyOf(hostId, id);
          cooldownUntil.delete(k);
          if (resolvedGuardMs > 0) resolvedAt.set(k, settledAt);
        }
        for (const id of failed) {
          cooldownUntil.set(keyOf(hostId, id), retryAt);
        }
        if (resolved.length > 0) {
          deps.onResolved?.(hostId, botId, resolved);
        }
        const retryAfterMs =
          failed.length > 0
            ? minRemainingCooldown === null
              ? retryCooldownMs
              : Math.min(minRemainingCooldown, retryCooldownMs)
            : minRemainingCooldown;
        return { resolved, failed, retryAfterMs };
      } catch {
        if (epochOf(hostId) !== myEpoch) {
          return { resolved: [], failed: [], retryAfterMs: null };
        }
        const retryAt = now() + retryCooldownMs;
        for (const id of pending) {
          cooldownUntil.set(keyOf(hostId, id), retryAt);
        }
        const retryAfterMs =
          minRemainingCooldown === null ? retryCooldownMs : Math.min(minRemainingCooldown, retryCooldownMs);
        return { resolved: [], failed: pending, retryAfterMs };
      } finally {
        if (epochOf(hostId) === myEpoch) {
          for (const id of pending) inFlight.delete(keyOf(hostId, id));
        }
      }
    },

    recordResolved(hostId: string, ids: readonly string[]) {
      const ts = now();
      evictExpired(ts);
      for (const raw of ids) {
        const id = raw?.trim();
        if (!id) continue;
        const k = keyOf(hostId, id);
        cooldownUntil.delete(k);
        if (resolvedGuardMs > 0) resolvedAt.set(k, ts);
      }
    },

    filterStaleAttention<T extends AttentionLike>(
      hostId: string,
      listStartedAt: number,
      attention?: readonly T[] | null,
    ): T[] {
      if (!attention?.length) return [];
      const ts = now();
      evictExpired(ts);
      return attention.filter((a) => {
        const id = a.id?.trim();
        if (!id) return true;
        const at = resolvedAt.get(keyOf(hostId, id));
        return at === undefined || at < listStartedAt;
      });
    },

    resetHost(hostId: string) {
      epochs.set(hostId, epochOf(hostId) + 1);
      legacyHosts.delete(hostId);
      const prefix = `${hostId}::`;
      for (const k of [...inFlight]) {
        if (k.startsWith(prefix)) inFlight.delete(k);
      }
      for (const k of [...cooldownUntil.keys()]) {
        if (k.startsWith(prefix)) cooldownUntil.delete(k);
      }
      for (const k of [...resolvedAt.keys()]) {
        if (k.startsWith(prefix)) resolvedAt.delete(k);
      }
    },

    resetAll() {
      const hosts = new Set<string>(epochs.keys());
      for (const k of inFlight) hosts.add(k.split('::')[0]);
      for (const k of cooldownUntil.keys()) hosts.add(k.split('::')[0]);
      for (const k of resolvedAt.keys()) hosts.add(k.split('::')[0]);
      for (const h of legacyHosts) hosts.add(h);
      for (const h of hosts) {
        epochs.set(h, epochOf(h) + 1);
      }
      inFlight.clear();
      cooldownUntil.clear();
      resolvedAt.clear();
      legacyHosts.clear();
    },
  };
}
