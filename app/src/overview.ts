// State behind the overview page (components/Home.tsx) that lives only on this device: which finished turns were
// seen and the recent activity feed. Kept out of store.ts, which only feeds it
// (`markSeen` on navigation, `recordChange` on session.updated).
import { useEffect, useState, useSyncExternalStore } from 'react';
import { trErr } from './i18n';
import { applyMarkSeen, applyMarkUnread, isTurnUnseen, pruneHostSeen, pruneSeenKeys } from './sidebarStatus';
import { isHostSession, isSideChatSession, type SessionInfo } from './types';
import { lsGet, lsSet } from './util';

const key = (hostId: string, sid: string) => `${hostId}::${sid}`;

/** A project on the overview: one directory on one host */
export const projKey = (hostId: string, cwd: string) => `${hostId}::${cwd}`;

/** A tiny observable: bump() re-renders every subscriber of use() */
function signal() {
  const subs = new Set<() => void>();
  let version = 0;
  return {
    bump() {
      version++;
      subs.forEach((f) => f());
    },
    use() {
      return useSyncExternalStore(
        (cb) => {
          subs.add(cb);
          return () => subs.delete(cb);
        },
        () => version,
      );
    },
  };
}

// ---------- Seen turns ("To review" column) ----------

const SEEN_KEY = 'ov-seen';
const UNREAD_KEY = 'ov-unread';
const SIDE_INIT_KEY = 'ov-seen-side-hosts';
const FLOOR_KEY = 'ov-seen-floor';
const seenSig = signal();
let seen: Record<string, number> = lsGet(SEEN_KEY, {});
/** Manual "Mark as Unread" overrides kept separate from `ov-seen` so SEEN_MAX eviction never drops older unread sessions */
let manualUnread: Record<string, number> = lsGet(UNREAD_KEY, {});
/** Per-host timestamp up to which turns count as seen after their `ov-seen` entries were evicted */
let seenFloor: Record<string, number> = lsGet(FLOOR_KEY, {});
/** Hosts whose existing side chats have been baselined on first sync (avoids client/host clock skew on upgrade) */
let sideHostInit: Record<string, boolean> = lsGet(SIDE_INIT_KEY, {});
/** Turns that ended before this device first ran this version count as seen, so old sessions don't flood the column */
const since: number = (() => {
  const v = lsGet<number>('ov-seen-since', 0);
  if (v) return v;
  const now = Date.now();
  lsSet('ov-seen-since', now);
  return now;
})();

export function markSeen(items: { hostId: string; sessionId: string; endedAt?: number }[]) {
  if (!items.length) return;
  const { seenChanged, unreadChanged, floorChanged } = applyMarkSeen(
    seen,
    manualUnread,
    items.map((it) => ({ key: key(it.hostId, it.sessionId), endedAt: it.endedAt })),
    Date.now(),
    seenFloor,
  );
  if (!seenChanged && !unreadChanged && !floorChanged) return;
  // Write the floor before `seen` so another window never reads the shrunken `seen` without it
  if (floorChanged) lsSet(FLOOR_KEY, seenFloor);
  if (seenChanged) lsSet(SEEN_KEY, seen);
  if (unreadChanged) lsSet(UNREAD_KEY, manualUnread);
  seenSig.bump();
}

/** Mark a finished session as unread on this device so it surfaces in the sidebar and Overview "To review" */
export function markUnread(hostId: string, sessionId: string, endedAt: number) {
  if (!applyMarkUnread(manualUnread, key(hostId, sessionId), endedAt)) return;
  lsSet(UNREAD_KEY, manualUnread);
  seenSig.bump();
}

/** Drop read/unread records for deleted sessions so they stop occupying `ov-seen` / `ov-unread` slots */
export function forgetSessions(hostId: string, sessionIds: readonly string[]) {
  if (!sessionIds.length) return;
  const { seenChanged, unreadChanged } = pruneSeenKeys(
    seen,
    manualUnread,
    sessionIds.map((id) => key(hostId, id)),
  );
  if (!seenChanged && !unreadChanged) return;
  if (seenChanged) lsSet(SEEN_KEY, seen);
  if (unreadChanged) lsSet(UNREAD_KEY, manualUnread);
  seenSig.bump();
}

/** Reconcile one host's read/unread records against its full `session.list`, removing sessions deleted elsewhere */
export function pruneHostSessions(hostId: string, sessions: readonly SessionInfo[]) {
  const live = new Set(sessions.map((s) => key(hostId, s.id)));
  const { seenChanged, unreadChanged } = pruneHostSeen(seen, manualUnread, seenFloor, sideHostInit, hostId, live);
  if (!seenChanged && !unreadChanged) return;
  if (seenChanged) lsSet(SEEN_KEY, seen);
  if (unreadChanged) lsSet(UNREAD_KEY, manualUnread);
  seenSig.bump();
}

