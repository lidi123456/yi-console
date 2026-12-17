const MODAL_OR_MENU_SEL = '.modal, .menu, .ctx-menu, .palette, .pop, [role="dialog"], [role="menu"]';
const FILE_PANEL_SEL = '.file-panel';
const DEFAULT_GUARD_MS = 1000;
const DEFAULT_PANEL_GUARD_MS = 2500;
const DEFAULT_WINDOW_RETRY_MS = 80;
const MAX_RECLAIMS_PER_INTENT = 8;

const EDITING_CTRL_KEYS = new Set([
  'a',
  'c',
  'v',
  'x',
  'z',
  'y',
  'shift',
  'control',
  'meta',
  'alt',
  'arrowleft',
  'arrowright',
  'arrowup',
  'arrowdown',
  'backspace',
  'delete',
  'enter',
  'home',
  'end',
]);

function isMobileUa(): boolean {
  return typeof navigator !== 'undefined' && /Android|iPhone|iPad|iPod/i.test(navigator.userAgent);
}

function isMacUa(): boolean {
  return typeof navigator !== 'undefined' && /Macintosh|Mac OS X/i.test(navigator.userAgent);
}

const MAC_OPTION_EDIT_KEYS = new Set([
  'backspace',
  'delete',
  'arrowleft',
  'arrowright',
  'arrowup',
  'arrowdown',
  'home',
  'end',
]);

export interface FocusableTextInput {
  value: string;
  disabled?: boolean;
  isConnected?: boolean;
  selectionStart: number | null;
  selectionEnd: number | null;
  focus: (opts?: { preventScroll?: boolean }) => void;
  blur?: () => void;
  setSelectionRange?: (start: number, end: number) => void;
}

export interface FocusIntentOptions {
  /** Bring the desktop OS window to the foreground (true for external OS drops / file pickers). */
  activateWindow?: boolean;
  /** Expect an async FilePanel open (e.g. Composer openDroppedInPanel) that may load PDF/HTML iframes. */
  expectPanelOpen?: boolean;
  /** Pointer coordinates of the drop event, used to distinguish real pointer moves into FilePanel. */
  dropPoint?: { x: number; y: number };
  /** Override base focus guard window duration in ms. */
  guardMs?: number;
  /** Delay before a single retry of OS window activation if document still lacks focus. */
  windowRetryMs?: number;
}

export interface FocusIntent {
  /** True while this intent is still valid and the user has not explicitly moved focus elsewhere. */
  isActive: () => boolean;
  /** Extend/re-arm protection for an asynchronous FilePanel open / iframe load triggered by this drop. */
  armPanelGuard: (durationMs?: number) => void;
  /** Focus the input if this intent is still active. Returns true when focus was applied. */
  restoreFocus: (opts?: { moveCaretToEnd?: boolean }) => boolean;
}

export interface ComposerFocusGuard {
  beginFocusIntent: (opts?: FocusIntentOptions) => FocusIntent;
  /** Re-arm FilePanel focus protection when the input currently holds active window focus (e.g. older concurrent upload finishing after a newer drop). */
  armPanelGuardIfFocused: (durationMs?: number) => boolean;
  disarm: () => void;
  dispose: () => void;
}

export interface FocusGuardDeps {
  win?: Pick<Window, 'addEventListener' | 'removeEventListener' | 'focus' | 'setTimeout' | 'clearTimeout'> & {
    requestAnimationFrame?: (cb: FrameRequestCallback) => number;
    cancelAnimationFrame?: (id: number) => void;
  };
  doc?: Pick<Document, 'activeElement' | 'hasFocus'>;
  now?: () => number;
  activateWindow?: () => Promise<void>;
}

/**
 * Bring the Yi Console window to the foreground and hand keyboard focus to its main WebView.
 *
 * On Tauri desktop, invokes the native `focus_main_window` command (handling Windows foreground
 * lock fallback + WebView2 `MoveFocus`, and macOS app/window activation), falling back to Tauri's
 * window API when running against an older shell binary.
 */
