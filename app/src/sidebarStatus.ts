// Pure status-classification helpers for sidebar rows, side-chat rollups, folded directories, and read/unread toggles.
import { suppressesCompletionNotice, type ErrorDetail, type SessionInfo } from './types.ts';

export type SessionDotClass = 'attn' | 'busy' | 'err' | 'off' | 'idle';

export type SideActiveKind = 'attn' | 'busy' | 'err' | 'wait';
export type SidebarSideKind = SideActiveKind | 'unread';
export type GroupSummaryKind = SideActiveKind | 'unread';

export type SidebarMainStatus =
  | { kind: 'attn-count'; count: number }
  | { kind: 'attn' }
  | { kind: 'busy' }
  | { kind: 'err' }
  | { kind: 'wait'; at: number }
  | { kind: 'paused' }
  | { kind: 'unread' }
  | { kind: 'none' };

export const GROUP_SUMMARY_PRIO: Record<GroupSummaryKind, number> = {
  attn: 0,
  busy: 1,
  err: 2,
  wait: 3,
  unread: 4,
};

/** Terminal / shell sessions keep status "running" while their PTY lives; treat them as alive rather than spinning busy. */
export function isTerminalLiveSession(s: SessionInfo): boolean {
  if (s.tool === 'files' || s.tool === 'browser') return false;
  return s.mode === 'terminal' && (s.status === 'running' || s.status === 'starting');
}

/** Chat-mode session actively executing or starting a turn. */
export function isChatRunningSession(s: SessionInfo): boolean {
  if (s.tool === 'files' || s.tool === 'browser') return false;
  return s.mode === 'structured' && (s.status === 'running' || s.status === 'starting');
}

/** Coarse status bucket for a session (used by Sidebar, Palette, and row CSS classes). */
export function sessionStatusClass(s: SessionInfo): SessionDotClass {
  if (s.tool === 'files' || s.tool === 'browser') return 'idle';
  if (s.pendingPermissions > 0 || s.status === 'waiting-permission' || s.restartInterrupted) return 'attn';
  if (isChatRunningSession(s)) return 'busy';
  if (s.status === 'error') return 'err';
  if (s.status === 'exited') return 'off';
  return 'idle';
}

/** Whether a session has an actionable status that should take precedence over the unread completed indicator. */
function hasHigherPriorityStatus(s: SessionInfo): boolean {
  const cls = sessionStatusClass(s);
  return cls === 'attn' || cls === 'busy' || cls === 'err' || !!s.autoResume || !!s.autoResumePaused;
}

/** Whether a session should display the "completed, unread" indicator in the sidebar or command palette. */
export function isSessionUnread(s: SessionInfo, opts: { unseen: boolean; active: boolean }): boolean {
  if (opts.active || !opts.unseen) return false;
  if (s.tool === 'files' || s.tool === 'browser' || s.mode !== 'structured') return false;
  return !hasHigherPriorityStatus(s);
}

/** Whether the context menu should offer "Mark as Read" / "Mark as Unread" for this session. */
export function canToggleReadState(s: SessionInfo): boolean {
  if (s.tool === 'files' || s.tool === 'browser' || s.mode !== 'structured') return false;
  if (!s.turn?.endedAt) return false;
  return !hasHigherPriorityStatus(s);
}

/** Resolve the single primary status indicator shown in a sidebar session row's right slot. */
export function resolveMainStatus(s: SessionInfo, opts: { unseen: boolean; active: boolean }): SidebarMainStatus {
  if (s.tool === 'files' || s.tool === 'browser') return { kind: 'none' };
  if (s.pendingPermissions > 0) return { kind: 'attn-count', count: s.pendingPermissions };
  const cls = sessionStatusClass(s);
  if (cls === 'attn') return { kind: 'attn' };
  if (cls === 'busy') return { kind: 'busy' };
  if (cls === 'err') return { kind: 'err' };
  if (s.autoResume) return { kind: 'wait', at: s.autoResume.at };
  if (s.autoResumePaused) return { kind: 'paused' };
  if (isSessionUnread(s, opts)) return { kind: 'unread' };
  return { kind: 'none' };
}

