// Pure helpers for Bot notification classification, foreground visibility suppression,
// and exact/legacy cross-channel deduplication across multi-host daemons.

import { isChatBackedAttention } from './botAttention.ts';

export interface BotNotifyEventLike {
  type?: string;
  id?: string | null;
  attentionId?: string | null;
  botId?: string | null;
  botName?: string | null;
  taskId?: string | null;
  sessionId?: string | null;
  source?: string | null;
  title?: string | null;
  summary?: string | null;
  body?: string | null;
  text?: string | null;
}

export interface SessionViewLike {
  kind: string;
  hostId?: string;
  sessionId?: string;
}

export interface BotNotifyDeduper {
  /** Return `true` if this event should produce a toast/desktop alert, or `false` if deduplicated. */
  shouldNotify(hostId: string, ev: BotNotifyEventLike): boolean;
  /** Drop all dedup state for a disconnected or removed host. */
  clearHost(hostId: string): void;
  /** Drop all dedup state across every host (e.g. after a transport reconnect). */
  clearAll(): void;
}

interface NormalizedSnippet {
  text: string;
  truncated: boolean;
}

interface LegacyInteractionEntry {
  channel: 'interaction' | 'notify';
  hostId: string;
  botId: string;
  normTitle: string;
  matchedPrefix: boolean;
  summary: NormalizedSnippet;
  combined: NormalizedSnippet;
  at: number;
}

interface LegacyAttentionEntry {
  channel: 'attention' | 'notify';
  hostId: string;
  botId: string;
  text: NormalizedSnippet;
  at: number;
}

const DEFAULT_WINDOW_MS = 3_000;
const DEFAULT_MAX_ENTRIES = 128;

function trimOrEmpty(val: unknown): string {
  return typeof val === 'string' ? val.trim() : '';
}

function normalizeText(raw: string): string {
  return raw.replace(/\s+/g, ' ').trim();
}

function normalizeSnippet(raw: unknown): NormalizedSnippet {
  const s = typeof raw === 'string' ? raw.trim() : '';
  const truncated = s.endsWith('…');
  const base = truncated ? s.slice(0, -1) : s;
  return { text: normalizeText(base), truncated };
}

/**
 * Match two normalized snippets while accounting for Rust `truncate(s, max)` appending `'…'` at
 * different limits across channels (240 chars on `bots.interaction.summary`, 300 chars on
 * `bots.notify.body`, 500 chars on `bots.attention.text`).
 * Non-truncated strings require exact equality so distinct short alerts (e.g. "Step 1" vs
 * "Step 10") never collide.
 */
function snippetsMatch(a: NormalizedSnippet, b: NormalizedSnippet): boolean {
  if (a.text === b.text) return true;
  if (a.truncated && a.text.length > 0 && b.text.startsWith(a.text)) return true;
  if (b.truncated && b.text.length > 0 && a.text.startsWith(b.text)) return true;
  return false;
}

function stripInteractionBody(
  rawTitle: string,
  rawBody: string,
): { matchedPrefix: boolean; summary: NormalizedSnippet } {
  const candidates = rawTitle && rawTitle !== rawTitle.trim() ? [rawTitle, rawTitle.trim()] : [rawTitle.trim()];
  for (const title of candidates) {
    if (!title) continue;
    const colonSpace = `${title}: `;
    if (rawBody.startsWith(colonSpace)) {
      return { matchedPrefix: true, summary: normalizeSnippet(rawBody.slice(colonSpace.length)) };
    }
    const colon = `${title}:`;
    if (rawBody === colon || rawBody.startsWith(`${colon} `)) {
      return { matchedPrefix: true, summary: normalizeSnippet(rawBody.slice(colon.length)) };
    }
  }
  return { matchedPrefix: false, summary: normalizeSnippet(rawBody) };
}

