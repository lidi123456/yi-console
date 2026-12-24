import { useEffect, type MutableRefObject } from 'react';
import { isDiffTab, isPanelNavTab, type OpenFile } from '../../fileTabPredicates';
import { isImeComposing, isPrimaryMod } from '../../keyboard';
import { getState } from '../../store';
import { IS_MAC } from '../EditorCodeNav';
import type { QuickMode } from '../QuickOpen';

export function usePanelShortcuts(opts: {
  visible: boolean;
  hostId: string;
  sessionId: string;
  fileRef: MutableRefObject<OpenFile | null>;
  openTabsRef: MutableRefObject<string[]>;
  mruTabsRef: MutableRefObject<string[]>;
  stepHistoryRef: MutableRefObject<(delta: -1 | 1) => Promise<void>>;
  openFileInternalRef: MutableRefObject<
    (path0: string, diff?: boolean) => Promise<'opened' | 'cancelled' | 'failed'>
  >;
  newUntitledRef: MutableRefObject<() => void>;
  closeTabRef: MutableRefObject<(path: string) => Promise<void>>;
  openQuick: (m: QuickMode) => void;
}) {
  const {
    visible,
    hostId,
    sessionId,
    fileRef,
    openTabsRef,
    mruTabsRef,
    stepHistoryRef,
    openFileInternalRef,
    newUntitledRef,
    closeTabRef,
    openQuick,
  } = opts;

  useEffect(() => {
    if (!visible) return;
    const isNavigableFile = isPanelNavTab;
    const onNavKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || isImeComposing(e) || getState().palette) return;
      const target = e.target instanceof Element ? e.target : document.activeElement;
      if (target?.closest('.xterm, .term, .modal-bg, .ctx-menu')) return;
      if (!IS_MAC && e.altKey && e.shiftKey && !e.ctrlKey && !e.metaKey && (e.key === 'ArrowLeft' || e.key === 'ArrowRight')) {
        if (!isNavigableFile(fileRef.current)) return;
        e.preventDefault();
        e.stopPropagation();
        void stepHistoryRef.current(e.key === 'ArrowLeft' ? -1 : 1);
        return;
      }
      const useCode = e.key === 'Unidentified' || e.key === 'Process' || (e.key.length === 1 && e.key.charCodeAt(0) > 127);
      if (IS_MAC && e.ctrlKey && !e.metaKey && !e.altKey && (e.key === '-' || e.key === '_' || (useCode && e.code === 'Minus'))) {
        if (!isNavigableFile(fileRef.current)) return;
        e.preventDefault();
        e.stopPropagation();
        void stepHistoryRef.current(e.shiftKey ? 1 : -1);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e) || getState().palette) return;
      const target = e.target instanceof Element ? e.target : document.activeElement;
      if (target?.closest('.xterm, .term')) return;
      if (e.ctrlKey && !e.metaKey && !e.altKey && e.key === 'Tab') {
        const list = openTabsRef.current;
        if (list.length >= 2) {
          e.preventDefault();
          const curPath = fileRef.current?.path;
          const mru = mruTabsRef.current.filter((p) => list.includes(p));
          const ordered = [...mru, ...list.filter((p) => !mru.includes(p))];
          const nextPath = e.shiftKey
            ? ordered[ordered.length - 1]
            : ordered.find((p) => p !== curPath) ?? ordered[0];
          if (nextPath) void openFileInternalRef.current(nextPath, isDiffTab(nextPath));
        }
        return;
      }
      if (!isPrimaryMod(e, IS_MAC)) return;
      if (getState().palette || document.querySelector('.modal-bg, .dlg-bg, .palette-scrim')) return;
      const k = e.key.toLowerCase();
      if (e.altKey) {
        if (!e.shiftKey && (k === 'n' || e.code === 'KeyN')) {
          e.preventDefault();
          newUntitledRef.current();
        }
        return;
      }
      const m: QuickMode | null = k === 'p' && !e.shiftKey ? '' : k === 'o' && e.shiftKey ? '@' : k === 'g' && !e.shiftKey ? ':' : null;
      if (m === null || (m !== '' && !fileRef.current)) return;
      e.preventDefault();
      openQuick(m);
    };
    const onGlobalQuick = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string; sessionId?: string; mode?: QuickMode }>).detail;
      if (d?.hostId && d.hostId !== hostId) return;
      if (d?.sessionId && d.sessionId !== sessionId) return;
      openQuick(d?.mode ?? '');
    };
    const onCloseActiveTab = (ev: Event) => {
      if (ev.defaultPrevented) return;
      const curPath = fileRef.current?.path;
      if (!curPath || openTabsRef.current.length === 0) return;
      ev.preventDefault();
      void closeTabRef.current(curPath);
    };
    window.addEventListener('keydown', onNavKey, true);
    window.addEventListener('keydown', onKey);
    window.addEventListener('yi-console:open-quick', onGlobalQuick);
    window.addEventListener('yi-console:close-active-tab', onCloseActiveTab);
    return () => {
      window.removeEventListener('keydown', onNavKey, true);
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('yi-console:open-quick', onGlobalQuick);
      window.removeEventListener('yi-console:close-active-tab', onCloseActiveTab);
    };
  }, [visible, openQuick, hostId, sessionId, fileRef, openTabsRef, mruTabsRef, stepHistoryRef, openFileInternalRef, newUntitledRef, closeTabRef]);
}
