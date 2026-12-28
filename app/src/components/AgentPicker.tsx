// Unified declarative & imperative AI Agent picker (desktop popover + mobile bottom sheet).
// Strictly zero concrete built-in AI agent names (OCP guarded).
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from 'react';
import { createPortal } from 'react-dom';
import {
  getAgentMru,
  queryAgentCatalog,
  scoreAgentMatch,
  type AgentCatalogGroup,
  type AgentCatalogItem,
  type QueryCatalogOpts,
} from '../agentCatalog';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import type { AgentId } from '../types';
import { Icon, ToolBadge, type IconName } from './Icon';
import { closeMenu } from './Overlay';

const t = getT('agentPicker');

export interface AgentPickerFooterAction {
  key: string;
  label: string;
  icon?: IconName;
  disabled?: boolean;
  run: () => void;
}

export interface AgentPickerSection {
  key: string;
  title: string;
  items: readonly AgentCatalogItem[];
  collapsible?: boolean;
  defaultCollapsed?: boolean;
}

export interface AgentPickerCommonProps {
  items: readonly AgentCatalogItem[];
  value?: AgentId | '';
  onSelect: (agentId: AgentId, item: AgentCatalogItem) => void;
  queryOpts?: Omit<QueryCatalogOpts, 'query'>;
  mru?: readonly AgentId[];
  forceSearch?: boolean;
  title?: string;
  searchPlaceholder?: string;
  emptyText?: string;
  footerActions?: readonly AgentPickerFooterAction[];
  footerNote?: string;
  renderBadge?: (item: AgentCatalogItem) => ReactNode;
  renderSub?: (item: AgentCatalogItem) => ReactNode;
  customSections?: readonly AgentPickerSection[];
  align?: 'left' | 'right';
}

export interface AgentPickerProps extends AgentPickerCommonProps {
  disabled?: boolean;
  triggerClassName?: string;
  triggerTitle?: string;
  triggerAriaLabel?: string;
  placeholder?: string;
  renderTrigger?: (ctx: {
    open: boolean;
    toggle: () => void;
    ref: React.RefObject<HTMLButtonElement | null>;
    selected?: AgentCatalogItem;
  }) => ReactNode;
}

export interface OpenAgentPickerOpts extends AgentPickerCommonProps {
  anchorEl?: HTMLElement | null;
  point?: { clientX: number; clientY: number };
  returnFocusEl?: HTMLElement | null;
  onClose?: () => void;
}

interface ImperativeReq {
  id: number;
  opts: OpenAgentPickerOpts;
}

let activeImperative: ImperativeReq | null = null;
let imperativeSeq = 0;
const imperativeSubs = new Set<() => void>();

function notifyImperative() {
  imperativeSubs.forEach((fn) => fn());
}

export function closeAgentPicker() {
  if (!activeImperative) return;
  const prev = activeImperative;
  activeImperative = null;
  notifyImperative();
  prev.opts.onClose?.();
}

export function openAgentPicker(opts: OpenAgentPickerOpts) {
  closeMenu();
  if (activeImperative) {
    const prev = activeImperative;
    activeImperative = null;
    prev.opts.onClose?.();
  }
  activeImperative = { id: ++imperativeSeq, opts };
  notifyImperative();
}

function useImperativePicker(): ImperativeReq | null {
  return useSyncExternalStore(
    (cb) => {
      imperativeSubs.add(cb);
      return () => imperativeSubs.delete(cb);
    },
    () => activeImperative,
  );
}

export function useNarrowViewport(breakpoint = 760): boolean {
  const [narrow, setNarrow] = useState(() =>
    typeof window !== 'undefined' ? window.innerWidth <= breakpoint : false,
  );
  useEffect(() => {
    if (typeof window === 'undefined') return;
    const update = () => setNarrow(window.innerWidth <= breakpoint);
    update();
    window.addEventListener('resize', update);
    return () => window.removeEventListener('resize', update);
  }, [breakpoint]);
  return narrow;
}

function groupTitle(key: AgentCatalogGroup['key']): string {
  switch (key) {
    case 'recent':
      return t('groupRecent');
    case 'ai':
      return t('groupAi');
    case 'custom':
      return t('groupCustom');
    case 'workspace':
      return t('groupWorkspace');
    case 'search':
      return t('groupSearch');
  }
}

