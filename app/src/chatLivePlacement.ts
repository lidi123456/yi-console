import type { LiveSegmentMeta } from './sessionStream.ts';

/** Zero-width characters: models occasionally emit a long run of them; invisible, so they don't count as "a reply has arrived" */
const INVISIBLE = /[\u200b-\u200d\u2060\ufeff]/g;

export interface SeqAwareItem {
  k: string;
  seq?: number;
  ev?: object;
  hit?: object;
  last?: object;
}

function objSeq(v: unknown): number | undefined {
  if (v && typeof v === 'object' && 'seq' in v) {
    const s = (v as { seq?: unknown }).seq;
    if (typeof s === 'number' && s > 0) return s;
  }
  return undefined;
}

export function itemSeq(it: SeqAwareItem): number | undefined {
  if (typeof it.seq === 'number' && it.seq > 0) return it.seq;
  return objSeq(it.ev) ?? objSeq(it.hit) ?? objSeq(it.last);
}

/**
 * Resolve an anchored live segment's timestamp strictly in daemon server-clock ms
 * (matching persisted `Item.ts` used by `ActGroup` and `BotProcessFold` duration math).
 * Never calls `serverTsToLocal` here: mixing local and server clock domains skews durations.
 */
export function resolveAnchoredServerTs(
  meta: LiveSegmentMeta | undefined,
  clockOffsetMs: number | undefined,
): number | undefined {
  if (!meta || !Number.isFinite(meta.startedAt) || meta.startedAt <= 0) return undefined;
  if (meta.startedAtServer) return meta.startedAt;
  if (clockOffsetMs !== undefined && Number.isFinite(clockOffsetMs)) {
    return Math.round(meta.startedAt + clockOffsetMs);
  }
  return undefined;
}

export interface AnchoredLiveSegment {
  kind: 'thinking' | 'text';
  id: string;
  key: string;
  text: string;
  afterSeq: number;
  ts?: number;
  startedAt: number;
  truncated: boolean;
}

export interface LivePartition {
  anchored: AnchoredLiveSegment[];
  tailText: string;
  tailTextTruncated: boolean;
  tailThought: string;
  tailThoughtTruncated: boolean;
  tailThinkingMeta: Map<string, LiveSegmentMeta> | undefined;
  allLiveTextLen: number;
  allLiveThoughtLen: number;
}

export function partitionLiveSegments(params: {
  maxUserSeq: number;
  live: Map<string, string>;
  liveMeta?: Map<string, LiveSegmentMeta>;
  liveThinking?: Map<string, string>;
  liveThinkingMeta?: Map<string, LiveSegmentMeta>;
  clockOffsetMs?: number;
}): LivePartition {
  const { maxUserSeq, live, liveMeta, liveThinking, liveThinkingMeta, clockOffsetMs } = params;
  const anchored: AnchoredLiveSegment[] = [];
  let tailText = '';
  let tailTextTruncated = false;
  let allLiveTextLen = 0;

  for (const [id, raw] of live) {
    const text = raw.replace(INVISIBLE, '');
    allLiveTextLen += text.length;
    const meta = liveMeta?.get(id);
    // Anchor ONLY when a persisted user message exists strictly after `meta.afterSeq`,
    // matching backend seal semantics (never split normal streaming on bgdone/plan/memory).
    if (maxUserSeq > 0 && meta && meta.afterSeq > 0 && meta.afterSeq < maxUserSeq) {
      if (text.trim()) {
        anchored.push({
          kind: 'text',
          id,
          key: `live-text-${id}`,
          text,
          afterSeq: meta.afterSeq,
          ts: resolveAnchoredServerTs(meta, clockOffsetMs),
          startedAt: meta.startedAt,
          truncated: meta.truncated,
        });
      }
    } else {
      tailText += text;
      if (meta?.truncated) tailTextTruncated = true;
    }
  }

  let tailThought = '';
  let tailThoughtTruncated = false;
  let allLiveThoughtLen = 0;
  let tailThinkingMeta: Map<string, LiveSegmentMeta> | undefined;

  if (liveThinking && liveThinking.size > 0) {
    for (const [id, text] of liveThinking) {
      allLiveThoughtLen += text.length;
      const meta = liveThinkingMeta?.get(id);
      if (maxUserSeq > 0 && meta && meta.afterSeq > 0 && meta.afterSeq < maxUserSeq) {
        if (text.trim()) {
          anchored.push({
            kind: 'thinking',
            id,
            key: `live-think-${id}`,
            text,
            afterSeq: meta.afterSeq,
            ts: resolveAnchoredServerTs(meta, clockOffsetMs),
            startedAt: meta.startedAt,
            truncated: meta.truncated,
          });
        }
      } else {
        tailThought += text;
        if (meta?.truncated) tailThoughtTruncated = true;
        if (meta) {
          tailThinkingMeta ??= new Map();
          tailThinkingMeta.set(id, meta);
        }
      }
    }
  }

  if (anchored.length > 1) {
    anchored.sort((a, b) => {
      if (a.afterSeq !== b.afterSeq) return a.afterSeq - b.afterSeq;
      if (a.startedAt !== b.startedAt) return a.startedAt - b.startedAt;
      return (a.kind === 'thinking' ? 0 : 1) - (b.kind === 'thinking' ? 0 : 1);
    });
  }

  return {
    anchored,
    tailText,
    tailTextTruncated,
    tailThought,
    tailThoughtTruncated,
    tailThinkingMeta,
    allLiveTextLen,
    allLiveThoughtLen,
  };
}

export function mergeAnchoredLiveItems<T extends SeqAwareItem>(
  shown: T[],
  anchored: readonly AnchoredLiveSegment[],
  opts: {
    clippedOlder: boolean;
    toItem: (seg: AnchoredLiveSegment) => T;
  },
): T[] {
  // Fast path (99.9% normal streaming): reuse exact `shown` reference so `blocks` memo never recomputes.
  if (anchored.length === 0) return shown;

  let firstShownSeq: number | undefined;
  for (let i = 0; i < shown.length; i++) {
    const s = itemSeq(shown[i]);
    if (s !== undefined) {
      firstShownSeq = s;
      break;
    }
  }

  const eligible =
    opts.clippedOlder && firstShownSeq !== undefined
      ? anchored.filter((seg) => seg.afterSeq >= firstShownSeq!)
      : anchored;
  if (eligible.length === 0) return shown;

  const out: T[] = [];
  let ai = 0;
  for (let i = 0; i < shown.length; i++) {
    const it = shown[i];
    const s = itemSeq(it);
    if (s !== undefined) {
      while (ai < eligible.length && eligible[ai].afterSeq < s) {
        out.push(opts.toItem(eligible[ai++]));
      }
    }
    out.push(it);
  }
  while (ai < eligible.length) {
    out.push(opts.toItem(eligible[ai++]));
  }
  return out;
}
