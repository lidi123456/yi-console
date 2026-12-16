// Pure, framework-free helpers for the Orca-style left App Rail: deterministic host monograms,
// tone palette, 3-way host status filtering, host rail rollups, and cross-host Inbox bucketing.
import { isHostSession, isSideChatSession, type SessionInfo } from './types.ts';
import {
  isChatRunningSession,
  isSessionUnread,
  isTerminalLiveSession,
  pickGroupSummary,
  type GroupSummaryKind,
} from './sidebarStatus.ts';

export type HostStatusFilter = 'all' | 'running' | 'pending';

export type RailScope =
  | { kind: 'home' }
  | { kind: 'notes' }
  | { kind: 'bots' }
  | { kind: 'host'; hostId: string };

const CJK_CHAR_RE = /[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff]/;
const ERROR_FRESH_MS = 24 * 3600 * 1000;

/** Mirror of overview.ts needsAttention (kept React-free for pure unit testing). */
export function sessionNeedsAttention(s: SessionInfo, now = Date.now()): boolean {
  if (s.tool === 'files' || s.tool === 'browser') return false;
  if (s.pendingPermissions > 0 || s.status === 'waiting-permission' || s.restartInterrupted || s.autoResumePaused) {
    return true;
  }
  return s.status === 'error' && now - (s.lastProcessErrorAt ?? s.updatedAt) < ERROR_FRESH_MS;
}

/** Mirror of overview.ts sideActiveStatus (React-free). */
function sessionActiveKind(s: SessionInfo, now: number): Exclude<GroupSummaryKind, 'unread'> | null {
  if (s.tool === 'files' || s.tool === 'browser') return null;
  if (s.pendingPermissions > 0 || s.status === 'waiting-permission' || s.restartInterrupted || s.autoResumePaused) {
    return 'attn';
  }
  if (s.mode !== 'terminal' && (s.status === 'running' || s.status === 'starting')) return 'busy';
  if (s.status === 'error' && now - (s.lastProcessErrorAt ?? s.updatedAt) < ERROR_FRESH_MS) return 'err';
  if (s.autoResume) return 'wait';
  return null;
}

/** Produce a compact 1-2 character monogram for a host rail tile (supports Latin, digits, and CJK names). */
export function hostMonogram(name: string, kind?: string): string {
  const clean = (name || '').trim();
  if (!clean) return kind === 'local' ? 'LC' : 'H';

  const lower = clean.toLowerCase();
  if (lower === 'local' || lower === 'localhost') return 'LC';

  const chars = [...clean];
  if (CJK_CHAR_RE.test(chars[0])) {
    const asciiToken = clean.match(/[A-Za-z][A-Za-z0-9]*/);
    if (asciiToken) return `${chars[0]}${asciiToken[0][0].toUpperCase()}`;
    const digitToken = clean.match(/\d+/);
    if (digitToken) {
      const compact = digitToken[0].replace(/^0+/, '') || '0';
      return `${chars[0]}${compact.slice(-1)}`;
    }
    return chars[0];
  }

  const parts = clean
    .replace(/([a-z0-9])([A-Z])/g, '$1 $2')
    .split(/[\s\-_./:@]+/)
    .filter(Boolean);

  const alphaParts = parts.filter((p) => /[A-Za-z]/.test(p));
  if (alphaParts.length >= 2) {
    return `${alphaParts[0][0]}${alphaParts[1][0]}`.toUpperCase();
  }

  const single = (alphaParts[0] || parts[0] || clean).replace(/[^A-Za-z0-9]/g, '');
  if (single.length >= 2) return single.slice(0, 2).toUpperCase();
  return (single[0] || chars[0]).toUpperCase();
}

