/**
 * Pure session-visit MRU tracking and back/forward history pruning helpers.
 * Leaf module with zero React, store, or DOM dependencies so Node tests can exercise all transitions directly.
 */

export interface SessionRef {
  hostId: string;
  sessionId: string;
}

export const RECENT_SESSION_LIMIT = 50;

export function isSessionView(
  v: { kind: string },
): v is { kind: 'session'; hostId: string; sessionId: string; seq?: number } {
  return v.kind === 'session';
}

export function sameSessionRef(a: SessionRef, b: SessionRef): boolean {
  return a.hostId === b.hostId && a.sessionId === b.sessionId;
}

/** Compare views for navigation stack deduplication (ignores jump-to-message `seq` on session views). */
export function sameNavView(a: { kind: string }, b: { kind: string }): boolean {
  if (isSessionView(a) && isSessionView(b)) {
    return a.hostId === b.hostId && a.sessionId === b.sessionId;
  }
  return JSON.stringify(a) === JSON.stringify(b);
}

/** Record a visit to `ref` at the top (end) of the MRU list, deduplicating and enforcing `limit`. */
export function recordSessionVisit(
  recent: readonly SessionRef[],
  ref: SessionRef,
  limit = RECENT_SESSION_LIMIT,
): SessionRef[] {
  if (!ref.hostId || !ref.sessionId) return [...recent];
  const next = recent.filter((x) => !sameSessionRef(x, ref));
  next.push({ hostId: ref.hostId, sessionId: ref.sessionId });
  return next.length > limit ? next.slice(next.length - limit) : next;
}

/** Drop any removed sessions from the MRU list. */
export function pruneRecentSessions(
  recent: readonly SessionRef[],
  isRemoved: (ref: SessionRef) => boolean,
): SessionRef[] {
  return recent.filter((x) => !isRemoved(x));
}

/** Scan the MRU list from most recent to oldest and return the first still-valid session. */
export function pickPreviousSession(
  recent: readonly SessionRef[],
  isValid: (ref: SessionRef) => boolean,
): SessionRef | null {
  for (let i = recent.length - 1; i >= 0; i--) {
    const item = recent[i];
    if (isValid(item)) return item;
  }
  return null;
}

function collapseConsecutive<V extends { kind: string }>(list: readonly V[]): V[] {
  const out: V[] = [];
  for (const item of list) {
    if (out.length === 0 || !sameNavView(out[out.length - 1], item)) {
      out.push(item);
    }
  }
  return out;
}

/**
 * Remove deleted sessions from `past` and `future` stacks, collapse adjacent duplicates,
 * and trim trailing entries matching `currentView` from both stack tops (end of array).
 */
export function pruneViewHistory<V extends { kind: string }>(
  past: readonly V[],
  future: readonly V[],
  currentView: V,
  isRemoved: (v: V) => boolean,
): { past: V[]; future: V[] } {
  const nextPast = collapseConsecutive(past.filter((v) => !isRemoved(v)));
  while (nextPast.length > 0 && sameNavView(nextPast[nextPast.length - 1], currentView)) {
    nextPast.pop();
  }

  const nextFuture = collapseConsecutive(future.filter((v) => !isRemoved(v)));
  while (nextFuture.length > 0 && sameNavView(nextFuture[nextFuture.length - 1], currentView)) {
    nextFuture.pop();
  }

  return { past: nextPast, future: nextFuture };
}

export interface ResolveRemovalResult<V extends { kind: string }> {
  recent: SessionRef[];
  past: V[];
  future: V[];
  nextView: V;
  changedView: boolean;
}

/**
 * Resolve updated MRU list, back/forward stacks, and target view after one or more sessions are removed.
 * If the current view was not removed, keeps it in place while pruning stale history entries.
 */
export function resolveAfterSessionRemoval<V extends { kind: string }>(opts: {
  recent: readonly SessionRef[];
  past: readonly V[];
  future: readonly V[];
  currentView: V;
  isRemovedSession: (ref: SessionRef) => boolean;
  isValidFallback: (ref: SessionRef) => boolean;
  makeSessionView: (ref: SessionRef) => V;
  fallbackView: V;
  limit?: number;
}): ResolveRemovalResult<V> {
  let nextRecent = pruneRecentSessions(opts.recent, opts.isRemovedSession);
  const isRemovedView = (v: V) =>
    isSessionView(v) && opts.isRemovedSession({ hostId: v.hostId, sessionId: v.sessionId });

  if (!isRemovedView(opts.currentView)) {
    const cleaned = pruneViewHistory(opts.past, opts.future, opts.currentView, isRemovedView);
    return {
      recent: nextRecent,
      past: cleaned.past,
      future: cleaned.future,
      nextView: opts.currentView,
      changedView: false,
    };
  }

  const prev = pickPreviousSession(nextRecent, opts.isValidFallback);
  const nextView = prev ? opts.makeSessionView(prev) : opts.fallbackView;
  if (prev) {
    nextRecent = recordSessionVisit(nextRecent, prev, opts.limit ?? RECENT_SESSION_LIMIT);
  }
  const cleaned = pruneViewHistory(opts.past, opts.future, nextView, isRemovedView);
  return {
    recent: nextRecent,
    past: cleaned.past,
    future: cleaned.future,
    nextView,
    changedView: true,
  };
}

/** Choose the default host for New Session: prefer `lastHostId` if connected, else first connected host. */
export function pickDefaultHostId(
  hosts: readonly { id: string; connected: boolean }[],
  lastHostId?: string | null,
): string {
  if (lastHostId && hosts.some((h) => h.id === lastHostId && h.connected)) {
    return lastHostId;
  }
  return hosts.find((h) => h.connected)?.id ?? '';
}