/** Pick the higher-priority summary kind between two candidates. */
export function pickGroupSummary(cur: GroupSummaryKind | null, next: GroupSummaryKind | null): GroupSummaryKind | null {
  if (!next) return cur;
  if (!cur || GROUP_SUMMARY_PRIO[next] < GROUP_SUMMARY_PRIO[cur]) return next;
  return cur;
}

export const SEEN_MAX = 1000;
export const MANUAL_UNREAD_MAX = 200;

/** Host part of an `ov-seen` key (`${hostId}::${sessionId}`); session ids never contain `::`. */
export function seenKeyHost(k: string): string {
  const i = k.lastIndexOf('::');
  return i < 0 ? '' : k.slice(0, i);
}

/** Record seen timestamps and clear any matching manual unread marks; caps `seen` at `maxEntries`.
 *  Evicting an entry would make its session unread again (and a just-marked old turn would be evicted at once,
 *  so "Mark read" appeared to do nothing), so `floor` keeps, per host, the newest evicted timestamp:
 *  every turn of that host ending at or before it counts as seen. */
export function applyMarkSeen(
  seen: Record<string, number>,
  manualUnread: Record<string, number>,
  items: readonly { key: string; endedAt?: number }[],
  now: number,
  floor: Record<string, number> = {},
  maxEntries = SEEN_MAX,
): { seenChanged: boolean; unreadChanged: boolean; floorChanged: boolean } {
  let seenChanged = false;
  let unreadChanged = false;
  let floorChanged = false;
  for (const it of items) {
    const val = Math.max(seen[it.key] ?? 0, it.endedAt ?? now);
    if (seen[it.key] !== val) {
      seen[it.key] = val;
      seenChanged = true;
    }
    if (it.key in manualUnread) {
      delete manualUnread[it.key];
      unreadChanged = true;
    }
  }
  if (seenChanged) {
    const keys = Object.keys(seen);
    if (keys.length > maxEntries) {
      keys.sort((a, b) => seen[a] - seen[b]);
      for (const k of keys.slice(0, keys.length - maxEntries)) {
        const h = seenKeyHost(k);
        if (h && seen[k] > (floor[h] ?? 0)) {
          floor[h] = seen[k];
          floorChanged = true;
        }
        delete seen[k];
      }
    }
  }
  return { seenChanged, unreadChanged, floorChanged };
}

/** Record a manual unread mark in a dedicated map so `ov-seen` LRU eviction never drops older unread sessions. */
export function applyMarkUnread(
  manualUnread: Record<string, number>,
  k: string,
  endedAt: number,
  maxEntries = MANUAL_UNREAD_MAX,
): boolean {
  if (!endedAt) return false;
  if (manualUnread[k] === endedAt) return false;
  manualUnread[k] = endedAt;
  const keys = Object.keys(manualUnread);
  if (keys.length > maxEntries) {
    keys.sort((a, b) => manualUnread[a] - manualUnread[b]);
    for (const old of keys.slice(0, keys.length - maxEntries)) delete manualUnread[old];
  }
  return true;
}

/** Drop specific `hostId::sessionId` entries from `seen` and `manualUnread` (e.g. after session deletion). */
export function pruneSeenKeys(
  seen: Record<string, number>,
  manualUnread: Record<string, number>,
  keys: readonly string[],
): { seenChanged: boolean; unreadChanged: boolean } {
  let seenChanged = false;
  let unreadChanged = false;
  for (const k of keys) {
    if (k in seen) {
      delete seen[k];
      seenChanged = true;
    }
    if (k in manualUnread) {
      delete manualUnread[k];
      unreadChanged = true;
    }
  }
  return { seenChanged, unreadChanged };
}

/** Drop stale entries for one host when syncing its full `session.list` (`liveKeys` provided),
 *  or drop all per-host read/unread state when the host itself is removed (`liveKeys` omitted). */