/** Build collision-aware monograms for a list of hosts (disambiguates shared-prefix CJK and numbered Latin names). */
export function buildHostMonograms(
  hosts: readonly { id: string; name: string; kind?: string }[],
): Map<string, string> {
  const result = new Map<string, string>();
  const groups = new Map<string, { id: string; name: string; kind?: string }[]>();

  for (const h of hosts) {
    const base = hostMonogram(h.name, h.kind);
    result.set(h.id, base);
    let arr = groups.get(base);
    if (!arr) groups.set(base, (arr = []));
    arr.push(h);
  }

  for (const [base, group] of groups) {
    if (group.length <= 1) continue;
    const stripped = group.map((h) => [...(h.name || '').trim().replace(/[\s\-_./:@]+/g, '')]);
    const cjkGroup = group.every((h) => CJK_CHAR_RE.test([...(h.name || '').trim()][0] ?? ''));

    if (cjkGroup) {
      const maxLen = stripped.reduce((m, c) => Math.max(m, c.length), 0);
      let diffIdx = -1;
      for (let i = 1; i < maxLen; i++) {
        const seen = new Set(stripped.map((c) => c[i] ?? ''));
        if (seen.size > 1) {
          diffIdx = i;
          break;
        }
      }
      if (diffIdx >= 1) {
        group.forEach((h, idx) => {
          const ch = stripped[idx][diffIdx];
          if (ch) result.set(h.id, `${stripped[idx][0]}${ch.toUpperCase()}`);
        });
        continue;
      }
    }

    // Disambiguate colliding Latin / mixed host names via trailing digits (e.g. prod-gpu-01 / prod-gpu-02 -> P1 / P2)
    const digits = group.map((h) => {
      const m = (h.name || '').trim().match(/(\d+)\s*$/);
      if (!m) return null;
      return (m[1].replace(/^0+/, '') || '0').slice(-1);
    });
    if (digits.every((d) => d !== null) && new Set(digits).size === group.length) {
      const lead = [...base][0] || 'H';
      group.forEach((h, idx) => result.set(h.id, `${lead}${digits[idx]}`));
    }
  }

  return result;
}

/** Deterministic tonal index (0..5) for a host rail monogram tile. Local host is pinned to cobalt (0). */
export function hostToneIndex(hostId: string, kind?: string): number {
  if (kind === 'local' || hostId === 'local') return 0;
  let hash = 2166136261;
  for (let i = 0; i < hostId.length; i++) {
    hash ^= hostId.charCodeAt(i);
    hash = Math.imul(hash, 16777619);
  }
  return 1 + ((hash >>> 0) % 5);
}

/** Check whether a session matches the 3-way host sidebar status filter. */
export function matchesHostStatusFilter(
  s: SessionInfo,
  filter: HostStatusFilter,
  opts: {
    unseen: boolean;
    active: boolean;
    sideSummary?: GroupSummaryKind | null;
    now?: number;
  },
): boolean {
  if (filter === 'all') return true;
  const now = opts.now ?? Date.now();
  const side = opts.sideSummary ?? null;
  if (filter === 'running') {
    return (
      isChatRunningSession(s) ||
      !!s.autoResume ||
      isTerminalLiveSession(s) ||
      side === 'busy' ||
      side === 'wait'
    );
  }
  return (
    sessionNeedsAttention(s, now) ||
    isSessionUnread(s, { unseen: opts.unseen, active: opts.active }) ||
    side === 'attn' ||
    side === 'err' ||
    side === 'unread'
  );
}

export interface HostRailSummary {
  total: number;
  attn: number;
  running: number;
  busy: number;
  unread: number;
  pending: number;
  summary: GroupSummaryKind | null;
}

export type HostRailIndicator =
  | { kind: 'attn'; count: number }
  | { kind: 'loading'; muted: boolean }
  | { kind: 'unread' }
  | { kind: 'error' }
  | { kind: 'none' };

/** Resolve the single top-right corner indicator for a host tile on the far-left App Rail.
 *  Connection state is encoded on the tile surface itself (tinted when connected, desaturated gray when offline);
 *  at most one top-right indicator is shown so tiles stay calm and unambiguous. */
export function resolveHostRailIndicator(
  status: string | undefined,
  sum: HostRailSummary | undefined,
): HostRailIndicator {
  if (status === 'connecting') return { kind: 'loading', muted: true };
  if (status === 'error') return { kind: 'error' };
  if (status !== 'connected') return { kind: 'none' };
  if (sum && sum.attn > 0) return { kind: 'attn', count: sum.attn };
  if (sum && sum.busy > 0) return { kind: 'loading', muted: false };
  if (sum && sum.unread > 0) return { kind: 'unread' };
  return { kind: 'none' };
}

