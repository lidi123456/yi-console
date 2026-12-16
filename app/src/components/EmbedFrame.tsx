import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { useBack } from '../back';
import { getT } from '../i18n';
import { Icon } from './Icon';

const t = getT('embeds');

export interface EmbedFrameTabs {
  active: 'preview' | 'source';
  onChange: (tab: 'preview' | 'source') => void;
  previewLabel?: string;
  sourceLabel?: string;
}

/** Shared card chrome for inline chat media & interactive HTML/SVG embeds:
 *  - CSS-elevated fullscreen (`.embed-fullscreen[role="dialog"]` at z-index 460) that NEVER remounts children,
 *    preserves an explicit height placeholder in `.md` flow, triggers Windows NativeWeb occlusion, and registers `useBack`.
 *  - Bottom drag-resize handle using `setPointerCapture` so dragging over an `<iframe>` never drops pointer events. */
export function EmbedFrame({
  badge,
  badgeTone = 'media',
  title,
  meta,
  tabs,
  actions,
  banner,
  canFullscreen = true,
  resizable = false,
  height,
  minHeight = 160,
  maxHeight = 760,
  onHeightChange,
  onFullscreenChange,
  onContextMenu,
  className = '',
  children,
}: {
  badge: string;
  badgeTone?: 'media' | 'html' | 'svg';
  title?: string;
  meta?: string;
  tabs?: EmbedFrameTabs;
  actions?: ReactNode;
  banner?: ReactNode;
  canFullscreen?: boolean;
  resizable?: boolean;
  height?: number;
  minHeight?: number;
  maxHeight?: number;
  onHeightChange?: (h: number) => void;
  onFullscreenChange?: (full: boolean) => void;
  onContextMenu?: (e: React.MouseEvent) => void;
  className?: string;
  children: ReactNode;
}) {
  const slotRef = useRef<HTMLDivElement>(null);
  const cardRef = useRef<HTMLDivElement>(null);
  const [full, setFull] = useState(false);
  const [placeholderH, setPlaceholderH] = useState<number | null>(null);
  const [dragging, setDragging] = useState(false);
  const dragRef = useRef<{ startY: number; startH: number } | null>(null);

  const exitFull = () => {
    setFull(false);
    setPlaceholderH(null);
    onFullscreenChange?.(false);
  };

  const enterFull = () => {
    const h = cardRef.current?.offsetHeight ?? slotRef.current?.offsetHeight ?? 0;
    if (h > 0) setPlaceholderH(h);
    setFull(true);
    onFullscreenChange?.(true);
  };

  useBack(full, exitFull);

  useEffect(() => {
    if (!full) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        // Yield to higher-layer context menus or confirmation dialogs so Escape closes them first
        if (document.querySelector('.ctx-scrim, .dlg-bg')) return;
        e.preventDefault();
        e.stopImmediatePropagation();
        exitFull();
      }
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [full]);

  useLayoutEffect(() => {
    if (!full) setPlaceholderH(null);
  }, [full]);

  const onResizeDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!resizable || !onHeightChange || full) return;
    e.preventDefault();
    e.stopPropagation();
    e.currentTarget.setPointerCapture(e.pointerId);
    dragRef.current = { startY: e.clientY, startH: height ?? 360 };
    setDragging(true);
  };

  const onResizeMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const d = dragRef.current;
    if (!d || !onHeightChange) return;
    const next = Math.max(minHeight, Math.min(maxHeight, Math.round(d.startH + (e.clientY - d.startY))));
    onHeightChange(next);
  };

  const onResizeUp = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!dragRef.current) return;
    dragRef.current = null;
    setDragging(false);
    try {
      e.currentTarget.releasePointerCapture(e.pointerId);
    } catch {
      /* ignore */
    }
  };

  return (
    <div
      ref={slotRef}
      className="embed-slot-box"
      style={full && placeholderH ? { height: placeholderH } : undefined}
      onClick={(e) => e.stopPropagation()}
    >
      <div
        ref={cardRef}
        className={`embed-card ${full ? 'embed-fullscreen' : ''} ${dragging ? 'is-resizing' : ''} ${className}`.trim()}
        role={full ? 'dialog' : undefined}
        aria-modal={full ? true : undefined}
        aria-label={full ? title || badge : undefined}
        onContextMenu={onContextMenu}
      >
        <div className="embed-bar">
          <div className="embed-bar-left">
            <span className={`embed-badge tone-${badgeTone}`}>{badge}</span>
            {tabs && (
              <div className="embed-tabs" role="group" aria-label={badge}>
                <button
                  type="button"
                  aria-pressed={tabs.active === 'preview'}
                  onClick={() => tabs.onChange('preview')}
                >
                  {tabs.previewLabel ?? t('preview')}
                </button>
                <button
                  type="button"
                  aria-pressed={tabs.active === 'source'}
                  onClick={() => tabs.onChange('source')}
                >
                  {tabs.sourceLabel ?? t('source')}
                </button>
              </div>
            )}
            {title && (
              <span className="embed-title" title={title}>
                {title}
              </span>
            )}
            {meta && <span className="embed-meta">{meta}</span>}
          </div>
          <div className="embed-actions">
            {actions}
            {canFullscreen && (
              <button
                type="button"
                aria-label={full ? t('exitFullscreen') : t('fullscreen')}
                title={full ? t('exitFullscreen') : t('fullscreen')}
                onClick={() => (full ? exitFull() : enterFull())}
              >
                <Icon name={full ? 'minimize' : 'maximize'} size={14} />
              </button>
            )}
          </div>
        </div>
        {banner}
        <div className="embed-body">{children}</div>
        {resizable && !full && (
          <div
            className="embed-resize-handle"
            role="separator"
            aria-orientation="horizontal"
            aria-label={t('dragToResize')}
            title={t('dragToResize')}
            onPointerDown={onResizeDown}
            onPointerMove={onResizeMove}
            onPointerUp={onResizeUp}
            onPointerCancel={onResizeUp}
          />
        )}
      </div>
    </div>
  );
}
