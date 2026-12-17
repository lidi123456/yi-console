import { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useBack } from '../back';
import { getT } from '../i18n';
import { wheelZoomMultiplier } from '../wheelZoom';
import { useStore } from '../store';
import { Icon } from './Icon';
import { imageMenu, saveImage } from './ImageMenu';
import { LightboxAnnotator, resolveLightboxComposerTarget } from './LightboxAnnotator';

const t = getT('lightbox');

// Enlarged image view: wheel to zoom, drag to pan, rotate; Esc or clicking empty space closes it

export interface LightboxTarget {
  hostId: string;
  sessionId: string;
}

interface LightboxEntry {
  src: string;
  target?: LightboxTarget;
}

let current: LightboxEntry | null = null;
const subs = new Set<() => void>();
const set = (v: LightboxEntry | null) => {
  current = v;
  subs.forEach((f) => f());
};

export const openImage = (src: string, target?: LightboxTarget) => set({ src, target });

export function Lightbox() {
  const entry = useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    () => current,
  );
  return entry ? <Viewer key={entry.src} src={entry.src} target={entry.target} /> : null;
}

function Viewer({ src, target }: { src: string; target?: LightboxTarget }) {
  const box = useRef<HTMLDivElement>(null);
  const [scale, setScale] = useState(1);
  const [pos, setPos] = useState({ x: 0, y: 0 });
  const [rot, setRot] = useState(0);
  const [annotating, setAnnotating] = useState(false);
  const canAnnotate = useStore((st) => resolveLightboxComposerTarget(st, target) !== null);
  const pointers = useRef(new Map<number, { x: number; y: number }>());
  const gesture = useRef<{ x: number; y: number; px: number; py: number; dist: number; s: number; moved: boolean } | null>(null);
  const close = () => set(null);
  useBack(true, close);

  useEffect(() => {
    if (annotating) return;
    const k = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close();
      else if (e.key === '+' || e.key === '=') zoom(1.25);
      else if (e.key === '-') zoom(0.8);
      else if (e.key === '0') reset();
      else if (e.key === 'r') setRot((r) => r + 90);
      else if (e.key === 'R') setRot((r) => r - 90);
    };
    window.addEventListener('keydown', k);
    return () => window.removeEventListener('keydown', k);
  });

  const zoom = (f: number) => setScale((s) => Math.min(8, Math.max(0.2, s * f)));
  const reset = () => {
    setScale(1);
    setPos({ x: 0, y: 0 });
    setRot(0);
  };

  const onDown = (e: React.PointerEvent) => {
    if ((e.target as HTMLElement).closest('.lightbox-bar')) return;
    box.current?.setPointerCapture(e.pointerId);
    pointers.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
    const ps = [...pointers.current.values()];
    const mid = ps.length >= 2 ? { x: (ps[0].x + ps[1].x) / 2, y: (ps[0].y + ps[1].y) / 2 } : ps[0];
    const dist = ps.length >= 2 ? Math.hypot(ps[0].x - ps[1].x, ps[0].y - ps[1].y) : 0;
    gesture.current = { x: mid.x, y: mid.y, px: pos.x, py: pos.y, dist, s: scale, moved: ps.length >= 2 };
  };

  const onMove = (e: React.PointerEvent) => {
    if (!pointers.current.has(e.pointerId) || !gesture.current) return;
    pointers.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
    const g = gesture.current;
    const ps = [...pointers.current.values()];
    if (ps.length >= 2 && g.dist) {
      g.moved = true;
      const dist = Math.hypot(ps[0].x - ps[1].x, ps[0].y - ps[1].y);
      const next = Math.min(8, Math.max(0.2, (g.s * dist) / g.dist));
      const r = box.current!.getBoundingClientRect();
      const cx = g.x - r.left - r.width / 2;
      const cy = g.y - r.top - r.height / 2;
      const k = next / g.s;
      setScale(next);
      setPos({ x: cx - (cx - g.px) * k, y: cy - (cy - g.py) * k });
    } else if (ps.length === 1) {
      if (Math.abs(e.clientX - g.x) + Math.abs(e.clientY - g.y) > 4) g.moved = true;
      if (g.moved) setPos({ x: g.px + e.clientX - g.x, y: g.py + e.clientY - g.y });
    }
  };

  const onUp = (e: React.PointerEvent) => {
    const g = gesture.current;
    pointers.current.delete(e.pointerId);
    const ps = [...pointers.current.values()];
    if (ps.length) {
      gesture.current = { x: ps[0].x, y: ps[0].y, px: pos.x, py: pos.y, dist: 0, s: scale, moved: true };
      return;
    }
    gesture.current = null;
    // Close on a click outside the image that wasn't a drag
    if (g && !g.moved && (e.target as HTMLElement).tagName !== 'IMG') close();
  };

  const zoomRef = useRef(zoom);
  zoomRef.current = zoom;
  useEffect(() => {
    const el = box.current;
    if (!el || annotating || !src) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      zoomRef.current(wheelZoomMultiplier(e));
    };
    el.addEventListener('wheel', onWheel, { passive: false });
    return () => el.removeEventListener('wheel', onWheel);
  }, [annotating, src]);

  if (annotating) {
    return (
      <div className="lightbox" onClick={(e) => e.stopPropagation()}>
        <LightboxAnnotator src={src} target={target} onCancel={() => setAnnotating(false)} onDone={close} />
      </div>
    );
  }

  return (
    <div
      ref={box}
      className="lightbox"
      onPointerDown={onDown}
      onPointerMove={onMove}
      onPointerUp={onUp}
      onPointerCancel={onUp}
    >
      <img
        src={src}
        alt=""
        draggable={false}
        style={{ transform: `translate(${pos.x}px, ${pos.y}px) rotate(${rot}deg) scale(${scale})` }}
        onDoubleClick={() => (scale === 1 ? setScale(2) : reset())}
        onContextMenu={(e) => imageMenu(e, src, { zoom: false })}
      />
      <div className="lightbox-bar" onMouseDown={(e) => e.stopPropagation()} onMouseUp={(e) => e.stopPropagation()}>
        <button title={t('zoomOut')} onClick={() => zoom(0.8)}>
          <Icon name="win-min" size={16} />
        </button>
        <button className="lightbox-pct" title={t('originalSize0')} onClick={reset}>
          {Math.round(scale * 100)}%
        </button>
        <button title={t('zoomIn')} onClick={() => zoom(1.25)}>
          <Icon name="plus" size={16} />
        </button>
        <button title={t('rotateLeftShiftR')} onClick={() => setRot((r) => r - 90)}>
          <Icon name="rotate-l" size={16} />
        </button>
        <button title={t('rotateRightR')} onClick={() => setRot((r) => r + 90)}>
          <Icon name="rotate-r" size={16} />
        </button>
        {canAnnotate && (
          <button title={t('annotateForAi')} onClick={() => setAnnotating(true)}>
            <Icon name="annotate" size={16} />
          </button>
        )}
        <button title={t('saveAs')} onClick={() => saveImage(src)}>
          <Icon name="download" size={16} />
        </button>
        <button title={t('closeEsc')} onClick={close}>
          <Icon name="x" size={16} />
        </button>
      </div>
    </div>
  );
}
