import { useEffect, useRef, useState } from 'react';
import { useBack } from '../back';
import { focusComposerAtEnd, insertOrAppendComposerText, setComposerImages } from '../composerState';
import { getT, useLang } from '../i18n';
import { getState, skey as sessionKey, toast, type State } from '../store';
import { Icon } from './Icon';

const t = getT('lightbox');

/** Resolve a mounted structured chat Composer target for Lightbox annotation export, or `null` if unavailable. */
export function resolveLightboxComposerTarget(
  st: Pick<State, 'view' | 'sessions'>,
  target?: { hostId: string; sessionId: string },
): { hostId: string; sessionId: string } | null {
  const pickChatTarget = (hId: string, sId: string): { hostId: string; sessionId: string } | null => {
    const list = st.sessions[hId] ?? [];
    const sess = list.find((x) => x.id === sId);
    if (!sess) return null;
    if (sess.tool === 'browser') {
      const copilot = list.find((x) => x.parentId === sId && x.sideChat);
      return copilot ? { hostId: hId, sessionId: copilot.id } : null;
    }
    if (sess.tool === 'files' || sess.tool === 'shell' || sess.mode === 'terminal') return null;
    return { hostId: hId, sessionId: sId };
  };
  if (target) return pickChatTarget(target.hostId, target.sessionId);
  if (st.view.kind === 'session') return pickChatTarget(st.view.hostId, st.view.sessionId);
  return null;
}

/** Renumber remaining pin annotations contiguously (1, 2, 3, …) after deletion so pin badges never have gaps or duplicates. */
export function renumberPins<T extends { kind: string; pinIndex?: number }>(list: T[]): T[] {
  let next = 1;
  return list.map((item) => (item.kind === 'pin' ? { ...item, pinIndex: next++ } : item));
}

type Tool = 'pin' | 'rect' | 'arrow';

interface Annotation {
  id: string;
  kind: Tool;
  /** Coordinates normalized to [0..1] of the image natural dimensions */
  x1: number;
  y1: number;
  x2: number;
  y2: number;
  pinIndex?: number;
  note?: string;
}

const CIRCLED = ['①', '②', '③', '④', '⑤', '⑥', '⑦', '⑧', '⑨', '⑩', '⑪', '⑫'];
const pinGlyph = (n: number) => CIRCLED[n - 1] ?? `(${n})`;

function drawAnnotations(
  ctx: CanvasRenderingContext2D,
  w: number,
  h: number,
  list: Annotation[],
  draft: Annotation | null,
) {
  const all = draft ? [...list, draft] : list;
  const strokeW = Math.max(2.5, Math.min(w, h) * 0.0045);
  const pinR = Math.max(13, Math.min(w, h) * 0.022);
  ctx.save();
  ctx.lineCap = 'round';
  ctx.lineJoin = 'round';
  for (const a of all) {
    const x1 = a.x1 * w;
    const y1 = a.y1 * h;
    const x2 = a.x2 * w;
    const y2 = a.y2 * h;
    if (a.kind === 'rect') {
      const rx = Math.min(x1, x2);
      const ry = Math.min(y1, y2);
      const rw = Math.abs(x2 - x1);
      const rh = Math.abs(y2 - y1);
      ctx.fillStyle = 'rgba(239, 68, 68, 0.12)';
      ctx.strokeStyle = '#ef4444';
      ctx.lineWidth = strokeW;
      ctx.fillRect(rx, ry, rw, rh);
      ctx.strokeRect(rx, ry, rw, rh);
    } else if (a.kind === 'arrow') {
      ctx.strokeStyle = '#ef4444';
      ctx.fillStyle = '#ef4444';
      ctx.lineWidth = strokeW;
      ctx.beginPath();
      ctx.moveTo(x1, y1);
      ctx.lineTo(x2, y2);
      ctx.stroke();
      const angle = Math.atan2(y2 - y1, x2 - x1);
      const head = strokeW * 4.2;
      ctx.beginPath();
      ctx.moveTo(x2, y2);
      ctx.lineTo(x2 - head * Math.cos(angle - Math.PI / 6), y2 - head * Math.sin(angle - Math.PI / 6));
      ctx.lineTo(x2 - head * Math.cos(angle + Math.PI / 6), y2 - head * Math.sin(angle + Math.PI / 6));
      ctx.closePath();
      ctx.fill();
    } else if (a.kind === 'pin') {
      ctx.beginPath();
      ctx.arc(x1, y1, pinR, 0, Math.PI * 2);
      ctx.fillStyle = '#ef4444';
      ctx.fill();
      ctx.lineWidth = Math.max(2, strokeW * 0.8);
      ctx.strokeStyle = '#ffffff';
      ctx.stroke();
      ctx.fillStyle = '#ffffff';
      ctx.font = `700 ${Math.round(pinR * 1.1)}px Inter, system-ui, sans-serif`;
      ctx.textAlign = 'center';
      ctx.textBaseline = 'middle';
      ctx.fillText(String(a.pinIndex ?? 1), x1, y1 + 0.5);
    }
  }
  ctx.restore();
}

