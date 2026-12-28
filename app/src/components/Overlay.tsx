import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useBack } from '../back';
import { readClipboard, writeClipboard } from '../clipboard';
import { getT } from '../i18n';
import { asIconName, Icon, ToolBadge, type IconName } from './Icon';
import { AgentPickerHost } from './AgentPicker';

const t = getT('overlay');

// Our own input dialog, confirm dialog and context menu, replacing the browser's prompt / confirm / context menu

interface TextReq {
  kind: 'text';
  title: string;
  label?: string;
  value: string;
  placeholder?: string;
  okText: string;
  resolve: (v: string | null) => void;
}

interface ConfirmReq {
  kind: 'confirm';
  title: string;
  message?: string;
  okText: string;
  danger?: boolean;
  resolve: (v: boolean) => void;
}

export type ChoiceResult = 'primary' | 'secondary' | 'cancel';

interface ChoiceReq {
  kind: 'choice';
  title: string;
  message?: string;
  primaryText: string;
  secondaryText: string;
  secondaryDanger?: boolean;
  resolve: (v: ChoiceResult) => void;
}

export interface MenuItem {
  label: string;
  /** Semantic or glyph icon name (widened with `string & {}` so conditional spreads in menu builders stay ergonomic; validated statically by `icons.test.mjs`). */
  icon?: IconName | (string & {});
  hint?: string;
  danger?: boolean;
  disabled?: boolean;
  /** Current item (highlighted) */
  active?: boolean;
  /** Show this tool's badge instead of `icon` */
  tool?: string;
  /** Optional custom display label & color for `tool === 'acp'` */
  toolLabel?: string | null;
  toolColor?: string | null;
  run: () => void;
}

interface MenuReq {
  x: number;
  y: number;
  items: (MenuItem | '-')[];
}

let dialog: TextReq | ConfirmReq | ChoiceReq | null = null;
let dialogVersion = 0;
let menu: MenuReq | null = null;
const subs = new Set<() => void>();
let version = 0;
const bump = () => {
  version++;
  subs.forEach((f) => f());
};
const bumpDialog = () => {
  dialogVersion++;
  bump();
};
const useOverlay = () =>
  useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    () => version,
  );

export function askText(o: { title: string; label?: string; value?: string; placeholder?: string; okText?: string }) {
  return new Promise<string | null>((resolve) => {
    dialog = { kind: 'text', value: '', okText: t('ok'), ...o, resolve } as TextReq;
    bumpDialog();
  });
}

export function askConfirm(o: { title: string; message?: string; okText?: string; danger?: boolean }) {
  return new Promise<boolean>((resolve) => {
    dialog = { kind: 'confirm', okText: t('ok'), ...o, resolve } as ConfirmReq;
    bumpDialog();
  });
}

export function askChoice(o: {
  title: string;
  message?: string;
  primaryText: string;
  secondaryText: string;
  secondaryDanger?: boolean;
}) {
  return new Promise<ChoiceResult>((resolve) => {
    dialog = { kind: 'choice', ...o, resolve } as ChoiceReq;
    bumpDialog();
  });
}

export function openMenu(e: { clientX: number; clientY: number; preventDefault?: () => void }, items: (MenuItem | '-')[]) {
  e.preventDefault?.();
  const list = items.filter((x, i, a) => x !== '-' || (i > 0 && a[i - 1] !== '-' && i < a.length - 1));
  if (!list.length) return;
  menu = { x: e.clientX, y: e.clientY, items: list };
  bump();
}

export function closeMenu() {
  if (menu) {
    menu = null;
    bump();
  }
}