/** Roll up session counts and highest-priority indicator for a host rail tile. */
export function summarizeHostForRail(
  hostId: string,
  sessions: readonly SessionInfo[] | undefined,
  opts: {
    activeSessionId?: string | null;
    isUnseen?: (hostId: string, s: SessionInfo) => boolean;
    now?: number;
  } = {},
): HostRailSummary {
  const list = sessions ?? [];
  const now = opts.now ?? Date.now();
  const activeSessionId = opts.activeSessionId ?? null;
  const checkUnseen = opts.isUnseen ?? (() => false);

  const sideByParent = new Map<string, SessionInfo[]>();
  for (const s of list) {
    if (!isSideChatSession(s)) continue;
    let arr = sideByParent.get(s.parentId!);
    if (!arr) sideByParent.set(s.parentId!, (arr = []));
    arr.push(s);
  }

  let total = 0;
  let attn = 0;
  let running = 0;
  let busy = 0;
  let unread = 0;
  let pending = 0;
  let summary: GroupSummaryKind | null = null;

  for (const s of list) {
    if (!isHostSession(s)) continue;
    total++;
    const active = activeSessionId === s.id;
    const unseen = checkUnseen(hostId, s);

    let sideBest: GroupSummaryKind | null = null;
    let sideBusy = false;
    let sideUnread = false;
    for (const sc of sideByParent.get(s.id) ?? []) {
      const sa = sessionActiveKind(sc, now);
      if (sa) {
        sideBest = pickGroupSummary(sideBest, sa);
        if (sa === 'busy') sideBusy = true;
      } else if (isSessionUnread(sc, { unseen: checkUnseen(hostId, sc), active: false })) {
        sideBest = pickGroupSummary(sideBest, 'unread');
        sideUnread = true;
      }
      if (sessionNeedsAttention(sc, now)) attn++;
    }

    const mainUnread = isSessionUnread(s, { unseen, active });
    if (sessionNeedsAttention(s, now)) attn++;
    if (matchesHostStatusFilter(s, 'running', { unseen, active, sideSummary: sideBest, now })) running++;
    if (isChatRunningSession(s) || sideBusy) busy++;
    if (mainUnread || sideUnread) unread++;
    if (matchesHostStatusFilter(s, 'pending', { unseen, active, sideSummary: sideBest, now })) pending++;

    summary = pickGroupSummary(summary, sessionActiveKind(s, now));
    if (mainUnread) summary = pickGroupSummary(summary, 'unread');
    summary = pickGroupSummary(summary, sideBest);
  }

  return { total, attn, running, busy, unread, pending, summary };
}

export interface InboxBotCandidate {
  hostId: string;
  hostName: string;
  hostKind?: string;
  botId: string;
  botName: string;
  sessionId?: string | null;
  attnCount: number;
  dot: 'attn' | 'busy' | 'err' | null;
  updatedAt: number;
}

export type InboxItem =
  | {
      kind: 'session';
      key: string;
      hostId: string;
      hostName: string;
      hostMono: string;
      hostTone: number;
      s: SessionInfo;
      parent?: SessionInfo;
      updatedAt: number;
    }
  | {
      kind: 'bot';
      key: string;
      hostId: string;
      hostName: string;
      hostMono: string;
      hostTone: number;
      botId: string;
      botName: string;
      sessionId?: string | null;
      attnCount: number;
      dot: 'attn' | 'busy' | 'err' | null;
      updatedAt: number;
    };

export interface InboxBuckets {
  needsYou: InboxItem[];
  running: InboxItem[];
  toReview: InboxItem[];
  recent: InboxItem[];
}

/** Build cross-host + Bot Inbox triage buckets for the Option A Home drawer. */
export function buildInboxBuckets(
  hosts: readonly { id: string; name: string; kind?: string }[],
  sessionsByHost: Record<string, SessionInfo[]>,
  bots: readonly InboxBotCandidate[],
  opts: {
    activeViewHostId?: string | null;
    activeViewSessionId?: string | null;
    isUnseen?: (hostId: string, s: SessionInfo) => boolean;
    recentLimit?: number;
    now?: number;
  } = {},
): InboxBuckets {
  const now = opts.now ?? Date.now();
  const checkUnseen = opts.isUnseen ?? (() => false);
  const recentLimit = opts.recentLimit ?? 8;

  const needsYou: InboxItem[] = [];
  const running: InboxItem[] = [];
  const toReview: InboxItem[] = [];
  const recent: InboxItem[] = [];
  const hostMonos = buildHostMonograms(hosts);

  for (const h of hosts) {
    const hostId = h.id;
    const hostMono = hostMonos.get(hostId) ?? hostMonogram(h.name, h.kind);
    const hostTone = hostToneIndex(hostId, h.kind);
    const list = sessionsByHost[hostId] ?? [];
    const topById = new Map<string, SessionInfo>();
    for (const s of list) {
      if (isHostSession(s)) topById.set(s.id, s);
    }

    for (const s of list) {
      const top = isHostSession(s);
      const parent = top ? undefined : isSideChatSession(s) ? topById.get(s.parentId!) : undefined;
      if (!top && !parent) continue;

      const active = opts.activeViewHostId === hostId && opts.activeViewSessionId === s.id;
      const item: InboxItem = {
        kind: 'session',
        key: `${hostId}::${s.id}`,
        hostId,
        hostName: h.name,
        hostMono,
        hostTone,
        s,
        parent,
        updatedAt: s.updatedAt,
      };

      if (s.tool === 'files' || s.tool === 'browser') {
        if (top) recent.push(item);
        continue;
      }

      if (sessionNeedsAttention(s, now)) {
        needsYou.push(item);
      } else if (isChatRunningSession(s) || (s.mode === 'structured' && !!s.autoResume)) {
        running.push(item);
      } else if (isSessionUnread(s, { unseen: checkUnseen(hostId, s), active })) {
        toReview.push(item);
      } else if (top) {
        recent.push(item);
      }
    }
  }

  for (const b of bots) {
    const item: InboxItem = {
      kind: 'bot',
      key: `bot::${b.hostId}::${b.botId}`,
      hostId: b.hostId,
      hostName: b.hostName,
      hostMono: hostMonos.get(b.hostId) ?? hostMonogram(b.hostName, b.hostKind),
      hostTone: hostToneIndex(b.hostId, b.hostKind),
      botId: b.botId,
      botName: b.botName,
      sessionId: b.sessionId,
      attnCount: b.attnCount,
      dot: b.dot,
      updatedAt: b.updatedAt,
    };
    if (b.attnCount > 0 || b.dot === 'err') {
      needsYou.push(item);
    } else if (b.dot === 'busy') {
      running.push(item);
    }
  }

  const byUpdatedDesc = (a: InboxItem, b: InboxItem) => b.updatedAt - a.updatedAt;
  needsYou.sort(byUpdatedDesc);
  running.sort(byUpdatedDesc);
  toReview.sort(byUpdatedDesc);
  recent.sort(byUpdatedDesc);

  return {
    needsYou,
    running,
    toReview,
    recent: Number.isFinite(recentLimit) ? recent.slice(0, Math.max(0, recentLimit)) : recent,
  };
}