/**
 * Pure HTML5 <canvas> screenshot annotation overlay inside Lightbox (zero third-party deps, strict CSP safe).
 * Supports numbered pins (① ② ③) with per-pin notes, red rectangles, arrows, Ctrl+Z undo, and one-click
 * export back into the active session Composer.
 */
export function LightboxAnnotator({
  src,
  target,
  onCancel,
  onDone,
}: {
  src: string;
  target?: { hostId: string; sessionId: string };
  onCancel: () => void;
  onDone: () => void;
}) {
  useLang();
  useBack(true, onCancel);
  const [tool, setTool] = useState<Tool>('pin');
  const [items, setItems] = useState<Annotation[]>([]);
  const [draft, setDraft] = useState<Annotation | null>(null);
  const [imgSize, setImgSize] = useState<{ w: number; h: number } | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const imgRef = useRef<HTMLImageElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    let alive = true;
    setLoadFailed(false);
    setImgSize(null);
    imgRef.current = null;
    const isDataOrBlob = src.startsWith('data:') || src.startsWith('blob:');
    const img = new Image();
    // Require CORS for remote images so we fail fast instead of letting the user draw on a tainted canvas
    // that would later throw SecurityError in canvas.toDataURL().
    if (!isDataOrBlob) img.crossOrigin = 'anonymous';
    img.onload = () => {
      if (!alive) return;
      imgRef.current = img;
      setLoadFailed(false);
      setImgSize({ w: img.naturalWidth || 800, h: img.naturalHeight || 600 });
    };
    img.onerror = () => {
      if (!alive) return;
      setLoadFailed(true);
    };
    img.src = src;
    return () => {
      alive = false;
    };
  }, [src]);

  useEffect(() => {
    const c = canvasRef.current;
    const img = imgRef.current;
    if (!c || !img || !imgSize) return;
    c.width = imgSize.w;
    c.height = imgSize.h;
    const ctx = c.getContext('2d');
    if (!ctx) return;
    ctx.clearRect(0, 0, c.width, c.height);
    ctx.drawImage(img, 0, 0, c.width, c.height);
    drawAnnotations(ctx, c.width, c.height, items, draft);
  }, [imgSize, items, draft]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onCancel();
      } else if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === 'z') {
        const tgt = e.target as HTMLElement | null;
        if (tgt && (tgt.tagName === 'INPUT' || tgt.tagName === 'TEXTAREA')) return;
        e.preventDefault();
        setItems((cur) => renumberPins(cur.slice(0, -1)));
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onCancel]);

  const toNorm = (e: React.PointerEvent<HTMLCanvasElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    return {
      x: Math.min(1, Math.max(0, (e.clientX - r.left) / Math.max(1, r.width))),
      y: Math.min(1, Math.max(0, (e.clientY - r.top) / Math.max(1, r.height))),
    };
  };

  const nextPinNumber = items.filter((a) => a.kind === 'pin').length + 1;

  const onPointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    const pt = toNorm(e);
    if (tool === 'pin') {
      const id = `ann-${Date.now()}-${Math.random()}`;
      setItems((cur) => [
        ...cur,
        { id, kind: 'pin', x1: pt.x, y1: pt.y, x2: pt.x, y2: pt.y, pinIndex: nextPinNumber, note: '' },
      ]);
      return;
    }
    e.currentTarget.setPointerCapture(e.pointerId);
    setDraft({ id: `draft-${Date.now()}`, kind: tool, x1: pt.x, y1: pt.y, x2: pt.x, y2: pt.y });
  };

  const onPointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (!draft) return;
    const pt = toNorm(e);
    setDraft((cur) => (cur ? { ...cur, x2: pt.x, y2: pt.y } : null));
  };

  const onPointerUp = () => {
    if (!draft) return;
    const dx = Math.abs(draft.x2 - draft.x1);
    const dy = Math.abs(draft.y2 - draft.y1);
    if (dx > 0.008 || dy > 0.008) {
      setItems((cur) => [...cur, draft]);
    }
    setDraft(null);
  };

  const pins = items.filter((a) => a.kind === 'pin');

  const resolveComposerTarget = (): { hostId: string; sessionId: string } | null =>
    resolveLightboxComposerTarget(getState(), target);

  const commitToComposer = () => {
    const c = canvasRef.current;
    if (!c || !imgSize || loadFailed) {
      toast(t('annotateImageLoadFailed'), 'error');
      return;
    }
    const dest = resolveComposerTarget();
    if (!dest) {
      toast(t('annotateOpenSessionFirst'), 'error');
      return;
    }
    let dataUrl = '';
    try {
      dataUrl = c.toDataURL('image/png');
    } catch {
      toast(t('annotateExportFailed'), 'error');
      return;
    }
    const b64 = dataUrl.replace(/^data:image\/png;base64,/, '');
    const key = sessionKey(dest.hostId, dest.sessionId);
    setComposerImages(key, (cur) => [
      ...cur,
      {
        mimeType: 'image/png',
        data: b64,
        url: dataUrl,
        name: `annotated-${Date.now()}.png`,
      },
    ]);
    const noteLines = pins
      .filter((p) => (p.note ?? '').trim().length > 0)
      .map((p) => `${pinGlyph(p.pinIndex ?? 1)} ${(p.note ?? '').trim()}`);
    if (noteLines.length > 0) {
      insertOrAppendComposerText(key, noteLines.join('\n'));
    }
    focusComposerAtEnd(key);
    toast(t('annotatedAttachedToast'));
    onDone();
  };

  return (
    <div className="ann-overlay" onClick={(e) => e.stopPropagation()} onMouseDown={(e) => e.stopPropagation()}>
      <div className="ann-toolbar">
        <button type="button" className={`btn small ${tool === 'pin' ? 'primary' : ''}`} onClick={() => setTool('pin')}>
          <span>①</span>
          <span>{t('toolPin')}</span>
        </button>
        <button type="button" className={`btn small ${tool === 'rect' ? 'primary' : ''}`} onClick={() => setTool('rect')}>
          <Icon name="annotate" size={13} />
          <span>{t('toolRect')}</span>
        </button>
        <button type="button" className={`btn small ${tool === 'arrow' ? 'primary' : ''}`} onClick={() => setTool('arrow')}>
          <Icon name="forward" size={13} />
          <span>{t('toolArrow')}</span>
        </button>
        <div className="ann-sep" />
        <button
          type="button"
          className="btn small"
          disabled={!items.length}
          onClick={() => setItems((cur) => renumberPins(cur.slice(0, -1)))}
          title={t('undoAction')}
        >
          <Icon name="undo" size={13} />
        </button>
        <button type="button" className="btn small" disabled={!items.length} onClick={() => setItems([])}>
          {t('clearAll')}
        </button>
        <div className="grow" />
        <button type="button" className="btn small" onClick={onCancel}>
          {t('cancel')}
        </button>
        <button type="button" className="btn small primary" disabled={loadFailed || !imgSize} onClick={commitToComposer}>
          <Icon name="send" size={12} />
          <span>{t('sendAnnotatedToChat')}</span>
        </button>
      </div>
      <div className="ann-stage">
        {loadFailed ? (
          <div className="muted small pad">{t('annotateImageLoadFailed')}</div>
        ) : (
          <canvas
            ref={canvasRef}
            className={`ann-canvas tool-${tool}`}
            onPointerDown={onPointerDown}
            onPointerMove={onPointerMove}
            onPointerUp={onPointerUp}
            onPointerCancel={onPointerUp}
          />
        )}
      </div>
      {pins.length > 0 && (
        <div className="ann-notes">
          {pins.map((p) => (
            <div key={p.id} className="ann-note-row">
              <span className="ann-pin-badge">{pinGlyph(p.pinIndex ?? 1)}</span>
              <input
                type="text"
                value={p.note ?? ''}
                placeholder={t('pinNotePlaceholder', { n: p.pinIndex ?? 1 })}
                onChange={(e) =>
                  setItems((cur) => cur.map((x) => (x.id === p.id ? { ...x, note: e.target.value } : x)))
                }
              />
              <button
                type="button"
                className="icon-btn"
                onClick={() => setItems((cur) => renumberPins(cur.filter((x) => x.id !== p.id)))}
                title={t('remove')}
              >
                <Icon name="x" size={12} />
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
