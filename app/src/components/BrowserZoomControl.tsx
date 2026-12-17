import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { clampZoom, formatZoomPct, isDefaultZoom, MAX_ZOOM, MIN_ZOOM, stepZoom } from '../browserZoom';
import { getT, useLang } from '../i18n';
import { Icon } from './Icon';
import { useAnchoredPopover } from './useAnchoredPopover';

const t = getT('browserSession');

export function BrowserZoomControl({
  zoom,
  minZoom = MIN_ZOOM,
  maxZoom = MAX_ZOOM,
  disabled,
  onChange,
}: {
  zoom: number;
  minZoom?: number;
  maxZoom?: number;
  disabled?: boolean;
  onChange: (next: number) => void;
}) {
  useLang();
  const [open, setOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const popStyle = useAnchoredPopover(open, wrapRef, popRef, { align: 'right', gap: 6 });
  useBack(open, () => setOpen(false));

  const min = clampZoom(minZoom);
  const max = Math.max(min, clampZoom(maxZoom));
  const current = clampZoom(zoom, min, max);
  const zoomed = !isDefaultZoom(current);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as HTMLElement | null;
      if (!target || popRef.current?.contains(target) || wrapRef.current?.contains(target)) return;
      setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        setOpen(false);
      }
    };
    const onBlur = () => setOpen(false);
    document.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('blur', onBlur);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('blur', onBlur);
    };
  }, [open]);

  return (
    <div ref={wrapRef} className="bs-zoom-wrap">
      <button
        type="button"
        className={`bs-zoom-btn ${zoomed ? 'zoomed' : ''} ${open ? 'active' : ''}`}
        title={t('zoomTooltip')}
        aria-label={t('zoomTooltip')}
        aria-expanded={open}
        disabled={disabled}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="zoom" size={13} />
        {zoomed && <span className="bs-zoom-pct">{formatZoomPct(current)}</span>}
      </button>

      {open &&
        createPortal(
          <div ref={popRef} className="pop bs-zoom-pop" role="dialog" aria-label={t('zoomTooltip')} style={popStyle}>
            <button
              type="button"
              className="icon-btn"
              title={t('zoomOut')}
              aria-label={t('zoomOut')}
              disabled={disabled || current <= min + 0.005}
              onClick={() => onChange(stepZoom(current, -1, min, max))}
            >
              <Icon name="minus" size={13} />
            </button>
            <span className="bs-zoom-readout mono">{formatZoomPct(current)}</span>
            <button
              type="button"
              className="icon-btn"
              title={t('zoomIn')}
              aria-label={t('zoomIn')}
              disabled={disabled || current >= max - 0.005}
              onClick={() => onChange(stepZoom(current, 1, min, max))}
            >
              <Icon name="plus" size={13} />
            </button>
            <button
              type="button"
              className="btn small bs-zoom-reset"
              disabled={disabled || !zoomed}
              onClick={() => onChange(1)}
            >
              {t('zoomReset')}
            </button>
          </div>,
          document.body,
        )}
    </div>
  );
}