/** Two-stage active index lookup in an Inbox triage queue: exact item key first, parent/bot fallback only when not targeting a side chat. */
export function findTriageActiveIndex(
  queue: readonly InboxItem[],
  opts: {
    hostId: string;
    sessionId: string;
    activeKey?: string | null;
    isActiveKeySideChat?: boolean;
  },
): number {
  const currentKey = opts.activeKey ?? `${opts.hostId}::${opts.sessionId}`;
  const exact = queue.findIndex((it) => it.key === currentKey);
  if (exact >= 0) return exact;
  if (opts.isActiveKeySideChat) return -1;
  return queue.findIndex(
    (it) =>
      (it.kind === 'session' && !it.parent && it.hostId === opts.hostId && it.s.id === opts.sessionId) ||
      (it.kind === 'bot' && it.hostId === opts.hostId && it.sessionId === opts.sessionId),
  );
}

/** Resolve the active queue mode (needsYou -> toReview -> calm), active index, and next item for SessionTriageBar. */
export function resolveTriageBarState(
  buckets: Pick<InboxBuckets, 'needsYou' | 'toReview'>,
  opts: {
    hostId: string;
    sessionId: string;
    activeKey?: string | null;
    isActiveKeySideChat?: boolean;
  },
): {
  mode: 'attn' | 'review' | 'calm';
  total: number;
  activeIdx: number;
  nextItem: InboxItem | undefined;
} {
  const pickNext = (queue: readonly InboxItem[], idx: number): InboxItem | undefined => {
    if (queue.length === 0) return undefined;
    if (idx >= 0) return queue.length > 1 ? queue[(idx + 1) % queue.length] : undefined;
    return queue[0];
  };

  if (buckets.needsYou.length > 0) {
    const activeIdx = findTriageActiveIndex(buckets.needsYou, opts);
    return {
      mode: 'attn',
      total: buckets.needsYou.length,
      activeIdx,
      nextItem: pickNext(buckets.needsYou, activeIdx),
    };
  }
  if (buckets.toReview.length > 0) {
    const activeIdx = findTriageActiveIndex(buckets.toReview, opts);
    return {
      mode: 'review',
      total: buckets.toReview.length,
      activeIdx,
      nextItem: pickNext(buckets.toReview, activeIdx),
    };
  }
  return { mode: 'calm', total: 0, activeIdx: -1, nextItem: undefined };
}

/** Pick the session to open when switching to a host on the rail: remembered live session first, else most recently updated host session. */
export function pickHostDefaultSession(
  list: readonly SessionInfo[] | undefined,
  rememberedSessionId?: string | null,
): SessionInfo | null {
  const hostSessions = (list ?? []).filter(isHostSession);
  if (hostSessions.length === 0) return null;
  if (rememberedSessionId) {
    const hit = hostSessions.find((s) => s.id === rememberedSessionId);
    if (hit) return hit;
  }
  let best = hostSessions[0];
  for (let i = 1; i < hostSessions.length; i++) {
    if (hostSessions[i].updatedAt > best.updatedAt) best = hostSessions[i];
  }
  return best;
}