/** Drop all per-host read/unread state when a host is removed */
export function forgetHost(hostId: string) {
  const { seenChanged, unreadChanged, floorChanged, sideInitChanged } = pruneHostSeen(
    seen,
    manualUnread,
    seenFloor,
    sideHostInit,
    hostId,
  );
  if (!seenChanged && !unreadChanged && !floorChanged && !sideInitChanged) return;
  if (seenChanged) lsSet(SEEN_KEY, seen);
  if (unreadChanged) lsSet(UNREAD_KEY, manualUnread);
  if (floorChanged) lsSet(FLOOR_KEY, seenFloor);
  if (sideInitChanged) lsSet(SIDE_INIT_KEY, sideHostInit);
  seenSig.bump();
}

/** Snapshot already-finished side chats on a host's first sync so historical side chats don't flood "To review"
 *  and unseen detection compares remote turn timestamps only against recorded remote timestamps (no clock skew). */
export function seedSideChatBaseline(hostId: string, sessions: readonly SessionInfo[]) {
  if (sideHostInit[hostId]) return;
  const items: { hostId: string; sessionId: string; endedAt: number }[] = [];
  for (const s of sessions) {
    if (isSideChatSession(s) && s.turn?.endedAt) {
      items.push({ hostId, sessionId: s.id, endedAt: s.turn.endedAt });
    }
  }
  sideHostInit = { ...sideHostInit, [hostId]: true };
  lsSet(SIDE_INIT_KEY, sideHostInit);
  if (items.length) markSeen(items);
  else seenSig.bump();
}

/** The last turn ended and the session wasn't opened on this device since */
export function unseenTurn(hostId: string, s: SessionInfo): boolean {
  const k = key(hostId, s.id);
  return isTurnUnseen({
    endedAt: s.turn?.endedAt,
    seenAt: seen[k],
    manualUnreadAt: manualUnread[k],
    floorAt: seenFloor[hostId],
    since,
    isSideChat: isSideChatSession(s),
    sideHostInitialized: !!sideHostInit[hostId],
  });
}

export const useSeenVersion = seenSig.use;

/** An error older than this no longer asks for attention */
export const ERROR_FRESH_MS = 24 * 3600 * 1000;

/** The session waits for the user: an approval or question, a turn cut off by a restart, paused auto-continue, or a recent error.
 *  Drives the overview's first column and the count on the sidebar's Overview entry. */
export function needsAttention(s: SessionInfo, now = Date.now()): boolean {
  if (s.tool === 'files' || s.tool === 'browser') return false;
  if (s.pendingPermissions > 0 || s.status === 'waiting-permission' || s.restartInterrupted || s.autoResumePaused) return true;
  return s.status === 'error' && now - (s.lastProcessErrorAt ?? s.updatedAt) < ERROR_FRESH_MS;
}

export type SideActiveKind = 'attn' | 'busy' | 'err' | 'wait';

/** Find the top-level host parent of a side chat / AI review child session, if still present */
export function findSideChatParent(sessions: readonly SessionInfo[] | undefined, s: SessionInfo): SessionInfo | undefined {
  if (!isSideChatSession(s) || !sessions) return undefined;
  const p = sessions.find((x) => x.id === s.parentId);
  return p && isHostSession(p) ? p : undefined;
}

/** True for ordinary top-level host sessions and valid side chats attached to them (excludes bottom terminals and Bot tasks) */
export function isOverviewSession(sessions: readonly SessionInfo[] | undefined, s: SessionInfo): boolean {
  return isHostSession(s) || !!findSideChatParent(sessions, s);
}

/** Active sidebar status for a chat session or side chat (running, waiting for approval/question/restart/paused-resume, fresh error, or auto-resume).
 *  Terminal-mode sessions keep status "running" while their PTY lives, so they do not report as busy here. */
export function sideActiveStatus(s: SessionInfo, now = Date.now()): SideActiveKind | null {
  if (s.tool === 'files' || s.tool === 'browser') return null;
  if (s.pendingPermissions > 0 || s.status === 'waiting-permission' || s.restartInterrupted || s.autoResumePaused) return 'attn';
  if (s.mode !== 'terminal' && (s.status === 'running' || s.status === 'starting')) return 'busy';
  if (s.status === 'error' && now - (s.lastProcessErrorAt ?? s.updatedAt) < ERROR_FRESH_MS) return 'err';
  if (s.autoResume) return 'wait';
  return null;
}