interface OverlayProps extends AgentPickerCommonProps {
  anchorEl?: HTMLElement | null;
  point?: { clientX: number; clientY: number };
  returnFocusEl?: HTMLElement | null;
  onRequestClose: (opts: { restoreFocus: boolean }) => void;
}

function AgentPickerOverlay({
  items,
  value,
  onSelect,
  queryOpts,
  mru,
  forceSearch = false,
  title,
  searchPlaceholder,
  emptyText,
  footerActions,
  footerNote,
  renderBadge,
  renderSub,
  customSections,
  align = 'left',
  anchorEl,
  point,
  returnFocusEl,
  onRequestClose,
}: OverlayProps) {
  const [, lang] = useLang();
  const mobile = useNarrowViewport(760);
  const panelRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const [query, setQuery] = useState('');
  const [hiIndex, setHiIndex] = useState(-1);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);
  const [collapsedSections, setCollapsedSections] = useState<Record<string, boolean>>(() => {
    const init: Record<string, boolean> = {};
    for (const sec of customSections ?? []) {
      if (sec.collapsible && sec.defaultCollapsed) {
        const hasSelected = !!value && sec.items.some((x) => x.id === value);
        init[sec.key] = !hasSelected;
      }
    }
    return init;
  });

  // Snapshot MRU once on open so items stay deterministic while browsing.
  const [mruSnapshot] = useState<readonly AgentId[]>(() => mru ?? getAgentMru());

  const closeRef = useRef(onRequestClose);
  closeRef.current = onRequestClose;
  const closedOnceRef = useRef(false);

  const safeReturnFocus = returnFocusEl && returnFocusEl !== document.body ? returnFocusEl : null;

  const dismiss = useCallback(
    (restoreFocus: boolean) => {
      if (closedOnceRef.current) return;
      closedOnceRef.current = true;
      closeRef.current({ restoreFocus });
      if (restoreFocus && safeReturnFocus?.isConnected) {
        safeReturnFocus.focus();
        queueMicrotask(() => {
          if (safeReturnFocus.isConnected && document.activeElement === document.body) {
            safeReturnFocus.focus();
          }
        });
      }
    },
    [safeReturnFocus],
  );

  // Register Android back LIFO while open.
  useBack(true, () => {
    dismiss(true);
  });

  // Capture-phase Escape handler (IME-safe) prevents underlying modals/drawers from closing.
  useEffect(() => {
    const onEscape = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || isImeComposing(e)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      dismiss(true);
    };
    window.addEventListener('keydown', onEscape, true);
    return () => window.removeEventListener('keydown', onEscape, true);
  }, [dismiss]);

  // Compute sections & flat navigable item list.
  const view = useMemo(() => {
    void lang;
    const q = query.trim();
    if (customSections) {
      const totalAll = customSections.reduce((sum, s) => sum + s.items.length, 0);
      const showSearch = forceSearch || totalAll > (queryOpts?.mruThreshold ?? 6);
      if (q) {
        const allItems = customSections.flatMap((s) => s.items);
        const matched = allItems
          .map((item, idx) => ({ item, idx, score: scoreAgentMatch(item, q) }))
          .filter((x) => x.score >= 0)
          .sort((a, b) => (b.score !== a.score ? b.score - a.score : a.idx - b.idx))
          .map((x) => x.item);
        return {
          total: totalAll,
          showSearch,
          searching: true,
          sections: matched.length
            ? [{ key: 'search', title: t('groupSearch'), items: matched, collapsible: false }]
            : [],
          flat: matched,
        };
      }
      const sections = customSections.filter((s) => s.items.length > 0);
      const flat = sections.flatMap((s) => (s.collapsible && collapsedSections[s.key] ? [] : [...s.items]));
      return { total: totalAll, showSearch, searching: false, sections, flat };
    }

    const res = queryAgentCatalog(items, {
      ...queryOpts,
      query,
      mru: mruSnapshot,
    });
    const showSearch = forceSearch || res.showSearch;
    const sections = res.groups.map((g) => ({
      key: g.key,
      title: groupTitle(g.key),
      items: g.items,
      collapsible: false,
    }));
    return {
      total: res.total,
      showSearch,
      searching: q.length > 0,
      sections,
      flat: res.flat,
    };
  }, [customSections, collapsedSections, forceSearch, items, lang, mruSnapshot, query, queryOpts]);

  // Keep highlight index synchronized when list changes.
  useEffect(() => {
    if (!view.flat.length) {
      setHiIndex(-1);
      return;
    }
    const selIdx = value ? view.flat.findIndex((x) => x.id === value) : -1;
    setHiIndex(selIdx >= 0 ? selIdx : 0);
  }, [query, view.flat.length]); // eslint-disable-line react-hooks/exhaustive-deps

  // Focus on mount: desktop focuses search input (if shown) or dialog; mobile focuses dialog without pulling up IME keyboard.
  useEffect(() => {
    if (!mobile && view.showSearch && inputRef.current) {
      inputRef.current.focus();
    } else {
      panelRef.current?.focus();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Scroll highlighted option into view.
  useEffect(() => {
    if (hiIndex < 0) return;
    const el = panelRef.current?.querySelector<HTMLElement>(`[data-ap-idx="${hiIndex}"]`);
    el?.scrollIntoView({ block: 'nearest' });
  }, [hiIndex]);

  // Desktop viewport-clamped positioning (anchorEl preferred if connected, else point, else centered).
  useLayoutEffect(() => {
    if (mobile) return;
    const panel = panelRef.current;
    if (!panel) return;
    const place = () => {
      const size = panel.getBoundingClientRect();
      const pad = 12;
      const gap = 6;
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      let rect: { left: number; right: number; top: number; bottom: number };
      if (anchorEl?.isConnected) {
        const r = anchorEl.getBoundingClientRect();
        rect = { left: r.left, right: r.right, top: r.top, bottom: r.bottom };
      } else if (point) {
        rect = { left: point.clientX, right: point.clientX, top: point.clientY, bottom: point.clientY };
      } else {
        rect = {
          left: Math.max(pad, (vw - size.width) / 2),
          right: Math.max(pad, (vw + size.width) / 2),
          top: Math.max(pad, (vh - size.height) / 3),
          bottom: Math.max(pad, (vh - size.height) / 3),
        };
      }

      const rawLeft =
        align === 'right'
          ? rect.right - size.width
          : rect.left + size.width <= vw - pad
            ? rect.left
            : rect.right - size.width;
      const left = Math.max(pad, Math.min(rawLeft, Math.max(pad, vw - size.width - pad)));
      const spaceBelow = vh - rect.bottom - gap - pad;
      const spaceAbove = rect.top - gap - pad;
      const rawTop =
        size.height <= spaceBelow || spaceBelow >= spaceAbove
          ? rect.bottom + gap
          : rect.top - size.height - gap;
      const top = Math.max(pad, Math.min(rawTop, Math.max(pad, vh - size.height - pad)));
      setPos((old) => (old?.left === left && old.top === top ? old : { left, top }));
    };
    place();
    const ro = new ResizeObserver(place);
    ro.observe(panel);
    window.addEventListener('resize', place);
    window.addEventListener('scroll', place, true);
    return () => {
      ro.disconnect();
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', place, true);
    };
  }, [mobile, anchorEl, point, align, view.flat.length, query]);

  const choose = (item: AgentCatalogItem) => {
    dismiss(true);
    onSelect(item.id, item);
  };

  const onPanelKeyDown = (e: React.KeyboardEvent) => {
    e.stopPropagation();
    if (isImeComposing(e)) return;
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (!view.flat.length) return;
      setHiIndex((i) => (i + 1) % view.flat.length);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (!view.flat.length) return;
      setHiIndex((i) => (i <= 0 ? view.flat.length - 1 : i - 1));
    } else if (e.key === 'Home') {
      if (e.target instanceof HTMLInputElement && e.target.value) return;
      e.preventDefault();
      if (view.flat.length) setHiIndex(0);
    } else if (e.key === 'End') {
      if (e.target instanceof HTMLInputElement && e.target.value) return;
      e.preventDefault();
      if (view.flat.length) setHiIndex(view.flat.length - 1);
    } else if (e.key === 'Enter') {
      if (e.target instanceof HTMLElement && e.target.closest('button')) return;
      if (hiIndex >= 0 && view.flat[hiIndex]) {
        e.preventDefault();
        choose(view.flat[hiIndex]);
      }
    }
  };

  let runningIdx = 0;
  const searchPh =
    searchPlaceholder ??
    (view.total > 0 ? t('searchPlaceholder', { count: view.total }) : t('searchPlaceholderGeneric'));

  const body = (
    <>
      {mobile && (
        <>
          <div className="ap-sheet-handle" aria-hidden="true" />
          <div className="ap-sheet-head">
            <span className="ap-sheet-title truncate">{title || t('selectAgentTitle')}</span>
            <button
              type="button"
              className="icon-btn"
              aria-label={t('close')}
              title={t('close')}
              onClick={() => dismiss(true)}
            >
              <Icon name="x" size={15} />
            </button>
          </div>
        </>
      )}

      {view.showSearch && (
        <div className="ap-search-bar">
          <Icon name="search" size={14} />
          <input
            ref={inputRef}
            type="text"
            value={query}
            placeholder={searchPh}
            aria-label={searchPh}
            onChange={(e) => setQuery(e.target.value)}
          />
          {query ? (
            <button
              type="button"
              className="ap-search-clear"
              aria-label={t('clearSearch')}
              title={t('clearSearch')}
              onClick={() => {
                setQuery('');
                if (!mobile) inputRef.current?.focus();
              }}
            >
              <Icon name="x" size={12} />
            </button>
          ) : (
            <span className="ap-search-cnt">{view.total}</span>
          )}
        </div>
      )}

      <div className="ap-list" role="listbox" aria-label={title || t('selectAgentTitle')}>
        {view.sections.length === 0 ? (
          <div className="ap-empty">
            <span>{emptyText || t('noMatch')}</span>
            {query && (
              <button
                type="button"
                className="link-btn small"
                onClick={() => {
                  setQuery('');
                  if (!mobile) inputRef.current?.focus();
                }}
              >
                {t('clearSearch')}
              </button>
            )}
          </div>
        ) : (
          view.sections.map((sec) => {
            const isCollapsed = !!sec.collapsible && !!collapsedSections[sec.key];
            return (
              <div key={sec.key}>
                {sec.collapsible ? (
                  <button
                    type="button"
                    className="ap-collapse-btn"
                    aria-expanded={!isCollapsed}
                    onClick={() =>
                      setCollapsedSections((prev) => ({ ...prev, [sec.key]: !prev[sec.key] }))
                    }
                  >
                    <span>{sec.title}</span>
                    <span className={`ap-chev ${isCollapsed ? '' : 'open'}`}>
                      <Icon name="chevron" size={12} />
                    </span>
                  </button>
                ) : (
                  (view.sections.length > 1 || view.searching || sec.key === 'recent') && (
                    <div className="ap-group-hd">
                      <span>{sec.title}</span>
                      <span className="ap-group-cnt">{sec.items.length}</span>
                    </div>
                  )
                )}
                {!isCollapsed &&
                  sec.items.map((item) => {
                    const idx = runningIdx++;
                    const active = item.id === value;
                    const hi = idx === hiIndex;
                    const sub = renderSub?.(item);
                    const badge = renderBadge?.(item);
                    const badgeTool = item.custom ? 'acp' : item.id;
                    return (
                      <button
                        key={`${sec.key}:${item.id}`}
                        type="button"
                        role="option"
                        aria-selected={active}
                        data-ap-idx={idx}
                        data-agent-id={item.id}
                        className={`ap-item${active ? ' is-active' : ''}${hi ? ' is-hi' : ''}${!item.available && !item.custom ? ' is-muted' : ''}`}
                        onMouseMove={() => {
                          if (hiIndex !== idx) setHiIndex(idx);
                        }}
                        onClick={() => choose(item)}
                      >
                        <ToolBadge tool={badgeTool} size={mobile ? 20 : 18} label={item.displayName} color={item.color} />
                        <span className="ap-item-main">
                          <span className="ap-item-name truncate">{item.displayName}</span>
                          {sub && <span className="ap-item-sub truncate">{sub}</span>}
                        </span>
                        {badge}
                        {!badge && item.custom && <span className="ap-badge">{t('acpBadge')}</span>}
                        {active && (
                          <span className="ap-check" aria-hidden="true">
                            <Icon name="check" size={13} />
                          </span>
                        )}
                      </button>
                    );
                  })}
              </div>
            );
          })
        )}
      </div>

      {footerNote && <div className="ap-footer-note">{footerNote}</div>}

      {footerActions && footerActions.length > 0 && (
        <div className="ap-footer">
          {footerActions.map((act) => (
            <button
              key={act.key}
              type="button"
              data-ap-footer="1"
              className="ap-footer-btn"
              disabled={act.disabled}
              onClick={() => {
                dismiss(false);
                act.run();
              }}
            >
              {act.icon && <Icon name={act.icon} size={13} />}
              <span className="truncate">{act.label}</span>
            </button>
          ))}
        </div>
      )}
    </>
  );

  return createPortal(
    <div
      className={mobile ? 'ap-sheet-bg' : 'ap-scrim'}
      onMouseDown={(e) => {
        e.stopPropagation();
        dismiss(false);
      }}
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => e.stopPropagation()}
      onContextMenu={(e) => {
        e.preventDefault();
        e.stopPropagation();
        dismiss(false);
      }}
    >
      <div
        ref={panelRef}
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-label={title || t('selectAgentTitle')}
        data-agent-picker=""
        className={mobile ? 'ap-sheet' : 'ap-popover'}
        style={
          mobile
            ? undefined
            : { left: pos?.left ?? 0, top: pos?.top ?? 0, visibility: pos ? 'visible' : 'hidden' }
        }
        onMouseDown={(e) => e.stopPropagation()}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={onPanelKeyDown}
      >
        {body}
      </div>
    </div>,
    document.body,
  );
}