export function pruneHostSeen(
  seen: Record<string, number>,
  manualUnread: Record<string, number>,
  floor: Record<string, number>,
  sideHostInit: Record<string, boolean>,
  hostId: string,
  liveKeys?: ReadonlySet<string>,
): { seenChanged: boolean; unreadChanged: boolean; floorChanged: boolean; sideInitChanged: boolean } {
  let seenChanged = false;
  let unreadChanged = false;
  let floorChanged = false;
  let sideInitChanged = false;
  for (const k of Object.keys(seen)) {
    if (seenKeyHost(k) === hostId && (!liveKeys || !liveKeys.has(k))) {
      delete seen[k];
      seenChanged = true;
    }
  }
  for (const k of Object.keys(manualUnread)) {
    if (seenKeyHost(k) === hostId && (!liveKeys || !liveKeys.has(k))) {
      delete manualUnread[k];
      unreadChanged = true;
    }
  }
  if (!liveKeys) {
    if (hostId in floor) {
      delete floor[hostId];
      floorChanged = true;
    }
    if (hostId in sideHostInit) {
      delete sideHostInit[hostId];
      sideInitChanged = true;
    }
  }
  return { seenChanged, unreadChanged, floorChanged, sideInitChanged };
}

/** Whether a session's latest completed turn is unseen on this device (explicit manual unread overrides `since`, `seen`, and `silentCompletion`). */
export function isTurnUnseen(params: {
  endedAt?: number;
  seenAt?: number;
  manualUnreadAt?: number;
  /** Per-host floor left by `ov-seen` eviction (see `applyMarkSeen`) */
  floorAt?: number;
  since: number;
  isSideChat: boolean;
  sideHostInitialized: boolean;
  /** Suppress automatic unread marking for AI-dispatched / Bot-task turns */
  silentCompletion?: boolean;
}): boolean {
  const { endedAt, seenAt, manualUnreadAt, floorAt, since, isSideChat, sideHostInitialized, silentCompletion } = params;
  if (!endedAt) return false;
  if (manualUnreadAt !== undefined && endedAt >= manualUnreadAt) return true;
  if (silentCompletion) return false;
  const mark = Math.max(seenAt ?? 0, floorAt ?? 0);
  if (isSideChat) {
    if (!sideHostInitialized) return false;
    return endedAt > mark;
  }
  return endedAt > Math.max(since, mark);
}

export type FeedEventDraft =
  | { kind: 'permission' | 'question'; text: string }
  | { kind: 'error' }
  | { kind: 'limit'; resumeAt: number }
  | { kind: 'rejected'; text: string }
  | { kind: 'done'; files: number };

function feedRelPath(p: string, cwd: string): string {
  const c = cwd.replace(/[\\/]+$/, '');
  return p.startsWith(c + '/') || p.startsWith(c + '\\') ? p.slice(c.length + 1) : p;
}

/** Pure diff between two snapshots of an overview session, producing activity feed entries.
 *  AI-dispatched / Bot-task sessions suppress `done` and `limit` while keeping `permission`, `question`, `error`, and `rejected`. */
export function deriveFeedEvents(
  prev: SessionInfo,
  next: SessionInfo,
  formatTitle: (title: string, detail?: ErrorDetail | null) => string = (title) => title,
): FeedEventDraft[] {
  const out: FeedEventDraft[] = [];
  const silent = suppressesCompletionNotice(next);
  if (next.pending && next.pending.requestId !== prev.pending?.requestId) {
    const p = next.pending;
    out.push({
      kind: p.question ? 'question' : 'permission',
      text:
        (p.detailKind === 'file' && p.detail ? feedRelPath(p.detail, next.cwd) : p.detail) ||
        formatTitle(p.title, p.titleDetail),
    });
  }
  if (next.status === 'error' && prev.status !== 'error') {
    out.push({ kind: 'error' });
  }
  if (!silent && next.autoResume && !prev.autoResume) {
    out.push({ kind: 'limit', resumeAt: next.autoResume.at });
  }
  const end = next.turn?.endedAt;
  // A turn closed by the process exiting isn't "finished"
  if (end && end !== prev.turn?.endedAt && next.status !== 'error' && next.status !== 'exited' && !next.autoResume) {
    const rejected = next.turn?.rejected;
    if (rejected) {
      out.push({ kind: 'rejected', text: feedRelPath(rejected, next.cwd) });
    } else if (!silent) {
      out.push({ kind: 'done', files: next.turn?.filesChanged ?? 0 });
    }
  }
  return out;
}