export async function focusDesktopWindow(deps?: {
  invoke?: (cmd: string) => Promise<unknown>;
  fallbackFocus?: () => Promise<void>;
}): Promise<void> {
  if (typeof window === 'undefined' || isMobileUa()) return;
  if ('__TAURI_INTERNALS__' in window) {
    try {
      const invokeFn = deps?.invoke ?? (await import('@tauri-apps/api/core')).invoke;
      await invokeFn('focus_main_window');
      return;
    } catch {
      try {
        if (deps?.fallbackFocus) {
          await deps.fallbackFocus();
          return;
        }
        const w = (await import('@tauri-apps/api/window')).getCurrentWindow();
        if (await w.isMinimized().catch(() => false)) await w.unminimize();
        await w.show();
        await w.setFocus();
      } catch {
        window.focus();
      }
      return;
    }
  }
  window.focus();
}

/** Compute the updated text and caret position when inserting a fragment at a selection range. */
export function computeCaretInsertion(
  cur: string,
  fragment: string,
  selStart: number | null,
  selEnd: number | null,
  opts?: { padSpace?: boolean },
): { nextText: string; caret: number } {
  const a = selStart == null ? cur.length : Math.max(0, Math.min(selStart, cur.length));
  const b = selEnd == null ? a : Math.max(a, Math.min(selEnd, cur.length));
  const pre = cur.slice(0, a);
  const padSpace = opts?.padSpace !== false;
  const ins = (padSpace && pre && !/\s$/.test(pre) ? ' ' : '') + fragment;
  return {
    nextText: pre + ins + cur.slice(b),
    caret: a + ins.length,
  };
}

function isUsableInput(el: FocusableTextInput | null): el is FocusableTextInput {
  return !!el && el.isConnected !== false && !el.disabled;
}

function focusElement(el: FocusableTextInput | null, opts?: { moveCaretToEnd?: boolean }): boolean {
  if (!isUsableInput(el)) return false;
  try {
    el.focus({ preventScroll: true });
  } catch {
    el.focus();
  }
  if (opts?.moveCaretToEnd && el.setSelectionRange) {
    const end = el.value.length;
    el.setSelectionRange(end, end);
  }
  return true;
}

function sameNode(a: unknown, b: unknown): boolean {
  return a === b;
}

function matchesClosest(node: unknown, selector: string): boolean {
  if (!node || typeof node !== 'object') return false;
  const closest = (node as { closest?: (sel: string) => Element | null }).closest;
  if (typeof closest !== 'function') return false;
  try {
    return Boolean(closest.call(node, selector));
  } catch {
    return false;
  }
}

function isPanelIframe(node: unknown): boolean {
  if (!node || typeof node !== 'object') return false;
  const tag = String((node as { tagName?: string }).tagName ?? '').toUpperCase();
  return tag === 'IFRAME' && matchesClosest(node, FILE_PANEL_SEL);
}

function isIntentionalShortcut(e: KeyboardEvent, inProtectedInput: boolean): boolean {
  if (e.isComposing || e.keyCode === 229) return false;
  const key = e.key || '';
  const lower = key.toLowerCase();
  // European AltGraph keyboards report either AltGraph modifier state or Ctrl+Alt without Meta
  const isAltGraph =
    (typeof e.getModifierState === 'function' && e.getModifierState('AltGraph')) ||
    (e.ctrlKey && e.altKey && !e.metaKey);
  if (inProtectedInput && isAltGraph) return false;
  if (key === 'Tab') {
    // Shift+Tab cycles permission mode and defaultPrevented Tab applies / or @ popup completions
    if (inProtectedInput && (e.shiftKey || e.defaultPrevented)) return false;
    return true;
  }
  if (key === 'Escape') {
    // defaultPrevented Escape inside the composer dismisses its / or @ popup or interrupts the turn
    if (inProtectedInput && e.defaultPrevented) return false;
    return true;
  }
  if (e.altKey) {
    if (inProtectedInput && isMacUa() && !e.ctrlKey && !e.metaKey) {
      if (MAC_OPTION_EDIT_KEYS.has(lower) || key.length === 1) return false;
    }
    return true;
  }
  if (e.ctrlKey || e.metaKey) {
    return !EDITING_CTRL_KEYS.has(lower);
  }
  return false;
}