function Dialog({ d }: { d: TextReq | ConfirmReq | ChoiceReq }) {
  const [v, setV] = useState(d.kind === 'text' ? d.value : '');
  const input = useRef<HTMLInputElement>(null);
  const ok = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (d.kind === 'text') {
      input.current?.focus();
      input.current?.select();
    } else ok.current?.focus();
  }, [d]);
  const done = (yes: boolean) => {
    dialog = null;
    bump();
    if (d.kind === 'text') d.resolve(yes ? v : null);
    else if (d.kind === 'choice') d.resolve(yes ? 'primary' : 'cancel');
    else d.resolve(yes);
  };
  const chooseSecondary = () => {
    dialog = null;
    bump();
    if (d.kind === 'choice') d.resolve('secondary');
  };
  const cancelRef = useRef(() => done(false));
  cancelRef.current = () => done(false);
  useBack(true, () => cancelRef.current());
  useEffect(() => {
    // Handle Escape globally in capture phase so modals underneath don't also close when dismissing this dialog
    const key = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.isComposing || e.keyCode === 229 || menu || document.querySelector('[data-agent-picker]')) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      cancelRef.current();
    };
    window.addEventListener('keydown', key, true);
    return () => window.removeEventListener('keydown', key, true);
  }, [d]);
  return (
    <div className="modal-bg dlg-bg" onMouseDown={() => done(false)}>
      <div
        className="modal dlg"
        role="dialog"
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key !== 'Enter' || e.nativeEvent.isComposing || e.keyCode === 229) return;
          // Let focused buttons trigger their own native onClick (prevents hijacking Tab-focused secondary/cancel buttons)
          if (e.target instanceof HTMLButtonElement) return;
          if (d.kind !== 'text' || v.trim()) {
            e.preventDefault();
            done(true);
          }
        }}
      >
        <div className="dlg-body">
          {d.kind === 'confirm' && d.danger ? (
            <div className="dlg-danger-head">
              <span className="dlg-danger-ico" aria-hidden="true">
                <Icon name="alert" size={16} />
              </span>
              <div className="grow min0">
                <div className="dlg-title">{d.title}</div>
                {d.message && <div className="dlg-msg">{d.message}</div>}
              </div>
            </div>
          ) : (
            <>
              <div className="dlg-title">{d.title}</div>
              {(d.kind === 'confirm' || d.kind === 'choice') && d.message && <div className="dlg-msg">{d.message}</div>}
            </>
          )}
          {d.kind === 'text' && (
            <label className="dlg-field">
              {d.label && <span className="field-lbl">{d.label}</span>}
              <input ref={input} value={v} placeholder={d.placeholder} onChange={(e) => setV(e.target.value)} />
            </label>
          )}
        </div>
        <div className="dlg-actions">
          <button className="btn" onClick={() => done(false)}>
            {t('cancel')}
          </button>
          {d.kind === 'choice' ? (
            <>
              <button
                className={`btn ${d.secondaryDanger ? 'danger' : ''}`}
                onClick={chooseSecondary}
              >
                {d.secondaryText}
              </button>
              <button ref={ok} className="btn primary" onClick={() => done(true)}>
                {d.primaryText}
              </button>
            </>
          ) : (
            <button
              ref={ok}
              className={`btn ${d.kind === 'confirm' && d.danger ? 'danger' : 'primary'}`}
              disabled={d.kind === 'text' && !v.trim()}
              onClick={() => done(true)}
            >
              {d.okText}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

function ContextMenu({ m }: { m: MenuReq }) {
  const ref = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState({ left: m.x, top: m.y });
  useBack(true, closeMenu);
  // Pull inward when touching the window edge
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const r = el.getBoundingClientRect();
    setPos({
      left: Math.max(4, Math.min(m.x, window.innerWidth - r.width - 4)),
      top: Math.max(4, Math.min(m.y, window.innerHeight - r.height - 4)),
    });
  }, [m]);
  useEffect(() => {
    const off = () => closeMenu();
    const onWheel = (e: WheelEvent) => {
      // Allow wheel scrolling inside long context menus instead of closing them
      if (ref.current && e.target instanceof Node && ref.current.contains(e.target)) return;
      closeMenu();
    };
    const key = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      closeMenu();
    };
    window.addEventListener('blur', off);
    window.addEventListener('resize', off);
    window.addEventListener('keydown', key, true);
    window.addEventListener('wheel', onWheel, { passive: true });
    return () => {
      window.removeEventListener('blur', off);
      window.removeEventListener('resize', off);
      window.removeEventListener('keydown', key, true);
      window.removeEventListener('wheel', onWheel);
    };
  }, []);
  return (
    <div
      className="ctx-scrim"
      onMouseDown={closeMenu}
      onContextMenu={(e) => {
        e.preventDefault();
        closeMenu();
      }}
    >
      <div ref={ref} className="ctx-menu" style={pos} onMouseDown={(e) => e.stopPropagation()}>
        {m.items.map((it, i) =>
          it === '-' ? (
            <div key={i} className="ctx-sep" />
          ) : (
            <button
              key={i}
              className={`${it.danger ? 'danger' : ''} ${it.active ? 'active' : ''}`}
              title={it.hint ? `${it.label}  ${it.hint}` : undefined}
              disabled={it.disabled}
              // Don't steal focus: paste and cut must act on the original input
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => {
                closeMenu();
                it.run();
              }}
            >
              <span className="ctx-icon">{it.tool ? <ToolBadge tool={it.tool} size={14} label={it.toolLabel} color={it.toolColor} /> : it.icon && <Icon name={asIconName(it.icon)} size={14} />}</span>
              <span className="grow">{it.label}</span>
              {it.hint && <span className="ctx-hint">{it.hint}</span>}
            </button>
          ),
        )}
      </div>
    </div>
  );
}