function stripAttentionBody(
  rawTitle: string,
  rawBody: string,
): { matchedPrefix: boolean; text: NormalizedSnippet } {
  const candidates = rawTitle && rawTitle !== rawTitle.trim() ? [rawTitle, rawTitle.trim()] : [rawTitle.trim()];
  for (const title of candidates) {
    if (!title) continue;
    const lf = `${title}\n`;
    if (rawBody.startsWith(lf)) {
      return { matchedPrefix: true, text: normalizeSnippet(rawBody.slice(lf.length)) };
    }
    const crlf = `${title}\r\n`;
    if (rawBody.startsWith(crlf)) {
      return { matchedPrefix: true, text: normalizeSnippet(rawBody.slice(crlf.length)) };
    }
  }
  return { matchedPrefix: false, text: normalizeSnippet(rawBody) };
}

function legacyInteractionMatches(
  interEntry: LegacyInteractionEntry,
  notifyEntry: LegacyInteractionEntry,
): boolean {
  if (interEntry.hostId !== notifyEntry.hostId || interEntry.botId !== notifyEntry.botId) {
    return false;
  }
  if (interEntry.normTitle !== notifyEntry.normTitle) {
    return false;
  }
  if (notifyEntry.matchedPrefix && snippetsMatch(interEntry.summary, notifyEntry.summary)) {
    return true;
  }
  // Covers ultra-long titles (>= 299 chars) where `bots.notify.body` truncated before `": "`.
  return snippetsMatch(interEntry.combined, notifyEntry.combined);
}

/**
 * Whether a `bots.notify` or `bots.attention` event is chat-backed (`notify_human` without a
 * `taskId`) so viewing the Bot's foreground chat suppresses redundant toasts and opens Bot chat.
 * For `bots.notify`, strictly require `source === 'notify' && !taskId` so legacy daemon
 * `bots.notify` alerts (which omit `source` for failed tasks and system errors) are never
 * silently suppressed while viewing Bot chat.
 */
export function isChatBackedBotEvent(
  ev: Pick<BotNotifyEventLike, 'type' | 'source' | 'taskId'>,
): boolean {
  if (ev.type === 'bots.notify') {
    return ev.source === 'notify' && !ev.taskId;
  }
  if (ev.type === 'bots.attention') {
    return isChatBackedAttention({ taskId: ev.taskId, source: ev.source });
  }
  return false;
}

/**
 * Whether the user is actively viewing the target Bot or Task session in the foreground and
 * unobstructed, so an in-App toast for this event would be redundant.
 * Never returns `true` when `foreground` is `false` (minimized / unfocused window), so desktop
 * system notifications still fire when away.
 */
export function isViewingInteractionTarget(params: {
  view: SessionViewLike;
  hostId: string;
  botSessionId?: string | null;
  taskSessionId?: string | null;
  foreground: boolean;
  obstructed?: boolean;
}): boolean {
  if (!params.foreground || params.obstructed) return false;
  if (params.view.kind !== 'session' || params.view.hostId !== params.hostId) return false;
  const sid = params.view.sessionId;
  if (!sid) return false;
  return (!!params.botSessionId && sid === params.botSessionId) ||
    (!!params.taskSessionId && sid === params.taskSessionId);
}

/**
 * Create a bounded, per-host deduplicator for `bots.interaction`, `bots.notify`, and
 * `bots.attention` events:
 * - New daemons carrying `attentionId`: strictly exact ID dedup (never enters fuzzy tables, so
 *   rapid identical `notify_human` calls with distinct IDs are always delivered).
 * - `bots.interaction` (always carries `id`): exact ID dedup plus a 3s legacy cross-channel table
 *   (tagged by channel origin and consumed on match) to catch paired legacy `bots.notify` in
 *   either arrival order without suppressing distinct interactions sharing a title.
 * - Legacy daemons omitting `attentionId` and `source`: strips `"{title}: "` (interaction pair)
 *   and `"{title}\n"` (attention pair) and matches bidirectionally across truncation boundaries.
 */
