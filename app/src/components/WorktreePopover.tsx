import { useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { normDirPath, type SessionInfo } from '../types';
import { basename, isMobile, shortPath } from '../util';
import {
  buildSessionByDir,
  formatWorktreeTail,
  partitionBaseBranches,
  partitionExistingWorktrees,
  type WorktreeChoice,
} from '../worktreePickerModel';
import { measureWorktreePopoverLayout, type WorktreePopoverSide } from '../worktreePopoverPos';
import type { BranchEntry, WorktreeEntry } from './GitOpsDialogs';
import { Icon } from './Icon';

const tx = getT('newSession');

type PickerTab = 'new' | 'existing';

type SelectableItem =
  | { kind: 'branch'; key: string; name: string }
  | { kind: 'existing'; key: string; entry: WorktreeEntry; label: string };

function readViewport(): { width: number; height: number } | null {
  if (typeof window === 'undefined') return null;
  return { width: window.innerWidth, height: window.innerHeight };
}

function isSamePopoverStyle(a: CSSProperties | null, b: CSSProperties): boolean {
  if (!a) return false;
  const aEmpty = Object.keys(a).length === 0;
  const bEmpty = Object.keys(b).length === 0;
  if (aEmpty || bEmpty) return aEmpty && bEmpty;
  return (
    a.left === b.left &&
    a.top === b.top &&
    a.bottom === b.bottom &&
    a.width === b.width &&
    a.height === b.height &&
    a.maxHeight === b.maxHeight
  );
}

/**
 * Proposal A Worktree selector popover for NewSession and Overview QuickStart:
 * - Reuses `.wp-bw-*` styling from FilePanel's BranchWorktreePopover for consistent light/dark design.
 * - Pinned Main Dir quick card + New/Existing underline tabs + search + inline custom branch footer.
 */
export function WorktreePopover({
  anchor,
  home,
  currentBranch,
  defaultBranch,
  detachedHead = false,
  detachedSha = null,
  hasCommits = true,
  busyInMain,
  choice,
  branches,
  branchesLoading,
  existingWorktrees,
  detailsLoading,
  hostSessions,
  onOpenTab,
  onSelect,
  onClose,
}: {
  anchor: HTMLElement;
  home?: string;
  currentBranch: string;
  defaultBranch?: string | null;
  detachedHead?: boolean;
  detachedSha?: string | null;
  hasCommits?: boolean;
  busyInMain: boolean;
  choice: WorktreeChoice;
  branches: BranchEntry[];
  branchesLoading: boolean;
  existingWorktrees: WorktreeEntry[];
  detailsLoading: boolean;
  hostSessions: SessionInfo[];
  onOpenTab: (tab: PickerTab) => void;
  onSelect: (choice: WorktreeChoice) => void;
  onClose: () => void;
}) {
  const [, lang] = useLang();
  useBack(true, onClose);

  const popRef = useRef<HTMLDivElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const navMode = useRef<'key' | 'mouse'>('key');
  const lockedSideRef = useRef<WorktreePopoverSide | null>(null);
  const prevAnchorRef = useRef<HTMLElement | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  const [tab, setTab] = useState<PickerTab>(() => (choice.kind === 'existing' ? 'existing' : 'new'));
  const [q, setQ] = useState('');
  const [tempOpen, setTempOpen] = useState(false);
  const [mergedOpen, setMergedOpen] = useState(false);
  const [sel, setSel] = useState(-1);
  // Pure Render 1 layout initialization (never mutates refs during render).
  const [pos, setPos] = useState<CSSProperties | null>(
    () => measureWorktreePopoverLayout(anchor, readViewport(), null).style,
  );
  const committedCustom = choice.kind === 'new' ? (choice.branch ?? '') : '';
  const [customBranch, setCustomBranch] = useState(committedCustom);

  useEffect(() => {
    setCustomBranch(committedCustom);
  }, [committedCustom]);

  useEffect(() => {
    onOpenTab(tab);
  }, [tab, onOpenTab]);

  useEffect(() => {
    if (isMobile()) return;
    const raf = requestAnimationFrame(() => searchRef.current?.focus({ preventScroll: true }));
    return () => cancelAnimationFrame(raf);
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      onCloseRef.current();
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, []);

  useLayoutEffect(() => {
    if (prevAnchorRef.current !== anchor) {
      prevAnchorRef.current = anchor;
      lockedSideRef.current = null;
    }
    const place = () => {
      const measured = measureWorktreePopoverLayout(anchor, readViewport(), lockedSideRef.current);
      if (!measured.style) return;
      lockedSideRef.current = measured.side;
      const next = measured.style;
      setPos((old) => (isSamePopoverStyle(old, next) ? old : next));
    };
    place();

    const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(place) : null;
    if (ro) {
      const targets = new Set<Element>([anchor]);
      if (anchor.parentElement) targets.add(anchor.parentElement);
      for (const sel of ['.ns-chips', '.ns-center', '.page.ns-page', '.main', '.app-body']) {
        const ancestor = anchor.closest(sel);
        if (ancestor) targets.add(ancestor);
      }
      for (const el of targets) ro.observe(el);
    }

    const onScroll = (e: Event) => {
      const t = e.target;
      if (t === document || t === window || (t instanceof Node && t.contains(anchor))) {
        place();
      }
    };
    window.addEventListener('resize', place);
    window.addEventListener('scroll', onScroll, { capture: true, passive: true });
    return () => {
      ro?.disconnect();
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [anchor]);

  const sessionByDir = useMemo(() => buildSessionByDir(hostSessions), [hostSessions]);
  const term = q.trim();
  const showTemp = tempOpen || !!term;
  const showMerged = mergedOpen || !!term;

  const branchGroups = useMemo(
    () =>
      partitionBaseBranches({
        branches,
        currentBranch,
        defaultBranch,
        existingWorktrees,
        query: q,
        detachedHead,
        detachedSha,
        hasCommits,
      }),
    [branches, currentBranch, defaultBranch, existingWorktrees, q, detachedHead, detachedSha, hasCommits],
  );

  const wtGroups = useMemo(
    () =>
      partitionExistingWorktrees({
        existingWorktrees,
        sessionByDir,
        query: q,
      }),
    [existingWorktrees, sessionByDir, q],
  );

  const selectable: SelectableItem[] = useMemo(() => {
    if (tab === 'new') {
      const list = showTemp ? [...branchGroups.primary, ...branchGroups.tempOccupied] : branchGroups.primary;
      return list.map((b) => ({ kind: 'branch', key: `br:${b.name}`, name: b.name }));
    }
    const list = showMerged ? [...wtGroups.active, ...wtGroups.merged] : wtGroups.active;
    return list.map((w) => ({
      kind: 'existing',
      key: `wt:${w.path}`,
      entry: w,
      label: w.branch || basename(w.path),
    }));
  }, [tab, showTemp, showMerged, branchGroups, wtGroups]);

  useEffect(() => {
    navMode.current = 'key';
    setSel(term && selectable.length > 0 ? 0 : -1);
    // Reset only on search query or tab switch; async item updates reconcile below without clearing mouse hover.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [term, tab]);

  useEffect(() => {
    setSel((cur) => {
      if (selectable.length === 0) return -1;
      if (cur >= selectable.length) return selectable.length - 1;
      if (term && cur < 0) return 0;
      return cur;
    });
  }, [selectable.length, term]);

  useEffect(() => {
    if (sel < 0 || navMode.current !== 'key') return;
    const list = listRef.current;
    const item = list?.querySelector<HTMLElement>(`[data-wt-idx="${sel}"]`);
    if (!list || !item) return;
    const lr = list.getBoundingClientRect();
    const ir = item.getBoundingClientRect();
    if (ir.top < lr.top) {
      list.scrollTop -= lr.top - ir.top;
    } else if (ir.bottom > lr.bottom) {
      list.scrollTop += ir.bottom - lr.bottom;
    }
  }, [sel]);

  const indexOfKey = (key: string) => selectable.findIndex((item) => item.key === key);

  const pickBranch = (baseName: string) => {
    const custom = customBranch.trim();
    onSelect({ kind: 'new', base: baseName, ...(custom ? { branch: custom } : {}) });
    onClose();
  };

  const applyCustomOnly = () => {
    const custom = customBranch.trim();
    const activeBase = choice.kind === 'new' && choice.base ? choice.base : currentBranch;
    onSelect({ kind: 'new', base: activeBase, ...(custom ? { branch: custom } : {}) });
    onClose();
  };

  const triggerItem = (item: SelectableItem) => {
    if (item.kind === 'branch') {
      pickBranch(item.name);
      return;
    }
    onSelect({ kind: 'existing', path: item.entry.path, branch: item.label });
    onClose();
  };

  const formatWtStats = (w: WorktreeEntry) => {
    const parts: string[] = [];
    const dirty = w.dirtyCount ?? 0;
    if (dirty > 0) parts.push(tx('wtStatDirty', { n: dirty }));
    if ((w.ahead ?? 0) > 0) parts.push(`↑${w.ahead}`);
    else if (!w.upstream && (w.aheadBase ?? 0) > 0) parts.push(`↑${w.aheadBase}`);
    if ((w.behind ?? 0) > 0) parts.push(`↓${w.behind}`);
    if (parts.length > 0) return parts.join(' ');
    if (w.dirtyCount === 0 && !w.prunable) return tx('wtStatClean');
    return '';
  };

  const dirtyCustom = customBranch.trim() !== committedCustom;
  const formatBranchLabel = (name: string) => (name === 'HEAD' && detachedHead && detachedSha ? `HEAD@${detachedSha}` : name);
  const hasLoadedBranches = branches.length > 0;
  const showInlineBranchesLoading = branchesLoading && !hasLoadedBranches;
  const showHeaderBranchesSpinner = branchesLoading && hasLoadedBranches;
  const needsInitialDetails = existingWorktrees.some(
    (w) => !w.isMain && !w.bare && !w.prunable && w.dirtyCount === undefined,
  );
  const showInlineDetailsLoading = detailsLoading && needsInitialDetails && wtGroups.totalCount > 0;
  void lang;

  const renderBranchRow = (b: BranchEntry) => {
    const idx = indexOfKey(`br:${b.name}`);
    const active = choice.kind === 'new' && choice.base === b.name;
    const isCurrent = b.name === currentBranch;
    const isDefault = !!defaultBranch && b.name === defaultBranch && !isCurrent;
    const displayName = formatBranchLabel(b.name);
    const syncText = [b.ahead ? `↑${b.ahead}` : '', b.behind ? `↓${b.behind}` : ''].filter(Boolean).join(' ');
    return (
      <div
        key={b.name}
        data-wt-idx={idx}
        role="button"
        tabIndex={0}
        className={`wp-bw-item ${active ? 'current-pin' : ''} ${sel === idx ? 'sel' : ''}`}
        title={displayName}
        onMouseMove={() => {
          if (idx >= 0 && sel !== idx) {
            navMode.current = 'mouse';
            setSel(idx);
          }
        }}
        onClick={() => pickBranch(b.name)}
        onKeyDown={(e) => {
          if (e.key === 'Enter') pickBranch(b.name);
        }}
      >
        <Icon name="git-branch" size={13} />
        <div className="wp-bw-line1 grow">
          <span className="wp-bw-name mono truncate">{displayName}</span>
          {isCurrent && <span className="wp-bw-quiet-tag">{tx('wtTagCurrent')}</span>}
          {isDefault && <span className="wp-bw-quiet-tag">{tx('wtTagDefault')}</span>}
        </div>
        <div className="wp-bw-right">
          {isCurrent && <span className="wp-bw-quiet-tag ok">{tx('menuRecommended')}</span>}
          {syncText && <span className="wp-bw-stat mono">{syncText}</span>}
          {active && (
            <span className="wp-bw-check">
              <Icon name="check" size={13} />
            </span>
          )}
        </div>
      </div>
    );
  };

  const renderExistingRow = (w: WorktreeEntry) => {
    const idx = indexOfKey(`wt:${w.path}`);
    const label = w.branch || basename(w.path);
    const active = choice.kind === 'existing' && normDirPath(choice.path) === normDirPath(w.path);
    const sess = sessionByDir.get(normDirPath(w.path));
    const tail = formatWorktreeTail(w.path);
    const stats = formatWtStats(w);
    const subText = sess ? (sess.title ? `${sess.title} · ${tail}` : tail) : tail;

    return (
      <div
        key={w.path}
        data-wt-idx={idx}
        role="button"
        tabIndex={0}
        className={`wp-bw-item wt-pick-wt-row ${w.merged || w.prunable ? 'muted-row' : ''} ${active ? 'current-pin' : ''} ${sel === idx ? 'sel' : ''}`}
        title={shortPath(w.path, home)}
        onMouseMove={() => {
          if (idx >= 0 && sel !== idx) {
            navMode.current = 'mouse';
            setSel(idx);
          }
        }}
        onClick={() => {
          onSelect({ kind: 'existing', path: w.path, branch: label });
          onClose();
        }}
        onKeyDown={(e) => {
          if (e.key === 'Enter') {
            onSelect({ kind: 'existing', path: w.path, branch: label });
            onClose();
          }
        }}
      >
        <Icon name="git-worktree" size={14} />
        <div className="wp-bw-main">
          <div className="wp-bw-line1">
            <span className="wp-bw-name mono truncate">{label}</span>
            {w.prunable && <span className="wp-bw-quiet-tag">{tx('wtTagMissing')}</span>}
          </div>
          <div className="wp-bw-sub">
            {sess && <span className={`wp-bw-dot ${sess.running ? 'running' : 'idle'}`} />}
            <span className={`truncate ${sess ? '' : 'mono'}`}>{subText}</span>
          </div>
        </div>
        <div className="wp-bw-right">
          {stats && <span className="wp-bw-stat mono">{stats}</span>}
          {active && (
            <span className="wp-bw-check">
              <Icon name="check" size={13} />
            </span>
          )}
        </div>
      </div>
    );
  };

  return createPortal(
    <div className="wp-bw-scrim" onMouseDown={onClose}>
      <div
        ref={popRef}
        className="wp-bw-pop wt-pick-pop"
        role="dialog"
        aria-label={tx('wtPickerAriaLabel')}
        style={pos ?? { visibility: 'hidden' }}
        onMouseDown={(e) => e.stopPropagation()}
      >
        {/* Zone 1: Pinned Main Directory shortcut */}
        <button
          type="button"
          className={`wt-pick-main ${choice.kind === 'main' ? 'current-pin' : ''}`}
          onClick={() => {
            onSelect({ kind: 'main' });
            onClose();
          }}
        >
          <Icon name="home" size={14} />
          <span className="wt-pick-main-label">{tx('mainDirectory')}</span>
          <span className="wp-bw-quiet-tag mono truncate">{formatBranchLabel(currentBranch)}</span>
          <span className="wp-bw-right">
            {busyInMain && (
              <span className="wt-pick-busy">
                <span className="wp-bw-dot running" />
                <span>{tx('menuMainBusyHint')}</span>
              </span>
            )}
            {choice.kind === 'main' && (
              <span className="wp-bw-check">
                <Icon name="check" size={13} />
              </span>
            )}
          </span>
        </button>

        {/* Zone 2: Underline Tabs */}
        <div className="wp-bw-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'new'}
            className={`wp-bw-tab ${tab === 'new' ? 'active' : ''}`}
            onClick={() => setTab('new')}
          >
            <span>{tx('wtTabNew')}</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'existing'}
            className={`wp-bw-tab ${tab === 'existing' ? 'active' : ''}`}
            onClick={() => setTab('existing')}
          >
            <span>{tx('wtTabExisting')}</span>
            <span className="wp-bw-tab-cnt">{wtGroups.totalCount}</span>
          </button>
        </div>

        {/* Zone 3: Instant Search */}
        <div className="wp-bw-search">
          <Icon name="search" size={13} />
          <input
            ref={searchRef}
            value={q}
            placeholder={tab === 'new' ? tx('wtSearchBranchPlaceholder') : tx('wtSearchExistingPlaceholder')}
            aria-label={tab === 'new' ? tx('wtSearchBranchPlaceholder') : tx('wtSearchExistingPlaceholder')}
            onChange={(e) => setQ(e.target.value)}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing || e.keyCode === 229) return;
              if (e.key === 'Escape') {
                e.preventDefault();
                onClose();
                return;
              }
              if (!selectable.length) return;
              if (e.key === 'ArrowDown') {
                e.preventDefault();
                navMode.current = 'key';
                setSel((cur) => (cur + 1) % selectable.length);
              } else if (e.key === 'ArrowUp') {
                e.preventDefault();
                navMode.current = 'key';
                setSel((cur) => (cur <= 0 ? selectable.length - 1 : cur - 1));
              } else if (e.key === 'Enter' && sel >= 0 && sel < selectable.length) {
                e.preventDefault();
                triggerItem(selectable[sel]);
              }
            }}
          />
          {q && (
            <button
              type="button"
              className="icon-btn"
              title={tx('wtClearSearch')}
              aria-label={tx('wtClearSearch')}
              onClick={() => {
                setQ('');
                searchRef.current?.focus({ preventScroll: true });
              }}
            >
              <Icon name="x" size={12} />
            </button>
          )}
        </div>

        {/* Zone 4: Scrollable List */}
        <div className="wp-bw-list" ref={listRef}>
          {tab === 'new' ? (
            <>
              <div className="wt-pick-sec">
                <span>{tx('wtSelectBaseBranch')}</span>
                <span className="wt-pick-sec-meta">
                  {showHeaderBranchesSpinner && <span className="spinner mini" aria-hidden="true" />}
                  <span>{branchGroups.totalCount}</span>
                </span>
              </div>
              {branchGroups.primary.map(renderBranchRow)}
              {showInlineBranchesLoading && (
                <div className="wt-pick-loading-inline">
                  <span className="spinner mini" />
                  <span>{tx('wtLoadingBranches')}</span>
                </div>
              )}
              {branchGroups.tempOccupied.length > 0 && (
                <>
                  {branchGroups.primary.length > 0 && <div className="wp-bw-sep" />}
                  <div className="wp-bw-merged-head">
                    <button
                      type="button"
                      className="wp-bw-merged-toggle"
                      aria-expanded={showTemp}
                      onClick={() => setTempOpen((v) => !v)}
                    >
                      <span className={`chev ${showTemp ? 'open' : ''}`}>
                        <Icon name="chevron" size={12} />
                      </span>
                      <span>{tx('wtTempBranchesGroup', { count: branchGroups.tempOccupied.length })}</span>
                    </button>
                  </div>
                  {showTemp && branchGroups.tempOccupied.map(renderBranchRow)}
                </>
              )}
              {!showInlineBranchesLoading && branchGroups.primary.length === 0 && branchGroups.tempOccupied.length === 0 && (
                <div className="wp-bw-empty">{tx('wtNoMatchingBranches')}</div>
              )}
            </>
          ) : (
            <>
              {wtGroups.active.map(renderExistingRow)}
              {wtGroups.merged.length > 0 && (
                <>
                  {wtGroups.active.length > 0 && <div className="wp-bw-sep" />}
                  <div className="wp-bw-merged-head">
                    <button
                      type="button"
                      className="wp-bw-merged-toggle"
                      aria-expanded={showMerged}
                      onClick={() => setMergedOpen((v) => !v)}
                    >
                      <span className={`chev ${showMerged ? 'open' : ''}`}>
                        <Icon name="chevron" size={12} />
                      </span>
                      <span>{tx('wtMergedGroup', { count: wtGroups.merged.length })}</span>
                    </button>
                  </div>
                  {showMerged && wtGroups.merged.map(renderExistingRow)}
                </>
              )}
              {wtGroups.active.length === 0 && wtGroups.merged.length === 0 && (
                <div className="wp-bw-empty">
                  {existingWorktrees.length === 0 ? tx('wtNoExisting') : tx('wtNoMatchingWorktrees')}
                </div>
              )}
              {showInlineDetailsLoading && (
                <div className="wt-pick-loading-inline">
                  <span className="spinner mini" />
                  <span>{tx('wtLoadingDetails')}</span>
                </div>
              )}
            </>
          )}
        </div>

        {/* Zone 5: Inline Custom Branch Name Footer (New tab) */}
        {tab === 'new' && (
          <div className="wt-pick-foot">
            <div className="wt-pick-foot-box">
              <Icon name="edit" size={12} />
              <input
                value={customBranch}
                placeholder={tx('wtCustomBranchInlinePlaceholder')}
                aria-label={tx('wtCustomBranchInlinePlaceholder')}
                onChange={(e) => setCustomBranch(e.target.value)}
                onKeyDown={(e) => {
                  if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    applyCustomOnly();
                  } else if (e.key === 'Escape') {
                    e.preventDefault();
                    onClose();
                  }
                }}
              />
              {customBranch && (
                <button
                  type="button"
                  className="icon-btn"
                  title={tx('wtClearSearch')}
                  aria-label={tx('wtClearSearch')}
                  onClick={() => setCustomBranch('')}
                >
                  <Icon name="x" size={11} />
                </button>
              )}
              {dirtyCustom && (
                <button type="button" className="wt-pick-foot-apply" onClick={applyCustomOnly}>
                  {tx('wtApplyCustomBranch')}
                </button>
              )}
            </div>
          </div>
        )}
      </div>
    </div>,
    document.body,
  );
}