export function Overlays() {
  useOverlay();
  return (
    <>
      {dialog && <Dialog key={dialogVersion} d={dialog} />}
      {menu && <ContextMenu m={menu} />}
      <AgentPickerHost />
    </>
  );
}

const isMac = /Mac|iPhone|iPad/.test(navigator.platform);
const MOD = isMac ? '⌘' : 'Ctrl+';

type Editable = HTMLInputElement | HTMLTextAreaElement;
const editable = (el: Element | null): Editable | null =>
  el instanceof HTMLTextAreaElement ||
  (el instanceof HTMLInputElement && /^(text|search|url|email|password|number|)$/.test(el.type))
    ? el
    : null;

/** Edit menu: cut / copy / paste / select all in inputs; elsewhere, copy if text is selected */
export function editMenu(target: Element | null): (MenuItem | '-')[] {
  const ed = editable(target);
  if (ed) {
    const sel = ed.value.slice(ed.selectionStart ?? 0, ed.selectionEnd ?? 0);
    const ro = ed.readOnly || ed.disabled;
    const secret = ed.type === 'password';
    return [
      {
        label: t('cut'),
        icon: 'cut',
        hint: `${MOD}X`,
        disabled: !sel || ro || secret,
        run: () => {
          ed.focus();
          writeClipboard(sel).then(() => document.execCommand('delete'));
        },
      },
      { label: t('copy'), icon: 'copy', hint: `${MOD}C`, disabled: !sel || secret, run: () => writeClipboard(sel) },
      {
        label: t('paste'),
        icon: 'paste',
        hint: `${MOD}V`,
        disabled: ro,
        run: async () => {
          const t = await readClipboard(false);
          ed.focus();
          if (t) document.execCommand('insertText', false, t);
        },
      },
      '-',
      {
        label: t('selectAll'),
        hint: `${MOD}A`,
        disabled: !ed.value,
        run: () => {
          ed.focus();
          ed.select();
        },
      },
    ];
  }
  const text = window.getSelection()?.toString() ?? '';
  if (!text.trim()) return [];
  return [{ label: t('copy'), icon: 'copy', hint: `${MOD}C`, run: () => writeClipboard(text) }];
}

/** Whether a `contextmenu` event came from a touch / pen long-press rather than a mouse right-click */
export function isTouchContextMenu(e: MouseEvent): boolean {
  const pt = (e as PointerEvent).pointerType;
  if (pt) return pt === 'touch' || pt === 'pen';
  return window.matchMedia('(pointer: coarse)').matches;
}

const SELECTABLE_TEXT =
  '.md, .bubble, pre, code, .thinking-body, .tl-out, .tl-err, .tl-diff, .note, .q-question, .q-opt-body, .perm-title, .select-text-body, .wp-preview';

/** Suppress the WebView's built-in context menu globally; leave alone events components already handled (preventDefault) */
export function useContextMenu() {
  useEffect(() => {
    const f = (e: MouseEvent) => {
      if (e.defaultPrevented) return;
      const target = e.target instanceof Element ? e.target : (e.target as Node | null)?.parentElement ?? null;
      if (isTouchContextMenu(e)) {
        // On touch screens, keep the OS's native selection handles, magnifier and copy/paste callout in inputs and selectable text
        if (editable(target) || target?.closest('[contenteditable="true"]')) return;
        const sel = window.getSelection();
        if (sel && !sel.isCollapsed && sel.toString().trim()) return;
        if (target && !target.closest('button') && target.closest(SELECTABLE_TEXT)) return;
      }
      e.preventDefault();
      openMenu(e, editMenu(target));
    };
    window.addEventListener('contextmenu', f);
    return () => window.removeEventListener('contextmenu', f);
  }, []);
}
