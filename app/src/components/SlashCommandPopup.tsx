import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type MutableRefObject, type RefObject } from 'react';
import { createPortal } from 'react-dom';
import { computeSlashPopoverLayout, MAX_SLASH_POPUP_ITEMS, type SlashPopItem } from '../slashMenu';
import { Icon } from './Icon';
import { notifyNativeWebOverlaysChanged } from './NativeWeb';

const TOUCH_SCROLL_THRESHOLD_PX = 8;
const LOADING_DELAY_MS = 150;

/**
 * Portaled `/` slash command menu anchored to a composer element (used by `NewSession.tsx`).
 * - Escapes `.page.ns-page { overflow-y: auto }` clipping via `createPortal(..., document.body)`
 *   at `z-index: 40` (above `.composer`, strictly below `.modal-bg` / pickers).
 * - Separates desktop mouse (prevents textarea blur on mousedown, applies on click) from mobile
 *   touch (never blocks native vertical scroll, suppresses click after >8px drag, cleans up on
 *   `pointerup`/`pointercancel`/`lostpointercapture`).
 * - Notifies Windows `NativeWeb` cutout overlays on open, reposition, and close.
 */
export function SlashCommandPopup({
  open,
  anchorRef,
  triggerBtnRef,
  items,
  selectedIndex,
  onSelectIndex,
  navModeRef,
  loading = false,
  loadingLabel,
  errorText,
  onInteractStart,
  onInteractingChange,
  onMouseInteractEnd,
  onDismiss,
}: {
  open: boolean;
  anchorRef: RefObject<HTMLElement | null>;
  triggerBtnRef?: RefObject<HTMLElement | null>;
  items: readonly SlashPopItem[];
  selectedIndex: number;
  onSelectIndex: (idx: number) => void;
  navModeRef: MutableRefObject<'key' | 'mouse'>;
  loading?: boolean;
  loadingLabel?: string;
  errorText?: string | null;
  /** Invoked on pointer/mouse down inside the popup so the host composer can cancel pending blur timers. */
  onInteractStart?: () => void;
  /** Signals active pointer interaction (touch gesture or desktop scrollbar drag) so textarea blur does not close the popup. */
  onInteractingChange?: (active: boolean) => void;
  /** Invoked after a desktop container/scrollbar mouse drag completes so the host can restore keyboard focus if needed. */
  onMouseInteractEnd?: () => void;
  onDismiss: () => void;
}) {
  const popRef = useRef<HTMLDivElement>(null);
  const [style, setStyle] = useState<CSSProperties | null>(null);
  const [showLoading, setShowLoading] = useState(false);
  const touchStartYRef = useRef<number | null>(null);
  const touchDraggedRef = useRef(false);
  const touchActiveRef = useRef(false);
  const mouseInteractingRef = useRef(false);
  const mouseCleanupRef = useRef<(() => void) | null>(null);
  const touchResetTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const onDismissRef = useRef(onDismiss);
  onDismissRef.current = onDismiss;
  const onInteractingChangeRef = useRef(onInteractingChange);
  onInteractingChangeRef.current = onInteractingChange;
  const onMouseInteractEndRef = useRef(onMouseInteractEnd);
  onMouseInteractEndRef.current = onMouseInteractEnd;

  const syncInteracting = () => {
    onInteractingChangeRef.current?.(touchActiveRef.current || mouseInteractingRef.current);
  };

  const clearMouseInteractListeners = () => {
    mouseCleanupRef.current?.();
    mouseCleanupRef.current = null;
  };

  const clearTouchResetTimer = () => {
    if (touchResetTimerRef.current) {
      clearTimeout(touchResetTimerRef.current);
      touchResetTimerRef.current = null;
    }
  };

  // Delay the loading indicator by 150ms so millisecond local cache hits never flicker.
  useEffect(() => {
    if (!open || !loading) {
      setShowLoading(false);
      return;
    }
    const timer = setTimeout(() => setShowLoading(true), LOADING_DELAY_MS);
    return () => clearTimeout(timer);
  }, [open, loading]);

  const visible = open && (items.length > 0 || showLoading || !!errorText);

  useLayoutEffect(() => {
    if (!visible) {
      setStyle(null);
      return;
    }
    let lastSig = '';
    const place = () => {
      const a = anchorRef.current;
      if (!a) return;
      const r = a.getBoundingClientRect();
      if (r.width <= 0 && r.height <= 0) return;
      const vv = window.visualViewport;
      const layout = computeSlashPopoverLayout(
        { left: r.left, right: r.right, top: r.top, bottom: r.bottom, width: r.width },
        {
          width: window.innerWidth,
          height: window.innerHeight,
          visualHeight: vv?.height,
          visualTop: vv?.offsetTop,
        },
      );
      const sig = `${layout.placement},${layout.left},${layout.width},${layout.top ?? ''},${layout.bottom ?? ''},${layout.maxHeight}`;
      if (sig === lastSig) return;
      lastSig = sig;
      setStyle({
        left: `${layout.left}px`,
        width: `${layout.width}px`,
        top: layout.top !== undefined ? `${layout.top}px` : undefined,
        bottom: layout.bottom !== undefined ? `${layout.bottom}px` : undefined,
        maxHeight: `${layout.maxHeight}px`,
      });
      notifyNativeWebOverlaysChanged();
    };

    place();
    const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(place) : null;
    if (ro) {
      if (anchorRef.current) ro.observe(anchorRef.current);
      if (popRef.current) ro.observe(popRef.current);
    }
    const onScroll = (e: Event) => {
      const a = anchorRef.current;
      if (!a) return;
      const target = e.target;
      if (target === document || target === window || (target instanceof Node && target.contains(a))) {
        place();
      }
    };
    const vv = window.visualViewport;
    window.addEventListener('resize', place);
    window.addEventListener('scroll', onScroll, true);
    vv?.addEventListener('resize', place);
    vv?.addEventListener('scroll', place);
    return () => {
      ro?.disconnect();
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', onScroll, true);
      vv?.removeEventListener('resize', place);
      vv?.removeEventListener('scroll', place);
      if (lastSig) notifyNativeWebOverlaysChanged();
    };
  }, [visible, anchorRef]);

  // Dismiss on pointerdown outside the composer, `/` trigger button, and popup itself.
  useEffect(() => {
    if (!visible) return;
    const onOutside = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (!target) return;
      if (
        popRef.current?.contains(target) ||
        anchorRef.current?.contains(target) ||
        triggerBtnRef?.current?.contains(target)
      ) {
        return;
      }
      onDismissRef.current();
    };
    document.addEventListener('pointerdown', onOutside, true);
    return () => document.removeEventListener('pointerdown', onOutside, true);
  }, [visible, anchorRef, triggerBtnRef]);

  // Reset touch and mouse interaction state if popup hides/unmounts mid-gesture.
  useEffect(() => {
    if (!visible) {
      clearTouchResetTimer();
      clearMouseInteractListeners();
      touchStartYRef.current = null;
      touchDraggedRef.current = false;
      touchActiveRef.current = false;
      mouseInteractingRef.current = false;
      onInteractingChangeRef.current?.(false);
    }
    return () => {
      clearTouchResetTimer();
      clearMouseInteractListeners();
      touchActiveRef.current = false;
      mouseInteractingRef.current = false;
      onInteractingChangeRef.current?.(false);
    };
  }, [visible]);

  useEffect(() => {
    if (!visible || navModeRef.current !== 'key') return;
    popRef.current?.querySelector('.pop-item.active')?.scrollIntoView({ block: 'nearest' });
  }, [visible, selectedIndex, navModeRef]);

  if (!visible) return null;

  const startMouseInteract = () => {
    clearMouseInteractListeners();
    mouseInteractingRef.current = true;
    syncInteracting();
    const finish = () => {
      clearMouseInteractListeners();
      if (!mouseInteractingRef.current) return;
      mouseInteractingRef.current = false;
      syncInteracting();
      onMouseInteractEndRef.current?.();
    };
    window.addEventListener('mouseup', finish, true);
    window.addEventListener('pointerup', finish, true);
    window.addEventListener('blur', finish);
    mouseCleanupRef.current = () => {
      window.removeEventListener('mouseup', finish, true);
      window.removeEventListener('pointerup', finish, true);
      window.removeEventListener('blur', finish);
    };
  };

  const finishTouchNow = () => {
    clearTouchResetTimer();
    touchStartYRef.current = null;
    touchActiveRef.current = false;
    syncInteracting();
  };

  const scheduleTouchEnd = () => {
    clearTouchResetTimer();
    touchStartYRef.current = null;
    touchResetTimerRef.current = setTimeout(() => {
      touchResetTimerRef.current = null;
      touchActiveRef.current = false;
      touchDraggedRef.current = false;
      syncInteracting();
    }, 250);
  };

  const visibleItems = items.slice(0, MAX_SLASH_POPUP_ITEMS);

  return createPortal(
    <div
      ref={popRef}
      className="pop pop-portal"
      role="listbox"
      style={style ?? { visibility: 'hidden', top: 0, left: 0 }}
      onMouseDown={(e) => {
        if (touchActiveRef.current) return;
        onInteractStart?.();
        if (e.target !== e.currentTarget) {
          // Clicking non-scrollbar children (group headers, status rows, items) keeps textarea focused.
          e.preventDefault();
        } else {
          // Clicking container padding or dragging the native scrollbar must not call preventDefault()
          // so scrollbar drag works, while holding interaction state so textarea blur doesn't close us.
          startMouseInteract();
        }
      }}
      onPointerDown={(e) => {
        onInteractStart?.();
        if (e.pointerType !== 'mouse') {
          clearTouchResetTimer();
          touchStartYRef.current = e.clientY;
          touchDraggedRef.current = false;
          touchActiveRef.current = true;
          syncInteracting();
        }
      }}
      onPointerMove={(e) => {
        if (e.pointerType === 'mouse' || touchStartYRef.current === null) return;
        if (Math.abs(e.clientY - touchStartYRef.current) > TOUCH_SCROLL_THRESHOLD_PX) {
          touchDraggedRef.current = true;
        }
      }}
      onPointerUp={(e) => {
        if (e.pointerType !== 'mouse') scheduleTouchEnd();
      }}
      onPointerCancel={() => {
        touchDraggedRef.current = true;
        scheduleTouchEnd();
      }}
      onLostPointerCapture={() => {
        scheduleTouchEnd();
      }}
    >
      {visibleItems.map((it, i) => (
        <div key={it.key}>
          {(i === 0 || visibleItems[i - 1].group !== it.group) && <div className="pop-group">{it.group}</div>}
          <button
            type="button"
            role="option"
            aria-selected={i === selectedIndex}
            className={`pop-item ${i === selectedIndex ? 'active' : ''}`}
            onMouseMove={() => {
              if (selectedIndex !== i) {
                navModeRef.current = 'mouse';
                onSelectIndex(i);
              }
            }}
            onMouseDown={(e) => {
              if (touchActiveRef.current) return;
              // Keep textarea focused on desktop mouse clicks without interfering with touch clicks.
              onInteractStart?.();
              e.preventDefault();
            }}
            onClick={() => {
              if (touchDraggedRef.current) {
                finishTouchNow();
                touchDraggedRef.current = false;
                return;
              }
              finishTouchNow();
              it.apply();
            }}
          >
            <Icon name={it.icon} size={14} />
            <span className="pop-label">{`/${it.label}`}</span>
            {it.desc && <span className="pop-desc truncate">{it.desc}</span>}
          </button>
        </div>
      ))}
      {showLoading && loadingLabel && (
        <div className="pop-status muted small" role="status">
          <span className="spinner mini" />
          <span>{loadingLabel}</span>
        </div>
      )}
      {errorText && (
        <div className="pop-status muted small" role="status">
          <Icon name="alert" size={12} />
          <span className="truncate">{errorText}</span>
        </div>
      )}
    </div>,
    document.body,
  );
}
