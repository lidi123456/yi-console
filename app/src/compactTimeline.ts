import { agentCaps, type AgentInfo, type HubEvent, type ToolKind } from './types.ts';

export type CompactEvent = Extract<HubEvent, { kind: 'compact' }>;

export type CompactItem = {
  k: 'compact';
  key: string;
  seq?: number;
  ev: CompactEvent;
};

export interface CompactTracker {
  readonly active: CompactItem | null;
  onCompact: (key: string, ev: CompactEvent) => CompactItem | null;
  onTurnEnd: (stopReason?: string | null) => void;
  close: () => void;
}

/**
 * Tracks at most one in-flight compaction row within the current turn/process boundary.
 * Interrupted turns, daemon restarts, process exits, or account/handoff boundaries close
 * any unfinished `start` row so it neither resurrects as spinning later nor gets overwritten
 * by a subsequent turn's compaction result.
 */
export function createCompactTracker(allowPostTurnCompact = false): CompactTracker {
  let active: CompactItem | null = null;
  return {
    get active() {
      return active;
    },
    onCompact(key, ev) {
      if (ev.phase === 'start') {
        if (active) return null;
        const item: CompactItem = { k: 'compact', key, seq: ev.seq, ev };
        active = item;
        return item;
      }
      if (active) {
        // If the tool didn't report a duration (Codex), use the time between start and end.
        active.ev = ev.durationMs == null ? { ...ev, durationMs: ev.ts - active.ev.ts } : ev;
        active = null;
        return null;
      }
      return { k: 'compact', key, seq: ev.seq, ev };
    },
    onTurnEnd(stopReason) {
      // Kiro starts compaction right after its /compact turn returns end_turn while idle;
      // cancelling a queued follow-up prompt meanwhile must not close that background compaction,
      // whereas a completed/failed subsequent turn closes an orphaned one.
      if (!allowPostTurnCompact || stopReason !== 'cancelled') {
        active = null;
      }
    },
    close() {
      active = null;
    },
  };
}

export function isCompactLive(
  itemKey: string,
  activeCompactKey: string | null,
  toolOrAllowIdle?: ToolKind | string | boolean,
  status?: string,
  agents?: readonly AgentInfo[],
): boolean {
  const allowIdleActive =
    typeof toolOrAllowIdle === 'boolean'
      ? toolOrAllowIdle
      : Boolean(toolOrAllowIdle && agentCaps(toolOrAllowIdle, agents).compact.allowIdleActive);
  return Boolean(activeCompactKey && itemKey === activeCompactKey && (status === 'running' || (allowIdleActive && status === 'idle')));
}

export function isCompactingAtTail(
  blocks: readonly { k: string; key: string }[],
  activeCompactKey: string | null,
): boolean {
  if (!activeCompactKey) return false;
  for (let i = blocks.length - 1; i >= 0; i--) {
    const b = blocks[i];
    if (b.k === 'compact') return b.key === activeCompactKey;
    if (b.k === 'user') continue;
    return false;
  }
  return false;
}