/** Count of host sessions and valid side chats currently needing user attention */
export function countAttentionSessions(
  sessionsByHost: Record<string, SessionInfo[]>,
  hostIds?: readonly string[],
  now = Date.now(),
): number {
  let n = 0;
  for (const id of hostIds ?? Object.keys(sessionsByHost)) {
    const list = sessionsByHost[id] ?? [];
    for (const x of list) if (isOverviewSession(list, x) && needsAttention(x, now)) n++;
  }
  return n;
}

/** Count of host sessions and valid side chats with pending permission requests (app title & mobile menu badge) */
export function countPendingApprovalSessions(sessionsByHost: Record<string, SessionInfo[]>): number {
  let n = 0;
  for (const list of Object.values(sessionsByHost)) {
    for (const x of list) if (isOverviewSession(list, x) && x.pendingPermissions > 0) n++;
  }
  return n;
}

// localStorage is shared between windows: pick up what another window marked
if (typeof window !== 'undefined') {
  window.addEventListener('storage', (e) => {
    if (e.key === SEEN_KEY) {
      seen = lsGet(SEEN_KEY, {});
      seenSig.bump();
    } else if (e.key === UNREAD_KEY) {
      manualUnread = lsGet(UNREAD_KEY, {});
      seenSig.bump();
    } else if (e.key === FLOOR_KEY) {
      seenFloor = lsGet(FLOOR_KEY, {});
      seenSig.bump();
    } else if (e.key === SIDE_INIT_KEY) {
      sideHostInit = lsGet(SIDE_INIT_KEY, {});
      seenSig.bump();
    }
  });
}

// ---------- Activity feed ----------

/** A path under the session directory, relative to it */
export function relPath(p: string, cwd: string) {
  const c = cwd.replace(/[\\/]+$/, '');
  return p.startsWith(c + '/') || p.startsWith(c + '\\') ? p.slice(c.length + 1) : p;
}

export type FeedKind = 'permission' | 'question' | 'done' | 'rejected' | 'error' | 'limit';

export interface FeedItem {
  id: number;
  hostId: string;
  sessionId: string;
  kind: FeedKind;
  at: number;
  /** done: files edited in the turn; limit: when it continues */
  files?: number;
  resumeAt?: number;
  /** permission / rejected: the request's command / path / title */
  text?: string;
}

const FEED_MAX = 30;
const feedSig = signal();
let feed: FeedItem[] = [];
let feedSeq = 0;

const push = (it: Omit<FeedItem, 'id' | 'at'>) => {
  feed = [{ ...it, id: ++feedSeq, at: Date.now() }, ...feed].slice(0, FEED_MAX);
  feedSig.bump();
};

/** Called for every session.updated with the info held before it. Only changes after the app started are recorded:
 *  the feed is in memory, so it starts empty on every launch */
export function recordChange(hostId: string, prev: SessionInfo | undefined, next: SessionInfo, sessions?: readonly SessionInfo[]) {
  if (!prev || !isOverviewSession(sessions, next)) return;
  const base = { hostId, sessionId: next.id };
  if (next.pending && next.pending.requestId !== prev.pending?.requestId) {
    const p = next.pending;
    push({ ...base, kind: p.question ? 'question' : 'permission', text: (p.detailKind === 'file' && p.detail ? relPath(p.detail, next.cwd) : p.detail) || trErr(p.title, p.titleDetail) });
  }
  if (next.status === 'error' && prev.status !== 'error') push({ ...base, kind: 'error' });
  if (next.autoResume && !prev.autoResume) push({ ...base, kind: 'limit', resumeAt: next.autoResume.at });
  const end = next.turn?.endedAt;
  // A turn closed by the process exiting isn't "finished"
  if (end && end !== prev.turn?.endedAt && next.status !== 'error' && next.status !== 'exited' && !next.autoResume) {
    const rejected = next.turn?.rejected;
    push(rejected ? { ...base, kind: 'rejected', text: relPath(rejected, next.cwd) } : { ...base, kind: 'done', files: next.turn?.filesChanged ?? 0 });
  }
}

export function useFeed(): FeedItem[] {
  feedSig.use();
  return feed;
}

// ---------- Page visibility and timers ----------

const visSig = signal();
if (typeof document !== 'undefined') document.addEventListener('visibilitychange', () => visSig.bump());

/** Whether the page is visible; minimized windows and backgrounded phones are not */
export function usePageVisible(): boolean {
  visSig.use();
  return typeof document === 'undefined' || document.visibilityState === 'visible';
}

/** Date.now(), refreshed every `ms` while `active` and the page is visible (no timer otherwise) */
export function useNow(ms: number, active = true): number {
  const visible = usePageVisible();
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!active || !visible) return;
    setNow(Date.now());
    const t = setInterval(() => setNow(Date.now()), ms);
    return () => clearInterval(t);
  }, [ms, active, visible]);
  return now;
}