export function createBotNotifyDeduper(opts?: {
  windowMs?: number;
  maxEntries?: number;
  now?: () => number;
}): BotNotifyDeduper {
  const windowMs = opts?.windowMs ?? DEFAULT_WINDOW_MS;
  const maxEntries = Math.max(1, opts?.maxEntries ?? DEFAULT_MAX_ENTRIES);
  const now = opts?.now ?? (() => Date.now());

  const seenExact = new Map<string, number>();
  const legacyInter: LegacyInteractionEntry[] = [];
  const legacyAttn: LegacyAttentionEntry[] = [];

  const evict = (ts: number) => {
    for (const [k, at] of seenExact) {
      if (ts - at > windowMs) seenExact.delete(k);
    }
    while (seenExact.size > maxEntries) {
      const first = seenExact.keys().next().value;
      if (first === undefined) break;
      seenExact.delete(first);
    }
    let writeIdx = 0;
    for (let i = 0; i < legacyInter.length; i++) {
      if (ts - legacyInter[i].at <= windowMs) {
        legacyInter[writeIdx++] = legacyInter[i];
      }
    }
    legacyInter.length = writeIdx;
    if (legacyInter.length > maxEntries) {
      legacyInter.splice(0, legacyInter.length - maxEntries);
    }

    writeIdx = 0;
    for (let i = 0; i < legacyAttn.length; i++) {
      if (ts - legacyAttn[i].at <= windowMs) {
        legacyAttn[writeIdx++] = legacyAttn[i];
      }
    }
    legacyAttn.length = writeIdx;
    if (legacyAttn.length > maxEntries) {
      legacyAttn.splice(0, legacyAttn.length - maxEntries);
    }
  };

  const pushBounded = <T>(arr: T[], item: T) => {
    arr.push(item);
    if (arr.length > maxEntries) {
      arr.splice(0, arr.length - maxEntries);
    }
  };

  const checkExact = (key: string, ts: number): boolean => {
    const prev = seenExact.get(key);
    if (prev !== undefined && ts - prev <= windowMs) {
      return false;
    }
    seenExact.set(key, ts);
    if (seenExact.size > maxEntries) {
      const first = seenExact.keys().next().value;
      if (first !== undefined) seenExact.delete(first);
    }
    return true;
  };

  return {
    shouldNotify(hostId: string, ev: BotNotifyEventLike): boolean {
      const ts = now();
      evict(ts);

      const type = ev.type;
      const botId = trimOrEmpty(ev.botId);

      // 1. Interaction events (both new and legacy daemons include `ev.id`).
      if (type === 'bots.interaction') {
        const id = trimOrEmpty(ev.id);
        if (id && !checkExact(`inter:${hostId}:${id}`, ts)) {
          return false;
        }
        const rawTitle = typeof ev.title === 'string' ? ev.title : '';
        const rawSummary = typeof ev.summary === 'string' ? ev.summary : '';
        const candidate: LegacyInteractionEntry = {
          channel: 'interaction',
          hostId,
          botId,
          normTitle: normalizeText(rawTitle),
          matchedPrefix: true,
          summary: normalizeSnippet(rawSummary),
          combined: normalizeSnippet(rawTitle ? `${rawTitle}: ${rawSummary}` : rawSummary),
          at: ts,
        };
        // Reverse-order legacy pair: suppress if the paired legacy `bots.notify` already popped.
        const revIdx = legacyInter.findIndex(
          (entry) => entry.channel === 'notify' && legacyInteractionMatches(candidate, entry),
        );
        if (revIdx !== -1) {
          legacyInter.splice(revIdx, 1);
          return false;
        }
        // Record for forward-order legacy `bots.notify` arriving immediately after.
        if (candidate.normTitle || candidate.summary.text) {
          pushBounded(legacyInter, candidate);
        }
        return true;
      }

      // 2. New daemon `bots.notify` / `bots.attention` carrying `attentionId`: exact ID dedup ONLY.
      if (type === 'bots.notify' || type === 'bots.attention') {
        const attentionId = trimOrEmpty(ev.attentionId);
        if (attentionId) {
          return checkExact(`attn:${hostId}:${attentionId}`, ts);
        }
      }

      // 3. Legacy daemon `bots.notify` (no `attentionId` and no `source`).
      if (type === 'bots.notify') {
        if (trimOrEmpty(ev.source)) {
          // Newer event without attentionId (defensive): never run legacy fuzzy suppression.
          return true;
        }
        const rawTitle = typeof ev.title === 'string' ? ev.title : '';
        const rawBody = typeof ev.body === 'string' ? ev.body : '';
        const normTitle = normalizeText(rawTitle);
        const strippedInter = stripInteractionBody(rawTitle, rawBody);
        const notifyAsInter: LegacyInteractionEntry = {
          channel: 'notify',
          hostId,
          botId,
          normTitle,
          matchedPrefix: strippedInter.matchedPrefix,
          summary: strippedInter.summary,
          combined: normalizeSnippet(rawBody),
          at: ts,
        };

        // Forward-order Pair A (`bots.interaction` arrived first, legacy `bots.notify` second).
        const interIdx = legacyInter.findIndex(
          (entry) => entry.channel === 'interaction' && legacyInteractionMatches(entry, notifyAsInter),
        );
        if (interIdx !== -1) {
          legacyInter.splice(interIdx, 1);
          return false;
        }

        // Forward-order Pair B (`bots.attention` arrived first, legacy `bots.notify` second).
        const strippedAttn = stripAttentionBody(rawTitle, rawBody);
        if (strippedAttn.matchedPrefix) {
          const attnIdx = legacyAttn.findIndex(
            (entry) =>
              entry.channel === 'attention' &&
              entry.hostId === hostId &&
              entry.botId === botId &&
              snippetsMatch(entry.text, strippedAttn.text),
          );
          if (attnIdx !== -1) {
            legacyAttn.splice(attnIdx, 1);
            return false;
          }
        }

        // Allow this first arrival and record it to catch reverse-order legacy duplicates.
        if (strippedInter.matchedPrefix || (normTitle && notifyAsInter.combined.truncated)) {
          pushBounded(legacyInter, notifyAsInter);
        }
        if (strippedAttn.matchedPrefix && strippedAttn.text.text) {
          pushBounded(legacyAttn, {
            channel: 'notify',
            hostId,
            botId,
            text: strippedAttn.text,
            at: ts,
          });
        }
        return true;
      }

      // 4. Legacy daemon `bots.attention` (no `attentionId`).
      if (type === 'bots.attention') {
        const snippet = normalizeSnippet(ev.text);
        // Reverse-order Pair B (legacy `bots.notify` arrived first, `bots.attention` second).
        const revIdx = legacyAttn.findIndex(
          (entry) =>
            entry.channel === 'notify' &&
            entry.hostId === hostId &&
            entry.botId === botId &&
            snippetsMatch(entry.text, snippet),
        );
        if (revIdx !== -1) {
          legacyAttn.splice(revIdx, 1);
          return false;
        }
        if (snippet.text) {
          pushBounded(legacyAttn, {
            channel: 'attention',
            hostId,
            botId,
            text: snippet,
            at: ts,
          });
        }
        return true;
      }

      return true;
    },

    clearHost(hostId: string) {
      const interPrefix = `inter:${hostId}:`;
      const attnPrefix = `attn:${hostId}:`;
      for (const k of [...seenExact.keys()]) {
        if (k.startsWith(interPrefix) || k.startsWith(attnPrefix)) {
          seenExact.delete(k);
        }
      }
      for (let i = legacyInter.length - 1; i >= 0; i--) {
        if (legacyInter[i].hostId === hostId) legacyInter.splice(i, 1);
      }
      for (let i = legacyAttn.length - 1; i >= 0; i--) {
        if (legacyAttn[i].hostId === hostId) legacyAttn.splice(i, 1);
      }
    },

    clearAll() {
      seenExact.clear();
      legacyInter.length = 0;
      legacyAttn.length = 0;
    },
  };
}