/**
 * Coordinates focus recovery after file drops and file-picker selections:
 * - Immediately focuses the input and activates the desktop OS window (with one bounded retry if
 *   Windows OLE drag-drop is still unwinding).
 * - Protects focus against asynchronous FilePanel mounts and PDF/HTML iframe focus theft while
 *   immediately yielding to any explicit user click, pointer interaction in FilePanel, keyboard
 *   navigation, modal/menu open, or OS window switch.
 * - Distinguishes guard TTL expiry (listeners cleaned up while user still holds focus in the input,
 *   so a slow remote upload can still arm the panel guard when it finishes) from explicit user yield.
 */
export function createComposerFocusGuard(
  getEl: () => FocusableTextInput | null,
  deps?: FocusGuardDeps,
): ComposerFocusGuard {
  const win = deps?.win ?? (typeof window !== 'undefined' ? window : undefined);
  const doc = deps?.doc ?? (typeof document !== 'undefined' ? document : undefined);
  const now = deps?.now ?? (() => Date.now());
  const activate = deps?.activateWindow ?? (() => focusDesktopWindow());

  let gen = 0;
  let guardActive = false;
  let userYielded = true;
  let disposed = false;
  let panelGuardActive = false;
  let guardUntil = 0;
  let reclaimCount = 0;
  let pointerInFilePanel = false;
  let lastPointerPos: { x: number; y: number } | null = null;
  let listenersAttached = false;
  let expiryTimer: number | null = null;
  let retryTimer: number | null = null;
  let iframeReclaimTimer: number | null = null;
  let iframeFollowupTimer: number | null = null;
  let reclaimRaf: number | null = null;

  const scheduleFrame = (fn: () => void) => {
    if (!win) return;
    if (reclaimRaf !== null && win.cancelAnimationFrame) {
      win.cancelAnimationFrame(reclaimRaf);
      reclaimRaf = null;
    }
    if (win.requestAnimationFrame) {
      reclaimRaf = win.requestAnimationFrame(() => {
        reclaimRaf = null;
        fn();
      });
    } else {
      fn();
    }
  };

  const clearTimers = () => {
    if (!win) return;
    if (expiryTimer !== null) {
      win.clearTimeout(expiryTimer);
      expiryTimer = null;
    }
    if (retryTimer !== null) {
      win.clearTimeout(retryTimer);
      retryTimer = null;
    }
    if (iframeReclaimTimer !== null) {
      win.clearTimeout(iframeReclaimTimer);
      iframeReclaimTimer = null;
    }
    if (iframeFollowupTimer !== null) {
      win.clearTimeout(iframeFollowupTimer);
      iframeFollowupTimer = null;
    }
    if (reclaimRaf !== null && win.cancelAnimationFrame) {
      win.cancelAnimationFrame(reclaimRaf);
      reclaimRaf = null;
    }
  };

  const detachListeners = () => {
    if (!win || !listenersAttached) return;
    listenersAttached = false;
    win.removeEventListener('pointerdown', onPointerDown, true);
    win.removeEventListener('pointermove', onPointerMove, true);
    win.removeEventListener('pointerover', onPointerMove, true);
    win.removeEventListener('keydown', onKeyDown, false);
    win.removeEventListener('focusin', onFocusIn, true);
    win.removeEventListener('focus', onWindowFocus);
    win.removeEventListener('blur', onWindowBlur);
  };

  /** Stop active focus-reclaim listening without marking that the user explicitly moved focus away. */
  const expireGuardWindow = () => {
    guardActive = false;
    panelGuardActive = false;
    pointerInFilePanel = false;
    clearTimers();
    detachListeners();
  };

  /** Explicitly yield control (user interacted elsewhere or guard was reset). */
  const disarm = () => {
    userYielded = true;
    lastPointerPos = null;
    expireGuardWindow();
  };

  const refreshExpiryTimer = () => {
    if (!win || !guardActive) return;
    if (expiryTimer !== null) {
      win.clearTimeout(expiryTimer);
      expiryTimer = null;
    }
    const remaining = Math.max(0, guardUntil - now());
    expiryTimer = win.setTimeout(() => {
      expiryTimer = null;
      if (guardActive && now() >= guardUntil) expireGuardWindow();
    }, remaining + 16);
  };

  const reclaimNow = (myGen: number, fromIframe = false) => {
    if (disposed || !guardActive || userYielded || myGen !== gen) return;
    if (now() > guardUntil) {
      expireGuardWindow();
      return;
    }
    if (reclaimCount >= MAX_RECLAIMS_PER_INTENT) {
      expireGuardWindow();
      return;
    }
    const el = getEl();
    if (!isUsableInput(el)) {
      disarm();
      return;
    }
    reclaimCount += 1;
    if (fromIframe) {
      try {
        win?.focus();
      } catch {
        // Ignore browser focus restrictions
      }
      // If Blink left activeElement pointing at `el` while keyboard focus lives in a child iframe,
      // blur `el` first so the subsequent `focus()` forces Blink's FocusController back to the main frame.
      if (doc && sameNode(doc.activeElement, el)) {
        el.blur?.();
      }
    }
    focusElement(el);
  };

  const scheduleReclaim = (myGen: number, fromIframe = false) => {
    if (disposed || !guardActive || userYielded || myGen !== gen) return;
    if (fromIframe) {
      // Defer past the synchronous blur stack so Blink finishes SetFocusedFrame(child) before we reclaim
      // focus back to the main frame; calling el.focus() re-entrantly inside blur can leave keyboard input
      // stranded in the iframe even though parent document.activeElement reports the textarea.
      if (win) {
        if (iframeReclaimTimer !== null) win.clearTimeout(iframeReclaimTimer);
        iframeReclaimTimer = win.setTimeout(() => {
          iframeReclaimTimer = null;
          reclaimNow(myGen, true);
        }, 0);
        if (iframeFollowupTimer !== null) win.clearTimeout(iframeFollowupTimer);
        iframeFollowupTimer = win.setTimeout(() => {
          iframeFollowupTimer = null;
          if (disposed || !guardActive || userYielded || myGen !== gen || pointerInFilePanel) return;
          if (doc && isPanelIframe(doc.activeElement)) {
            reclaimNow(myGen, true);
          }
        }, 80);
      } else {
        reclaimNow(myGen, true);
      }
      return;
    }
    scheduleFrame(() => reclaimNow(myGen, false));
  };

  const onPointerDown = (e: Event) => {
    if (!guardActive) return;
    const el = getEl();
    if (!el || !sameNode(e.target, el)) {
      disarm();
    }
  };

  const onPointerMove = (e: Event) => {
    if (!guardActive || !panelGuardActive) return;
    const pe = e as PointerEvent;
    const x = typeof pe.clientX === 'number' ? pe.clientX : 0;
    const y = typeof pe.clientY === 'number' ? pe.clientY : 0;
    if (lastPointerPos) {
      const moved = Math.hypot(x - lastPointerPos.x, y - lastPointerPos.y) >= 4;
      if (moved) {
        pointerInFilePanel = matchesClosest(e.target, FILE_PANEL_SEL);
        lastPointerPos = { x, y };
      }
    } else {
      lastPointerPos = { x, y };
    }
  };

  const onKeyDown = (e: Event) => {
    if (!guardActive) return;
    const el = getEl();
    const inProtectedInput = !!el && sameNode(e.target, el);
    if (isIntentionalShortcut(e as KeyboardEvent, inProtectedInput)) {
      disarm();
    }
  };

  const onFocusIn = (e: Event) => {
    if (!guardActive) return;
    if (now() > guardUntil) {
      expireGuardWindow();
      return;
    }
    const el = getEl();
    const target = e.target;
    if (!target || sameNode(target, el)) return;
    if (matchesClosest(target, MODAL_OR_MENU_SEL)) {
      disarm();
      return;
    }
    if (matchesClosest(target, FILE_PANEL_SEL) && pointerInFilePanel) {
      disarm();
      return;
    }
    scheduleReclaim(gen, isPanelIframe(target));
  };

  const onWindowFocus = () => {
    if (!guardActive) return;
    if (now() > guardUntil) {
      expireGuardWindow();
      return;
    }
    const el = getEl();
    if (!isUsableInput(el)) {
      disarm();
      return;
    }
    if (doc && !sameNode(doc.activeElement, el)) {
      if (matchesClosest(doc.activeElement, MODAL_OR_MENU_SEL)) {
        disarm();
        return;
      }
      scheduleReclaim(gen, false);
    }
  };

  const onWindowBlur = () => {
    if (!guardActive) return;
    if (now() > guardUntil) {
      expireGuardWindow();
      return;
    }
    const active = doc?.activeElement;
    if (panelGuardActive && !pointerInFilePanel && isPanelIframe(active)) {
      scheduleReclaim(gen, true);
      return;
    }
    disarm();
  };

  const attachListeners = () => {
    if (!win || listenersAttached) return;
    listenersAttached = true;
    win.addEventListener('pointerdown', onPointerDown, true);
    win.addEventListener('pointermove', onPointerMove, true);
    win.addEventListener('pointerover', onPointerMove, true);
    win.addEventListener('keydown', onKeyDown, false);
    win.addEventListener('focusin', onFocusIn, true);
    win.addEventListener('focus', onWindowFocus);
    win.addEventListener('blur', onWindowBlur);
  };

  const beginFocusIntent = (opts?: FocusIntentOptions): FocusIntent => {
    const myGen = ++gen;
    clearTimers();
    if (disposed) {
      return {
        isActive: () => false,
        armPanelGuard: () => {},
        restoreFocus: () => false,
      };
    }

    const expectPanel = Boolean(opts?.expectPanelOpen);
    userYielded = false;
    guardActive = true;
    panelGuardActive = expectPanel;
    reclaimCount = 0;
    pointerInFilePanel = false;
    lastPointerPos = opts?.dropPoint ? { x: opts.dropPoint.x, y: opts.dropPoint.y } : null;
    guardUntil = now() + (opts?.guardMs ?? (expectPanel ? DEFAULT_PANEL_GUARD_MS : DEFAULT_GUARD_MS));

    attachListeners();
    refreshExpiryTimer();

    const el = getEl();
    focusElement(el);

    if (opts?.activateWindow !== false) {
      const runActivation = () => {
        void activate()
          .then(() => {
            if (disposed || userYielded || !guardActive || myGen !== gen) return;
            const cur = getEl();
            if (!isUsableInput(cur)) return;
            focusElement(cur);
            scheduleFrame(() => {
              if (disposed || userYielded || !guardActive || myGen !== gen) return;
              const cur2 = getEl();
              if (isUsableInput(cur2) && (!doc || !sameNode(doc.activeElement, cur2))) {
                focusElement(cur2);
              }
            });
          })
          .catch(() => {});
      };
      runActivation();
      if (win) {
        const retryMs = opts?.windowRetryMs ?? DEFAULT_WINDOW_RETRY_MS;
        retryTimer = win.setTimeout(() => {
          retryTimer = null;
          if (disposed || userYielded || !guardActive || myGen !== gen) return;
          if (doc && typeof doc.hasFocus === 'function' && !doc.hasFocus()) {
            runActivation();
          }
        }, retryMs);
      }
    }

    const hasActiveElementFocus = (cur: FocusableTextInput): boolean => {
      if (!doc) return true;
      const docFocused = typeof doc.hasFocus !== 'function' || doc.hasFocus();
      return docFocused && sameNode(doc.activeElement, cur);
    };

    const isActive = () => {
      if (disposed || userYielded || myGen !== gen) return false;
      if (guardActive) return true;
      // After the initial guard window expires (e.g. a slow remote upload), keep intent valid
      // only while this input still holds focus inside an active OS window.
      const cur = getEl();
      if (!isUsableInput(cur)) return false;
      return hasActiveElementFocus(cur);
    };

    return {
      isActive,
      armPanelGuard: (durationMs = DEFAULT_PANEL_GUARD_MS) => {
        if (!isActive()) return;
        guardActive = true;
        panelGuardActive = true;
        reclaimCount = 0;
        pointerInFilePanel = false;
        guardUntil = Math.max(guardUntil, now() + durationMs);
        attachListeners();
        refreshExpiryTimer();
        scheduleFrame(() => {
          if (!isActive()) return;
          const cur = getEl();
          if (isUsableInput(cur) && (!doc || !sameNode(doc.activeElement, cur))) {
            focusElement(cur);
          }
        });
      },
      restoreFocus: (restoreOpts?: { moveCaretToEnd?: boolean }) => {
        if (!isActive()) return false;
        const cur = getEl();
        if (!focusElement(cur, restoreOpts)) return false;
        scheduleFrame(() => {
          if (!isActive()) return;
          const cur2 = getEl();
          if (isUsableInput(cur2) && (!doc || !sameNode(doc.activeElement, cur2))) {
            focusElement(cur2, restoreOpts);
          }
        });
        return true;
      },
    };
  };

  const armPanelGuardIfFocused = (durationMs = DEFAULT_PANEL_GUARD_MS): boolean => {
    if (disposed) return false;
    const cur = getEl();
    if (!isUsableInput(cur)) return false;
    if (doc) {
      const docFocused = typeof doc.hasFocus !== 'function' || doc.hasFocus();
      if (!docFocused || !sameNode(doc.activeElement, cur)) return false;
    }
    userYielded = false;
    guardActive = true;
    panelGuardActive = true;
    reclaimCount = 0;
    pointerInFilePanel = false;
    guardUntil = Math.max(guardUntil, now() + durationMs);
    attachListeners();
    refreshExpiryTimer();
    return true;
  };

  return {
    beginFocusIntent,
    armPanelGuardIfFocused,
    disarm,
    dispose: () => {
      disposed = true;
      gen += 1;
      disarm();
    },
  };
}

