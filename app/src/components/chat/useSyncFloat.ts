import { useEffect, useRef, useState } from 'react';
import type { ChatSyncPhase, ChatSyncState } from '../../sessionStream';

export const PAGE = 300;
export const STICK_BOTTOM_GAP_PX = 80;
const SYNC_LEAVE_MS = 160;
const NONE_SYNC_STATE: ChatSyncState = { phase: 'none', delayMs: 0 };

export interface SyncFloatView {
  phase: Exclude<ChatSyncPhase, 'none'>;
  leaving: boolean;
  error?: string;
  hasVisibleContent: boolean;
}

interface SyncFloatSnapshot {
  key: string | null;
  phase: Exclude<ChatSyncPhase, 'none'>;
  error?: string;
  hasVisibleContent: boolean;
}

export function useSyncFloatPresence(
  shown: ChatSyncState,
  resetKey: string | null,
  hasVisibleContent: boolean,
): SyncFloatView | null {
  const [exiting, setExiting] = useState<SyncFloatSnapshot | null>(null);
  const lastActiveRef = useRef<SyncFloatSnapshot | null>(null);
  // Only re-run effect on content changes while actively visible so fade-out timers never restart mid-leave.
  const activeHasContent = shown.phase !== 'none' ? hasVisibleContent : null;

  useEffect(() => {
    if (shown.phase !== 'none') {
      lastActiveRef.current = {
        key: resetKey,
        phase: shown.phase,
        error: shown.error,
        hasVisibleContent: activeHasContent ?? false,
      };
      setExiting(null);
      return;
    }
    const prev = lastActiveRef.current;
    if (prev && prev.key === resetKey) {
      setExiting(prev);
      const timer = window.setTimeout(() => {
        if (lastActiveRef.current === prev) lastActiveRef.current = null;
        setExiting((cur) => (cur === prev ? null : cur));
      }, SYNC_LEAVE_MS);
      return () => window.clearTimeout(timer);
    }
    if (prev && prev.key !== resetKey) {
      lastActiveRef.current = null;
    }
    setExiting(null);
  }, [shown.phase, shown.error, resetKey, activeHasContent]);

  if (shown.phase !== 'none') {
    return { phase: shown.phase, leaving: false, error: shown.error, hasVisibleContent };
  }
  const activeBeforeLeave = lastActiveRef.current;
  if (activeBeforeLeave && activeBeforeLeave.key === resetKey) {
    return {
      phase: activeBeforeLeave.phase,
      leaving: true,
      error: activeBeforeLeave.error,
      hasVisibleContent: activeBeforeLeave.hasVisibleContent,
    };
  }
  if (exiting && exiting.key === resetKey) {
    return {
      phase: exiting.phase,
      leaving: true,
      error: exiting.error,
      hasVisibleContent: exiting.hasVisibleContent,
    };
  }
  return null;
}

export function useDelayedSyncState(raw: ChatSyncState, resetKey: string | null): ChatSyncState {
  const [shown, setShown] = useState<{ key: string | null; state: ChatSyncState }>(() => ({
    key: resetKey,
    state: raw.delayMs === 0 ? raw : NONE_SYNC_STATE,
  }));
  const activeSinceRef = useRef<{ key: string | null; at: number } | null>(null);
  const shownForKey = shown.key === resetKey ? shown.state : NONE_SYNC_STATE;
  const shownPhaseRef = useRef<ChatSyncPhase>(shownForKey.phase);
  shownPhaseRef.current = shownForKey.phase;

  useEffect(() => {
    if (raw.phase === 'none') {
      activeSinceRef.current = null;
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === 'none' ? prev : { key: resetKey, state: NONE_SYNC_STATE },
      );
      return;
    }
    if (raw.delayMs === 0 || raw.phase === 'error') {
      activeSinceRef.current = null;
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
      return;
    }
    const now = Date.now();
    if (!activeSinceRef.current || activeSinceRef.current.key !== resetKey) {
      activeSinceRef.current = { key: resetKey, at: now };
    }
    // Keep feedback continuous when handing off between `connecting`, `syncing`, and `error` (e.g. clicking Retry).
    if (
      shownPhaseRef.current === 'connecting' ||
      shownPhaseRef.current === 'syncing' ||
      shownPhaseRef.current === 'error'
    ) {
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
      return;
    }
    const elapsed = now - activeSinceRef.current.at;
    const remaining = Math.max(0, raw.delayMs - elapsed);
    if (remaining === 0) {
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
      return;
    }
    const timer = window.setTimeout(() => {
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
    }, remaining);
    return () => window.clearTimeout(timer);
  }, [raw.phase, raw.delayMs, raw.error, resetKey]);

  if (raw.phase === 'none') return NONE_SYNC_STATE;
  if (raw.delayMs === 0) return raw;
  if (shownForKey.phase === 'error' || shownForKey.phase === 'connecting' || shownForKey.phase === 'syncing') {
    return raw;
  }
  return shownForKey;
}