/** Mounted once inside `<Overlays />` to serve imperative `openAgentPicker()` calls. */
export function AgentPickerHost() {
  const req = useImperativePicker();
  if (!req) return null;
  const { opts } = req;
  return (
    <AgentPickerOverlay
      key={req.id}
      {...opts}
      onRequestClose={() => {
        if (activeImperative?.id === req.id) {
          closeAgentPicker();
        }
      }}
    />
  );
}

/** Declarative AgentPicker with customizable trigger button, desktop popover, and mobile bottom sheet. */
export function AgentPicker({
  items,
  value,
  onSelect,
  queryOpts,
  mru,
  forceSearch,
  title,
  searchPlaceholder,
  emptyText,
  footerActions,
  footerNote,
  renderBadge,
  renderSub,
  customSections,
  align = 'left',
  disabled = false,
  triggerClassName,
  triggerTitle,
  triggerAriaLabel,
  placeholder,
  renderTrigger,
}: AgentPickerProps) {
  useLang();
  const [open, setOpen] = useState(false);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const selected = useMemo(
    () => (value ? items.find((x) => x.id === value) : undefined),
    [items, value],
  );

  const toggle = useCallback(() => {
    if (disabled) return;
    setOpen((prev) => {
      if (!prev) closeMenu();
      return !prev;
    });
  }, [disabled]);

  useEffect(() => {
    if (disabled && open) setOpen(false);
  }, [disabled, open]);

  return (
    <>
      {renderTrigger ? (
        renderTrigger({ open, toggle, ref: triggerRef, selected })
      ) : (
        <button
          ref={triggerRef}
          type="button"
          className={`ap-trigger${open ? ' is-open' : ''}${triggerClassName ? ` ${triggerClassName}` : ''}`}
          disabled={disabled}
          aria-expanded={open}
          aria-haspopup="dialog"
          aria-label={triggerAriaLabel}
          title={triggerTitle ?? selected?.displayName}
          onClick={toggle}
        >
          {selected && (
            <ToolBadge
              tool={selected.custom ? 'acp' : selected.id}
              size={15}
              label={selected.displayName}
              color={selected.color}
            />
          )}
          <span className="truncate">{selected?.displayName ?? placeholder ?? t('selectAgentTitle')}</span>
          <Icon name="down" size={11} />
        </button>
      )}
      {open && (
        <AgentPickerOverlay
          items={items}
          value={value}
          onSelect={onSelect}
          queryOpts={queryOpts}
          mru={mru}
          forceSearch={forceSearch}
          title={title}
          searchPlaceholder={searchPlaceholder}
          emptyText={emptyText}
          footerActions={footerActions}
          footerNote={footerNote}
          renderBadge={renderBadge}
          renderSub={renderSub}
          customSections={customSections}
          align={align}
          anchorEl={triggerRef.current}
          returnFocusEl={triggerRef.current}
          onRequestClose={() => setOpen(false)}
        />
      )}
    </>
  );
}