export interface ImeInsertQueue {
  isComposing: () => boolean;
  onCompositionStart: () => void;
  onCompositionEnd: (flush: (combined: string, focus: boolean) => void) => void;
  onBlur: (flush: (combined: string, focus: boolean) => void) => void;
  onFocus?: () => void;
  enqueueOrRun: (fragment: string, focus: boolean, runNow: (fragment: string, focus: boolean) => void) => void;
  takePending: () => { text: string; focus: boolean } | null;
  reset: () => { text: string; focus: boolean } | null;
}

/**
 * Defers asynchronous text insertions (e.g. `@path` from drop/upload) while an IME composition is
 * active so controlled textarea updates never abort CJK input, flushing cleanly on `compositionend`.
 */
export function createImeInsertQueue(scheduleFlush?: (fn: () => void) => void): ImeInsertQueue {
  let composing = false;
  let suppressScheduledFocus = false;
  let pending: { fragment: string; focus: boolean }[] = [];

  const runScheduled =
    scheduleFlush ??
    ((fn: () => void) => {
      if (typeof requestAnimationFrame === 'function') {
        requestAnimationFrame(() => fn());
      } else {
        queueMicrotask(fn);
      }
    });

  const takePending = (): { text: string; focus: boolean } | null => {
    if (!pending.length) return null;
    const batch = pending;
    pending = [];
    const suppress = suppressScheduledFocus;
    suppressScheduledFocus = false;
    return {
      text: batch.map((x) => x.fragment).join(''),
      focus: suppress ? false : batch.some((x) => x.focus),
    };
  };

  const flushLater = (flush: (combined: string, focus: boolean) => void, forceFocus?: boolean) => {
    if (!pending.length) return;
    runScheduled(() => {
      if (composing) return;
      const item = takePending();
      if (item) flush(item.text, forceFocus ?? item.focus);
    });
  };

  return {
    isComposing: () => composing,
    onCompositionStart: () => {
      composing = true;
      suppressScheduledFocus = false;
    },
    onCompositionEnd: (flush) => {
      composing = false;
      flushLater(flush);
    },
    onBlur: (flush) => {
      // Browsers often fire `compositionend` immediately before `blur` when clicking outside while
      // composing; suppress focus on any already-scheduled rAF flush as well as pending items.
      suppressScheduledFocus = true;
      for (const item of pending) item.focus = false;
      if (!composing) return;
      composing = false;
      flushLater(flush, false);
    },
    onFocus: () => {
      suppressScheduledFocus = false;
    },
    enqueueOrRun: (fragment, focus, runNow) => {
      if (!fragment) return;
      if (composing) {
        pending.push({ fragment, focus });
        return;
      }
      suppressScheduledFocus = false;
      runNow(fragment, focus);
    },
    takePending,
    reset: () => {
      composing = false;
      suppressScheduledFocus = false;
      return takePending();
    },
  };
}
