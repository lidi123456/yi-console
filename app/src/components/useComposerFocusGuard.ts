import { useEffect, useRef } from 'react';
import {
  createComposerFocusGuard,
  createImeInsertQueue,
  type ComposerFocusGuard,
  type ImeInsertQueue,
} from '../composerFocus';

/**
 * React hook binding a `ComposerFocusGuard` lifecycle to a textarea ref.
 *
 * Uses a stable delegating wrapper and clears the inner instance on unmount cleanup so React
 * StrictMode double-effects, Fast Refresh, or keep-alive remounts never reuse a disposed guard.
 */
export function useComposerFocusGuard(
  ref: { current: HTMLTextAreaElement | null },
  resetKey?: string,
): ComposerFocusGuard {
  const refHolder = useRef(ref);
  refHolder.current = ref;
  const innerRef = useRef<ComposerFocusGuard | null>(null);
  const ensureInner = () => {
    if (!innerRef.current) {
      innerRef.current = createComposerFocusGuard(() => refHolder.current.current);
    }
    return innerRef.current;
  };
  const proxyRef = useRef<ComposerFocusGuard | null>(null);
  if (!proxyRef.current) {
    proxyRef.current = {
      beginFocusIntent: (opts) => ensureInner().beginFocusIntent(opts),
      armPanelGuardIfFocused: (durationMs) => ensureInner().armPanelGuardIfFocused(durationMs),
      disarm: () => innerRef.current?.disarm(),
      dispose: () => {
        innerRef.current?.dispose();
        innerRef.current = null;
      },
    };
  }
  useEffect(() => {
    innerRef.current?.disarm();
  }, [resetKey]);
  useEffect(() => {
    return () => {
      innerRef.current?.dispose();
      innerRef.current = null;
    };
  }, []);
  return proxyRef.current;
}

/** React hook owning an `ImeInsertQueue` and flushing any stranded fragments on key change or unmount. */
export function useImeInsertQueue(
  onDropPending?: (pendingText: string, prevKey?: string) => void,
  resetKey?: string,
): ImeInsertQueue {
  const queueRef = useRef<ImeInsertQueue | null>(null);
  if (!queueRef.current) {
    queueRef.current = createImeInsertQueue();
  }
  const onDropRef = useRef(onDropPending);
  onDropRef.current = onDropPending;
  useEffect(() => {
    const boundKey = resetKey;
    return () => {
      const leftover = queueRef.current?.reset();
      if (leftover?.text) onDropRef.current?.(leftover.text, boundKey);
    };
  }, [resetKey]);
  return queueRef.current;
}
