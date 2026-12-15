import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT } from '../i18n';
import { permLabel, permModes } from '../perm';
import type { AgentInfo, SessionMode } from '../types';
import { Icon } from './Icon';

const t = getT('composer');

/** Permission mode button and menu; used by the session input box, new session page, and review launch dialog */
export function PermPicker({
  tool,
  agents,
  mode,
  value,
  onChange,
  open,
  setOpen,
  portal = false,
}: {
  tool: string;
  agents?: readonly AgentInfo[];
  mode: SessionMode;
  value: string | null | undefined;
  onChange: (mode: string) => void;
  open: boolean;
  setOpen: (v: boolean) => void;
  portal?: boolean;
}) {
  const cur = value || 'default';
  const wrapRef = useRef<HTMLDivElement>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);
  useBack(open, () => setOpen(false));
  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (!wrapRef.current?.contains(target) && !menuRef.current?.contains(target)) setOpen(false);
    };
    document.addEventListener('pointerdown', onDown);
    return () => document.removeEventListener('pointerdown', onDown);
  }, [open, setOpen]);
  useLayoutEffect(() => {
    if (!open || !portal) {
      setPos(null);
      return;
    }
    const anchor = btnRef.current;
    const element = menuRef.current;
    if (!anchor || !element) return;
    const place = () => {
      const rect = anchor.getBoundingClientRect();
      const size = element.getBoundingClientRect();
      const pad = 12;
      const gap = 6;
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      const rawLeft = rect.left + size.width <= vw - pad ? rect.left : rect.right - size.width;
      const left = Math.max(pad, Math.min(rawLeft, Math.max(pad, vw - size.width - pad)));
      const spaceBelow = vh - rect.bottom - gap - pad;
      const spaceAbove = rect.top - gap - pad;
      const rawTop = size.height <= spaceBelow || spaceBelow >= spaceAbove ? rect.bottom + gap : rect.top - size.height - gap;
      const top = Math.max(pad, Math.min(rawTop, Math.max(pad, vh - size.height - pad)));
      setPos((old) => (old?.left === left && old?.top === top ? old : { left, top }));
    };
    place();
    const observer = new ResizeObserver(place);
    observer.observe(element);
    window.addEventListener('resize', place);
    window.addEventListener('scroll', place, true);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', place, true);
    };
  }, [open, portal]);

  const items = permModes(tool, mode, agents).map(([id, label, desc]) => (
    <button
      key={id}
      type="button"
      className={id === cur ? 'active' : ''}
      onClick={() => {
        setOpen(false);
        onChange(id);
      }}
    >
      <span className="model-name">
        <span className={`perm-dot perm-${id}`} />
        {label}
        {id === cur && <Icon name="check" size={13} />}
      </span>
      <span className="muted small">{desc}</span>
    </button>
  ));

  return (
    <div className="menu-wrap" ref={wrapRef}>
      <button
        ref={btnRef}
        type="button"
        className={`perm-btn perm-${cur}`}
        title={t('permissionModeShiftTabTo')}
        onClick={() => setOpen(!open)}
      >
        <Icon name="shield" size={14} />
        <span className="perm-label">{permLabel(cur)}</span>
        <Icon name="down" size={11} />
      </button>
      {open &&
        (portal ? (
          createPortal(
            <div
              ref={menuRef}
              className="menu perm-menu perm-menu-portal"
              role="menu"
              style={{ left: pos?.left ?? 0, top: pos?.top ?? 0, visibility: pos ? 'visible' : 'hidden' }}
            >
              {items}
            </div>,
            document.body,
          )
        ) : (
          <div ref={menuRef} className="menu menu-up perm-menu" onMouseLeave={() => setOpen(false)}>
            {items}
          </div>
        ))}
    </div>
  );
}

/** The next permission mode for Shift+Tab */
export function nextPerm(tool: string, mode: SessionMode, cur: string | null | undefined, agents?: readonly AgentInfo[]) {
  const ids = permModes(tool, mode, agents).map((m) => m[0]);
  if (!ids.length) return cur || 'default';
  return ids[(ids.indexOf(cur || 'default') + 1) % ids.length];
}
