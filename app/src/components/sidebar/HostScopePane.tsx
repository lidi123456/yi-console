import { useEffect, useMemo, useRef, useState, type DragEvent, type ReactNode } from 'react';
import { useBack } from '../../back';
import { getT, trErr } from '../../i18n';
import { hubCall } from '../../transport';
import {
  errorToast,
  navigate,
  openNewSession,
  setState,
  toast,
  updateSidebarOrder,
  useStore,
  type HostEntry,
} from '../../store';
import { buildHostMessageMatches, useSessionContentSearch } from '../../sessionContentSearch';
import { isSideChatSession, normDirPath, sessionProjectDir, type SessionInfo } from '../../types';
import { basename, fuzzyScore, lsGet, lsSet } from '../../util';
import { openMenu } from '../Overlay';
import { openBrowserProfileModal } from '../BrowserProfileModal';
import { dirWorkspaceSessions, isFoldedOldSession, type BatchDeleteRule } from '../../sessionBatchDelete';
import { SidebarBatchPane } from '../SidebarBatchPane';
import { Icon, StatusSpinner } from '../Icon';
import { MOD } from '../Palette';
import { sideActiveStatus, unseenTurn, useSeenVersion } from '../../overview';
import { isSessionUnread, pickGroupSummary, type GroupSummaryKind } from '../../sidebarStatus';
import { matchesHostStatusFilter, type HostStatusFilter } from '../../sidebarRail';
import {
  EMPTY_SIDEBAR_ORDER,
  buildDirectoryVisualItems,
  buildFullDirOrderKeys,
  buildOrderedDirGroups,
  buildRecentDirGroups,
  compareRecentDesc,
  hasCustomDirOrder,
  isSidebarOrderEmpty,
  moveDirectorySubsetByStep,
  moveDirectoryVisualItemByStep,
  moveIdByStep,
  reorderDirectorySubset,
  reorderDirectoryVisualItems,
  reorderFlatIds,
  reorderSubsequenceSlots,
  sortSessionsByOrder,
} from '../../sidebarOrder';
import {
  GroupSummaryMark,
  SIDEBAR_DRAG_MIME,
  buildTouchReorderItems,
  hostMetaSubtitle,
  listed,
  summarizeActiveSides,
  type RowDragBind,
  type SidebarDrag,
  type SidebarDropTarget,
} from './helpers';
import { dirMenu, hostMenu } from './menus';
import { setSidePrefs, setSideSort, useSidePrefs, useSlowClock } from './prefs';
import { MessageMatchSessionRow, OldList, SessionRow, type SessionRowProps } from './rows';

const tx = getT('sidebar');

/** Single-host contextual drawer pane: scope header, search, 3-way status filter, and session tree. */
export function HostScopePane({
  h,
  filter,
  onFilterChange,
  onSearchMessages,
  statusTab,
  onStatusTabChange,
  searchMessagesRow,
  onOpenWorktreeSpace,
  renderWorktreeTermPill,
  renderWorktreeMemberRow,
}: {
  h: HostEntry;
  filter: string;
  onFilterChange: (v: string) => void;
  onSearchMessages: () => void;
  statusTab: HostStatusFilter;
  onStatusTabChange: (t: HostStatusFilter) => void;
  searchMessagesRow: ReactNode;
  onOpenWorktreeSpace: (hostId: string) => void;
  renderWorktreeTermPill: (liveTerms: number) => ReactNode;
  renderWorktreeMemberRow: (props: Omit<SessionRowProps, 'hideWorktreeSub'>) => ReactNode;
}) {
  const id = h.config.id;
  const sessions = useStore((s) => s.sessions[id]);
  const sidebarOrder = useStore((s) => s.sidebarOrder[id]) ?? EMPTY_SIDEBAR_ORDER;
  const view = useStore((s) => s.view);
  const seenV = useSeenVersion();
  const [showOld, setShowOld] = useState<string[]>([]);
  const toggleOld = (k: string) => setShowOld((v) => (v.includes(k) ? v.filter((x) => x !== k) : [...v, k]));
  const { layout, sort, staleDays } = useSidePrefs();
  const isCustomSort = sort === 'custom';
  const now = useSlowClock();
  const [folded, setFolded] = useState<string[]>(() => lsGet(`fold-dirs-${id}`, []));
  const [foldedWt, setFoldedWt] = useState<string[]>(() => lsGet(`fold-wt-${id}`, []));
  const [foldWeb, setFoldWeb] = useState<boolean>(() => lsGet(`fold-web-${id}`, false));
  const [batchCwd, setBatchCwd] = useState<string | null>(null);
  const [batchSelected, setBatchSelected] = useState<Set<string>>(() => new Set());
  const [batchPreset, setBatchPreset] = useState<BatchDeleteRule | 'none' | ''>('');

  const exitBatch = () => {
    setBatchCwd(null);
    setBatchSelected(new Set());
    setBatchPreset('');
  };

  useBack(!!batchCwd, exitBatch);

  // Direct drag-and-drop state (no grip handle; strict per-scope isolation; click-vs-drag guard)
  const dragRef = useRef<SidebarDrag | null>(null);
  const suppressClickUntilRef = useRef(0);
  const [dragging, setDragging] = useState<SidebarDrag | null>(null);
  const [dropTarget, setDropTarget] = useState<SidebarDropTarget | null>(null);

  const clearDrag = () => {
    if (dragRef.current) suppressClickUntilRef.current = Date.now() + 180;
    dragRef.current = null;
    setDragging(null);
    setDropTarget(null);
  };

  const shouldSuppressClick = () => Date.now() < suppressClickUntilRef.current;

  useEffect(() => {
    setFolded(lsGet(`fold-dirs-${id}`, []));
    setFoldedWt(lsGet(`fold-wt-${id}`, []));
    setFoldWeb(lsGet(`fold-web-${id}`, false));
    setShowOld([]);
    dragRef.current = null;
    setDragging(null);
    setDropTarget(null);
    exitBatch();
  }, [id]);

  useEffect(() => {
    if (!batchCwd) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.key !== 'Escape' || e.isComposing || e.keyCode === 229) return;
      if (document.querySelector('.modal-bg, .dlg-bg, .ctx-menu, .palette-scrim, .qo-scrim, .lightbox')) return;
      const el = (e.target instanceof HTMLElement ? e.target : document.activeElement) as HTMLElement | null;
      if (el) {
        if (el.closest('.xterm, .cm-editor, textarea, [contenteditable="true"]')) return;
        const input = el.closest('input');
        if (input && input.type !== 'checkbox' && input.type !== 'radio' && input.type !== 'button') return;
      }
      e.preventDefault();
      exitBatch();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [batchCwd]);

  useEffect(() => {
    if (!batchCwd) return;
    const dirList = dirWorkspaceSessions(sessions ?? [], batchCwd);
    if (dirList.length === 0) {
      exitBatch();
      return;
    }
    const valid = new Set(dirList.map((s) => s.id));
    setBatchSelected((prev) => {
      let changed = false;
      for (const sid of prev) {
        if (!valid.has(sid)) {
          changed = true;
          break;
        }
      }
      if (!changed) return prev;
      const next = new Set<string>();
      for (const sid of prev) if (valid.has(sid)) next.add(sid);
      return next;
    });
  }, [batchCwd, sessions]);

  useEffect(() => {
    dragRef.current = null;
    setDragging(null);
    setDropTarget(null);
  }, [layout, sort]);

  const toggleWtFold = (k: string) => {
    const next = foldedWt.includes(k) ? foldedWt.filter((x) => x !== k) : [...foldedWt, k];
    lsSet(`fold-wt-${id}`, next);
    setFoldedWt(next);
  };
  const toggleFoldWeb = () => {
    const next = !foldWeb;
    lsSet(`fold-web-${id}`, next);
    setFoldWeb(next);
  };
  const isDirFolded = (dirKey: string, cwd: string) => folded.includes(dirKey) || folded.includes(cwd);
  const fold = (dirKey: string, cwd: string) => {
    const currently = isDirFolded(dirKey, cwd);
    const next = currently
      ? folded.filter((x) => x !== dirKey && x !== cwd)
      : [...folded, dirKey];
    lsSet(`fold-dirs-${id}`, next);
    setFolded(next);
  };
  const setAllFolded = (next: string[]) => {
    lsSet(`fold-dirs-${id}`, next);
    setFolded(next);
  };
  const connected = h.status.status === 'connected';
  const enterBatch = (cwd: string, initialIds: readonly string[] = []) => {
    if (!connected) return;
    setBatchCwd(cwd);
    setBatchSelected(new Set(initialIds));
    setBatchPreset('');
  };
  const selectMultipleFor = (s: SessionInfo): (() => void) | undefined => {
    if (!connected || s.tool === 'browser') return undefined;
    return () => enterBatch(sessionProjectDir(s), [s.id]);
  };
  useEffect(() => {
    if (!connected && batchCwd) exitBatch();
  }, [connected, batchCwd]);
  const isActive = (s: SessionInfo) => view.kind === 'session' && view.hostId === id && view.sessionId === s.id;
  const activeSid = view.kind === 'session' && view.hostId === id ? view.sessionId : null;

  const q = filter.trim();
  const { pinned, browsers, fullBrowserIds, groups, fullDirKeys, flat, fullFlatIds, sideByParent, counts, matchedIds } = useMemo(() => {
    const sideByParent = new Map<string, SessionInfo[]>();
    for (const s of sessions ?? []) {
      if (!isSideChatSession(s)) continue;
      let list = sideByParent.get(s.parentId!);
      if (!list) sideByParent.set(s.parentId!, (list = []));
      list.push(s);
    }

    const base = (sessions ?? []).filter(listed);
    let runningCnt = 0;
    let pendingCnt = 0;
    const matched: SessionInfo[] = [];

    for (const s of base) {
      const sideCls = summarizeActiveSides(id, sideByParent.get(s.id), now).cls;
      const unseen = unseenTurn(id, s);
      const act = activeSid === s.id;
      if (matchesHostStatusFilter(s, 'running', { unseen, active: act, sideSummary: sideCls, now })) runningCnt++;
      if (matchesHostStatusFilter(s, 'pending', { unseen, active: act, sideSummary: sideCls, now })) pendingCnt++;

      if (!matchesHostStatusFilter(s, statusTab, { unseen, active: act, sideSummary: sideCls, now })) continue;
      if (
        q &&
        fuzzyScore(
          `${s.title} ${sessionProjectDir(s)} ${s.worktree?.branch ?? ''} ${s.browser?.profileName ?? ''} ${(s.browser?.tabs ?? []).map((t) => `${t.title} ${t.url}`).join(' ')}`,
          q,
        ) < 0
      ) {
        continue;
      }
      matched.push(s);
    }

    // Pinned, browsers, directory groups, and flat list all follow the chosen sort mode (`recent` vs `custom`).
    const pinnedRaw = matched.filter((s) => s.pinned);
    const pinned = isCustomSort
      ? sortSessionsByOrder(pinnedRaw, sidebarOrder.pinned)
      : [...pinnedRaw].sort(compareRecentDesc);
    const rest = matched.filter((s) => !s.pinned);
    const browsersRaw = rest.filter((s) => s.tool === 'browser');
    const browsers = isCustomSort
      ? sortSessionsByOrder(browsersRaw, sidebarOrder.browsers)
      : [...browsersRaw].sort(compareRecentDesc);
    const fullBrowserIds = sortSessionsByOrder(
      base.filter((s) => s.tool === 'browser'),
      sidebarOrder.browsers,
    ).map((s) => s.id);
    const nonBrowserRest = rest.filter((s) => s.tool !== 'browser');

    const isOld = (s: SessionInfo) =>
      !q &&
      statusTab === 'all' &&
      isFoldedOldSession(s, {
        staleDays,
        now,
        unseen: unseenTurn(id, s),
        hasActiveSide: summarizeActiveSides(id, sideByParent.get(s.id), now).cls !== null,
      });
    const split = (list: SessionInfo[]) => ({ recent: list.filter((s) => !isOld(s)), old: list.filter(isOld) });

    const rawGroups = isCustomSort
      ? buildOrderedDirGroups(base, nonBrowserRest, sidebarOrder)
      : buildRecentDirGroups(nonBrowserRest);
    const orderedGroups = rawGroups.map((g) => {
      const parts = split(g.list);
      return {
        ...g,
        ...parts,
        visualItems: buildDirectoryVisualItems(parts.recent),
      };
    });
    const fullDirKeys = buildFullDirOrderKeys(base, sidebarOrder);
    const flatSorted = isCustomSort
      ? sortSessionsByOrder(rest, sidebarOrder.flat)
      : [...rest].sort(compareRecentDesc);
    const fullFlatIds = sortSessionsByOrder(base, sidebarOrder.flat).map((s) => s.id);
    const matchedIds = new Set(matched.map((s) => s.id));
    return {
      pinned,
      browsers,
      fullBrowserIds,
      groups: orderedGroups,
      fullDirKeys,
      flat: split(flatSorted),
      fullFlatIds,
      sideByParent,
      counts: { all: base.length, running: runningCnt, pending: pendingCnt },
      matchedIds,
    };
    // seenV triggers recompute on read/unread toggles
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id, sessions, sidebarOrder, isCustomSort, q, statusTab, staleDays, now, seenV, activeSid]);

  const hostIdsForSearch = useMemo(() => (connected ? [id] : []), [connected, id]);
  const contentSearch = useSessionContentSearch({
    hostIds: hostIdsForSearch,
    query: q,
    scope: 'host',
    limit: 50,
    enabled: connected && !batchCwd,
  });

  const messageHits = useMemo(() => {
    if (!q) return [];
    return buildHostMessageMatches(contentSearch.hitsByHost[id], sessions, matchedIds, (s) => {
      if (!listed(s)) return false;
      const sideCls = summarizeActiveSides(id, sideByParent.get(s.id), now).cls;
      return matchesHostStatusFilter(s, statusTab, {
        unseen: unseenTurn(id, s),
        active: activeSid === s.id,
        sideSummary: sideCls,
        now,
      });
    });
    // seenV refreshes unread status filter
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [q, contentSearch.hitsByHost, id, sessions, matchedIds, sideByParent, statusTab, activeSid, now, seenV]);

  const hasUpperResults =
    pinned.length > 0 ||
    browsers.length > 0 ||
    groups.length > 0 ||
    flat.recent.length > 0 ||
    flat.old.length > 0;

  const summarizeGroup = (list: SessionInfo[]): GroupSummaryKind | null => {
    let best: GroupSummaryKind | null = null;
    for (const s of list) {
      best = pickGroupSummary(best, sideActiveStatus(s, now));
      if (isSessionUnread(s, { unseen: unseenTurn(id, s), active: isActive(s) })) {
        best = pickGroupSummary(best, 'unread');
      }
      best = pickGroupSummary(best, summarizeActiveSides(id, sideByParent.get(s.id), now).cls);
      if (best === 'attn') return 'attn';
    }
    return best;
  };

  const allFolded = groups.length > 0 && groups.every((g) => isDirFolded(g.dirKey, g.cwd));
  const connect = async () => {
    try {
      await hubCall('hosts.connect', { id });
    } catch (e) {
      errorToast(e);
      navigate({ kind: 'hosts', editId: id });
    }
  };

  const filtering = !!q || statusTab !== 'all';

  const startDrag = (e: DragEvent<HTMLElement>, payload: SidebarDrag, dragImageEl?: HTMLElement | null) => {
    e.stopPropagation();
    dragRef.current = payload;
    setDragging(payload);
    setDropTarget(null);
    e.dataTransfer.effectAllowed = 'move';
    try {
      e.dataTransfer.setData(SIDEBAR_DRAG_MIME, JSON.stringify(payload));
      e.dataTransfer.setData('text/plain', payload.kind === 'dir' ? payload.dirKey : 'key' in payload ? payload.key : payload.id);
    } catch {
      /* ignore restricted dataTransfer */
    }
    if (dragImageEl) {
      try {
        e.dataTransfer.setDragImage(dragImageEl, 16, 16);
      } catch {
        /* ignore drag image fallback */
      }
    }
  };

  const computeDropPos = (e: DragEvent<HTMLElement>): 'before' | 'after' => {
    const r = e.currentTarget.getBoundingClientRect();
    return e.clientY - r.top < r.height / 2 ? 'before' : 'after';
  };

  const updateDropHover = (scopeKey: string, targetKey: string, position: 'before' | 'after') => {
    setDropTarget((cur) =>
      cur && cur.scopeKey === scopeKey && cur.targetKey === targetKey && cur.position === position
        ? cur
        : { scopeKey, targetKey, position },
    );
  };

  const clearDropHover = (scopeKey: string, targetKey: string) => {
    setDropTarget((cur) => (cur && cur.scopeKey === scopeKey && cur.targetKey === targetKey ? null : cur));
  };

  const dropPosFor = (scopeKey: string, targetKey: string): 'before' | 'after' | null =>
    dropTarget && dropTarget.scopeKey === scopeKey && dropTarget.targetKey === targetKey ? dropTarget.position : null;

  const pinnedIds = pinned.map((s) => s.id);
  const browserIds = browsers.map((s) => s.id);
  const visibleDirKeys = groups.map((g) => g.dirKey);

  const commitPinned = (nextIds: string[] | null) => {
    if (nextIds) void updateSidebarOrder(id, { scope: 'pinned', ids: nextIds });
  };
  const commitBrowsers = (nextVisible: string[] | null) => {
    if (!nextVisible) return;
    const merged = reorderSubsequenceSlots(fullBrowserIds, browserIds, nextVisible);
    void updateSidebarOrder(id, { scope: 'browsers', ids: merged });
  };
  const commitDirs = (nextVisible: string[] | null) => {
    if (!nextVisible) return;
    const merged = reorderSubsequenceSlots(fullDirKeys, visibleDirKeys, nextVisible);
    void updateSidebarOrder(id, { scope: 'dirs', ids: merged });
  };
  const commitDirSessions = (dirKey: string, nextFullIds: string[] | null) => {
    if (nextFullIds) void updateSidebarOrder(id, { scope: 'dir', dir: dirKey, ids: nextFullIds });
  };
  const commitFlat = (nextFullIds: string[] | null) => {
    if (nextFullIds) void updateSidebarOrder(id, { scope: 'flat', ids: nextFullIds });
  };

  const makeRowDrag = (
    payload: Exclude<SidebarDrag, { kind: 'dir' }>,
    scopeKey: string,
    targetKey: string,
    matches: (cur: SidebarDrag) => string | null,
    onCommit: (draggedKey: string, pos: 'before' | 'after') => void,
    enabled: boolean,
  ): RowDragBind | undefined => {
    if (!enabled) return undefined;
    const isSelfDragging =
      !!dragging &&
      dragging.kind === payload.kind &&
      matches(dragging) === targetKey;
    return {
      draggable: true,
      dragging: isSelfDragging,
      dropPos: dropPosFor(scopeKey, targetKey),
      shouldSuppressClick,
      onDragStart: (e) => startDrag(e, payload),
      onDragOver: (e) => {
        const cur = dragRef.current;
        if (!cur) return;
        const draggedKey = matches(cur);
        if (!draggedKey) return;
        e.stopPropagation();
        if (draggedKey === targetKey) {
          clearDropHover(scopeKey, targetKey);
          return;
        }
        e.preventDefault();
        e.dataTransfer.dropEffect = 'move';
        updateDropHover(scopeKey, targetKey, computeDropPos(e));
      },
      onDragLeave: (e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
          clearDropHover(scopeKey, targetKey);
        }
      },
      onDrop: (e) => {
        const cur = dragRef.current;
        if (!cur) return;
        const draggedKey = matches(cur);
        if (!draggedKey) return;
        e.stopPropagation();
        e.preventDefault();
        const pos = computeDropPos(e);
        clearDrag();
        if (draggedKey !== targetKey) onCommit(draggedKey, pos);
      },
      onDragEnd: clearDrag,
    };
  };

  const canDragPinned = connected && isCustomSort && !filtering && pinned.length > 1;
  const canDragDirs = connected && isCustomSort && layout === 'project' && !filtering && groups.length > 1;
  const flatRecentIds = flat.recent.map((s) => s.id);
  const flatOldIds = flat.old.map((s) => s.id);
  const canDragFlatRecent = connected && isCustomSort && layout === 'time' && !filtering && flat.recent.length > 1;
  const canDragFlatOld = connected && isCustomSort && layout === 'time' && !filtering && flat.old.length > 1;

  return (
    <>
      <div className={`scope-head ${connected ? '' : 'off'}`} onContextMenu={(e) => openMenu(e, hostMenu(h, connect, sort))}>
        <div className="scope-head-main">
          <div className="scope-title">
            <span className={`dot dot-${h.status.status ?? 'disconnected'}`} />
            <span className="truncate">{h.config.name}</span>
          </div>
          <div className="scope-sub truncate">{hostMetaSubtitle(h)}</div>
        </div>
        <div className="scope-acts">
          {layout === 'project' && !filtering && groups.length > 1 && (
            <button
              type="button"
              className="host-act"
              title={allFolded ? tx('expandAllDirectories') : tx('collapseAllDirectories')}
              onClick={() => setAllFolded(allFolded ? [] : groups.map((g) => g.dirKey))}
            >
              <Icon name={allFolded ? 'unfold-all' : 'fold-all'} size={14} />
            </button>
          )}
          <button
            type="button"
            className={`host-act ${isCustomSort ? 'active' : ''}`}
            title={tx('viewAndSortTooltip', {
              layout: layout === 'project' ? tx('layoutShortDir') : tx('layoutShortFlat'),
              sort: isCustomSort ? tx('sortShortFixed') : tx('sortShortRecent'),
            })}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              const hasCustomOrder = !isSidebarOrderEmpty(sidebarOrder);
              openMenu({ clientX: r.left, clientY: r.bottom + 2 }, [
                {
                  label: tx('layoutByDirectory'),
                  icon: 'folder',
                  active: layout === 'project',
                  hint: layout === 'project' ? '✓' : undefined,
                  run: () => setSidePrefs({ layout: 'project' }),
                },
                {
                  label: tx('layoutFlat'),
                  icon: 'list',
                  active: layout === 'time',
                  hint: layout === 'time' ? '✓' : undefined,
                  run: () => setSidePrefs({ layout: 'time' }),
                },
                '-',
                {
                  label: tx('sortRecent'),
                  icon: 'clock',
                  active: !isCustomSort,
                  hint: !isCustomSort ? '✓' : undefined,
                  run: () => setSideSort('recent'),
                },
                {
                  label: tx('sortFixed'),
                  icon: 'pin',
                  active: isCustomSort,
                  hint: isCustomSort ? '✓' : undefined,
                  run: () => setSideSort('custom', id),
                },
                ...(isCustomSort && connected
                  ? [
                      '-' as const,
                      {
                        label: tx('resetAllOrder'),
                        icon: 'undo',
                        disabled: !hasCustomOrder,
                        run: () => {
                          void updateSidebarOrder(id, { scope: 'all', reset: true }).then((ok) => {
                            if (ok) toast(tx('orderResetDone'));
                          });
                        },
                      },
                    ]
                  : []),
              ]);
            }}
          >
            <Icon name="compare" size={14} />
          </button>
          {connected ? (
            <button type="button" className="host-act" title={tx('newSession2')} onClick={() => openNewSession({ hostId: id })}>
              <Icon name="plus" size={15} />
            </button>
          ) : (
            <button type="button" className="host-connect" onClick={connect}>
              {tx('connect')}
            </button>
          )}
          <button
            type="button"
            className="host-act"
            title={tx('more')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              openMenu({ clientX: r.left, clientY: r.bottom + 2 }, hostMenu(h, connect, sort));
            }}
          >
            <Icon name="more" size={15} />
          </button>
        </div>
      </div>

      {batchCwd ? (
        <SidebarBatchPane
          hostId={id}
          cwd={batchCwd}
          connected={connected}
          sessions={sessions ?? []}
          staleDays={staleDays}
          now={now}
          activeSessionId={activeSid}
          selectedIds={batchSelected}
          activePreset={batchPreset}
          onSelectionChange={(next, preset) => {
            setBatchSelected(next);
            setBatchPreset(preset);
          }}
          onExit={exitBatch}
        />
      ) : (
        <>
      <div className="side-search">
        <Icon name="search" size={14} />
        <input
          value={filter}
          placeholder={tx('searchSessionsMessages')}
          onChange={(e) => onFilterChange(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === 'Escape') onFilterChange('');
            if (e.key === 'Enter' && filter.trim()) onSearchMessages();
          }}
        />
        {filter ? (
          <>
            {contentSearch.loading && (
              <span className="side-search-spin" aria-hidden="true">
                <StatusSpinner size={12} />
              </span>
            )}
            <button type="button" className="icon-btn" title={tx('clear')} onClick={() => onFilterChange('')}>
              <Icon name="x" size={13} />
            </button>
          </>
        ) : (
          <button
            type="button"
            className="kbd-btn hide-mobile"
            title={tx('commandPaletteJumpToSession')}
            onClick={() => setState({ palette: true })}
          >
            {MOD === '⌘' ? '⌘K' : `${MOD}+K`}
          </button>
        )}
      </div>

      <div className="side-status-seg" role="tablist" aria-label={tx('filterStatusAria')}>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'all'}
          className={statusTab === 'all' ? 'active' : ''}
          onClick={() => onStatusTabChange('all')}
        >
          <span>{tx('statusAll')}</span>
          <span className="seg-cnt">{counts.all}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'running'}
          className={statusTab === 'running' ? 'active' : ''}
          onClick={() => onStatusTabChange('running')}
        >
          <span>{tx('statusRunning')}</span>
          <span className="seg-cnt">{counts.running}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'pending'}
          className={statusTab === 'pending' ? 'active' : ''}
          onClick={() => onStatusTabChange('pending')}
        >
          <span>{tx('statusPending')}</span>
          <span className="seg-cnt">{counts.pending}</span>
        </button>
      </div>

      {searchMessagesRow}

      <div className="hosts-scroll">
        <div className="host-body">
          {!connected && h.status.status === 'error' && (
            <div className="host-error" onClick={() => navigate({ kind: 'hosts', editId: id })}>
              {trErr(h.status.error?.replace(/^[A-Z_]+:/, '') ?? '', h.status.errorDetail)}
            </div>
          )}
          {pinned.length > 0 && (
            <div className="project">
              <div className="project-name">{tx('pinned')}</div>
              {pinned.map((s, idx) => (
                <SessionRow
                  key={s.id}
                  hostId={id}
                  s={s}
                  active={isActive(s)}
                  showDir
                  sides={sideByParent.get(s.id)}
                  now={now}
                  drag={makeRowDrag(
                    { kind: 'pinned', id: s.id },
                    'pinned',
                    s.id,
                    (cur) => (cur.kind === 'pinned' ? cur.id : null),
                    (draggedId, pos) => commitPinned(reorderFlatIds(pinnedIds, draggedId, s.id, pos)),
                    canDragPinned,
                  )}
                  reorderItems={
                    canDragPinned
                      ? buildTouchReorderItems(idx, pinnedIds.length, (dir) => commitPinned(moveIdByStep(pinnedIds, s.id, dir)))
                      : undefined
                  }
                  onSelectMultiple={selectMultipleFor(s)}
                  highlightQuery={q || undefined}
                />
              ))}
            </div>
          )}
          {layout === 'time' ? (
            <div className="project">
              {pinned.length > 0 && flat.recent.length + flat.old.length > 0 && (
                <div className="project-name">{isCustomSort ? tx('allSessions') : tx('recent')}</div>
              )}
              {flat.recent.map((s, idx) => (
                <SessionRow
                  key={s.id}
                  hostId={id}
                  s={s}
                  active={isActive(s)}
                  showDir
                  sides={sideByParent.get(s.id)}
                  now={now}
                  onSelectMultiple={selectMultipleFor(s)}
                  highlightQuery={q || undefined}
                  drag={makeRowDrag(
                    { kind: 'flat-recent', id: s.id },
                    'flat-recent',
                    s.id,
                    (cur) => (cur.kind === 'flat-recent' ? cur.id : null),
                    (draggedId, pos) =>
                      commitFlat(reorderDirectorySubset(fullFlatIds, flatRecentIds, draggedId, s.id, pos)),
                    canDragFlatRecent,
                  )}
                  reorderItems={
                    canDragFlatRecent
                      ? buildTouchReorderItems(idx, flatRecentIds.length, (dir) =>
                          commitFlat(moveDirectorySubsetByStep(fullFlatIds, flatRecentIds, s.id, dir)),
                        )
                      : undefined
                  }
                />
              ))}
              <OldList
                k=""
                old={flat.old}
                open={showOld.includes('')}
                onToggle={toggleOld}
                showDir
                hostId={id}
                isActive={isActive}
                sideByParent={sideByParent}
                now={now}
                onSelectMultipleFor={selectMultipleFor}
                makeRowDrag={
                  canDragFlatOld
                    ? (s) =>
                        makeRowDrag(
                          { kind: 'flat-old', id: s.id },
                          'flat-old',
                          s.id,
                          (cur) => (cur.kind === 'flat-old' ? cur.id : null),
                          (draggedId, pos) =>
                            commitFlat(reorderDirectorySubset(fullFlatIds, flatOldIds, draggedId, s.id, pos)),
                          true,
                        )
                    : undefined
                }
                makeRowReorderItems={
                  canDragFlatOld
                    ? (s, oIdx) =>
                        buildTouchReorderItems(oIdx, flatOldIds.length, (dir) =>
                          commitFlat(moveDirectorySubsetByStep(fullFlatIds, flatOldIds, s.id, dir)),
                        )
                    : undefined
                }
              />
            </div>
          ) : (
            <>
              {(filtering ? browsers.length > 0 : connected || browsers.length > 0) && (() => {
                const isWebFolded = !filtering && foldWeb;
                const canDragBrowsers = connected && isCustomSort && !filtering && !isWebFolded && browsers.length > 1;
                return (
                  <div className="project dir-group web-group" key="__web_browser__">
                    <div className="project-head">
                      <button
                        className={`project-add ${connected ? '' : 'hidden'}`}
                        title={tx('newWebBrowser')}
                        onClick={() => openNewSession({ hostId: id, tool: 'browser' })}
                      >
                        <Icon name="plus" size={13} />
                      </button>
                      <button
                        className="project-name project-toggle"
                        onClick={toggleFoldWeb}
                        onContextMenu={(e) =>
                          openMenu(e, [
                            { label: tx('newWebBrowser'), icon: 'globe', disabled: !connected, run: () => openNewSession({ hostId: id, tool: 'browser' }) },
                            { label: tx('manageContainers'), icon: 'layers', disabled: !connected, run: () => openBrowserProfileModal(id) },
                          ])
                        }
                      >
                        <Icon name="globe" size={12} />
                        <span className="truncate">{tx('webBrowserGroup')}</span>
                        <span className={`chev ${isWebFolded ? '' : 'open'}`}>
                          <Icon name="chevron" size={11} />
                        </span>
                        {browsers.length > 0 && <span className="project-count">{browsers.length}</span>}
                      </button>
                    </div>
                    {isWebFolded
                      ? browsers.filter(isActive).map((s) => (
                          <SessionRow key={s.id} hostId={id} s={s} active sides={sideByParent.get(s.id)} now={now} />
                        ))
                      : browsers.map((s, idx) => (
                          <SessionRow
                            key={s.id}
                            hostId={id}
                            s={s}
                            active={isActive(s)}
                            sides={sideByParent.get(s.id)}
                            now={now}
                            highlightQuery={q || undefined}
                            drag={makeRowDrag(
                              { kind: 'browsers', id: s.id },
                              'browsers',
                              s.id,
                              (cur) => (cur.kind === 'browsers' ? cur.id : null),
                              (draggedId, pos) => commitBrowsers(reorderFlatIds(browserIds, draggedId, s.id, pos)),
                              canDragBrowsers,
                            )}
                            reorderItems={
                              canDragBrowsers
                                ? buildTouchReorderItems(idx, browserIds.length, (dir) =>
                                    commitBrowsers(moveIdByStep(browserIds, s.id, dir)),
                                  )
                                : undefined
                            }
                          />
                        ))}
                  </div>
                );
              })()}
              {groups.map(({ dirKey, cwd, list, fullIds, old, visualItems }, dirIdx) => {
                const isFolded = !filtering && isDirFolded(dirKey, cwd);
                const sum = summarizeGroup(list);
                const isDirDragging = dragging?.kind === 'dir' && dragging.dirKey === dirKey;
                const dirDropPos = dropPosFor('dirs', dirKey);
                const dirScopeKey = `dir-item:${dirKey}`;
                const oldScopeKey = `old:${dirKey}`;
                const canDragDirItems = connected && isCustomSort && !filtering && !isFolded && visualItems.length > 1;
                const oldIds = old.map((x) => x.id);
                const canDragOldItems = connected && isCustomSort && !filtering && !isFolded && old.length > 1;
                const dirClass = [
                  'project dir-group',
                  isDirDragging ? 'is-dragging' : '',
                  dirDropPos === 'before' ? 'is-drop-before' : '',
                  dirDropPos === 'after' ? 'is-drop-after' : '',
                ]
                  .filter(Boolean)
                  .join(' ');
                const dirReorderItems = canDragDirs
                  ? buildTouchReorderItems(dirIdx, visibleDirKeys.length, (dir) =>
                      commitDirs(moveIdByStep(visibleDirKeys, dirKey, dir)),
                    )
                  : undefined;

                return (
                  <div
                    className={dirClass}
                    key={dirKey}
                    onDragOver={(e) => {
                      const cur = dragRef.current;
                      if (!cur || cur.kind !== 'dir') return;
                      e.stopPropagation();
                      if (cur.dirKey === dirKey) {
                        clearDropHover('dirs', dirKey);
                        return;
                      }
                      e.preventDefault();
                      e.dataTransfer.dropEffect = 'move';
                      updateDropHover('dirs', dirKey, computeDropPos(e));
                    }}
                    onDragLeave={(e) => {
                      if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                        clearDropHover('dirs', dirKey);
                      }
                    }}
                    onDrop={(e) => {
                      const cur = dragRef.current;
                      if (!cur || cur.kind !== 'dir') return;
                      e.stopPropagation();
                      e.preventDefault();
                      const pos = computeDropPos(e);
                      const draggedDir = cur.dirKey;
                      clearDrag();
                      if (draggedDir !== dirKey) {
                        commitDirs(reorderFlatIds(visibleDirKeys, draggedDir, dirKey, pos));
                      }
                    }}
                  >
                    <div className="project-head">
                      <div className={`project-head-acts ${connected ? '' : 'hidden'}`}>
                        <button
                          type="button"
                          className="project-act"
                          draggable={false}
                          title={tx('selectSessionsIn', { v: basename(cwd) })}
                          onClick={() => enterBatch(cwd)}
                        >
                          <Icon name="check-sq" size={13} />
                        </button>
                        <button
                          type="button"
                          className="project-act"
                          draggable={false}
                          title={tx('newSessionIn', { v: basename(cwd) })}
                          onClick={() => openNewSession({ hostId: id, cwd })}
                        >
                          <Icon name="plus" size={13} />
                        </button>
                      </div>
                      <div
                        role="button"
                        tabIndex={0}
                        className="project-name project-toggle"
                        draggable={canDragDirs || undefined}
                        onDragStart={canDragDirs ? (e) => startDrag(e, { kind: 'dir', dirKey }) : undefined}
                        onDragEnd={canDragDirs ? clearDrag : undefined}
                        title={
                          isCustomSort
                            ? isFolded
                              ? tx('dirTooltipExpandDrag', { cwd })
                              : tx('dirTooltipCollapseDrag', { cwd })
                            : isFolded
                              ? tx('dirTooltipExpand', { cwd })
                              : tx('dirTooltipCollapse', { cwd })
                        }
                        onClick={() => {
                          if (shouldSuppressClick()) return;
                          fold(dirKey, cwd);
                        }}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault();
                            fold(dirKey, cwd);
                          }
                        }}
                        onContextMenu={(e) =>
                          openMenu(
                            e,
                            dirMenu(id, cwd, connected, {
                              sessions: sessions ?? [],
                              staleDays,
                              now,
                              activeSessionId: activeSid,
                              onEnterBatch: () => enterBatch(cwd),
                              ...(isCustomSort
                                ? {
                                    hasCustomOrder: hasCustomDirOrder(sidebarOrder, dirKey),
                                    onResetOrder: () => {
                                      void updateSidebarOrder(id, { scope: 'dir', dir: dirKey, reset: true }).then((ok) => {
                                        if (ok) toast(tx('orderResetDone'));
                                      });
                                    },
                                  }
                                : {}),
                              reorderItems: dirReorderItems,
                            }),
                          )
                        }
                      >
                        <span className="truncate">{basename(cwd)}</span>
                        <span className={`chev ${isFolded ? '' : 'open'}`}>
                          <Icon name="chevron" size={11} />
                        </span>
                        {isFolded && (
                          <span className="project-count">
                            {list.length}
                            {sum && <GroupSummaryMark kind={sum} />}
                          </span>
                        )}
                      </div>
                    </div>
                    {isFolded ? (
                      list.filter(isActive).map((s) => (
                        <SessionRow
                          key={s.id}
                          hostId={id}
                          s={s}
                          active
                          sides={sideByParent.get(s.id)}
                          now={now}
                          onSelectMultiple={selectMultipleFor(s)}
                        />
                      ))
                    ) : (
                      <>
                        {visualItems.map((item, itemIdx) => {
                          if (item.kind === 'session') {
                            const s = item.session;
                            return (
                              <SessionRow
                                key={s.id}
                                hostId={id}
                                s={s}
                                active={isActive(s)}
                                sides={sideByParent.get(s.id)}
                                now={now}
                                drag={makeRowDrag(
                                  { kind: 'dir-item', dirKey, key: item.key },
                                  dirScopeKey,
                                  item.key,
                                  (cur) => (cur.kind === 'dir-item' && cur.dirKey === dirKey ? cur.key : null),
                                  (draggedKey, pos) =>
                                    commitDirSessions(
                                      dirKey,
                                      reorderDirectoryVisualItems(fullIds, visualItems, draggedKey, item.key, pos),
                                    ),
                                  canDragDirItems,
                                )}
                                reorderItems={
                                  canDragDirItems
                                    ? buildTouchReorderItems(itemIdx, visualItems.length, (dir) =>
                                        commitDirSessions(
                                          dirKey,
                                          moveDirectoryVisualItemByStep(fullIds, visualItems, item.key, dir),
                                        ),
                                      )
                                    : undefined
                                }
                                onSelectMultiple={selectMultipleFor(s)}
                                highlightQuery={q || undefined}
                              />
                            );
                          }

                          const wk = item.key;
                          const members = item.members;
                          const memberIds = item.memberIds;
                          const wtCollapsed = !filtering && foldedWt.includes(wk);
                          const wtSum = summarizeGroup(members);
                          const wtKeyNorm = normDirPath(item.cwd);
                          const liveTerms = (sessions ?? []).filter(
                            (x) =>
                              x.tool === 'shell' &&
                              x.status !== 'exited' &&
                              !!x.workspaceDir &&
                              normDirPath(x.workspaceDir) === wtKeyNorm,
                          ).length;
                          const wtDragging =
                            dragging?.kind === 'dir-item' && dragging.dirKey === dirKey && dragging.key === wk;
                          const wtDropPos = dropPosFor(dirScopeKey, wk);
                          const wtScopeKey = `wt:${dirKey}:${wk}`;
                          const canDragWtMembers = connected && isCustomSort && !filtering && !wtCollapsed && members.length > 1;
                          const wtClass = [
                            'wt-group',
                            wtDragging ? 'is-dragging' : '',
                            wtDropPos === 'before' ? 'is-drop-before' : '',
                            wtDropPos === 'after' ? 'is-drop-after' : '',
                          ]
                            .filter(Boolean)
                            .join(' ');
                          const wtCardReorderItems = canDragDirItems
                            ? buildTouchReorderItems(itemIdx, visualItems.length, (dir) =>
                                commitDirSessions(
                                  dirKey,
                                  moveDirectoryVisualItemByStep(fullIds, visualItems, wk, dir),
                                ),
                              )
                            : [];

                          return (
                            <div
                              className={wtClass}
                              key={`wt-${wk}`}
                              onDragOver={(e) => {
                                const cur = dragRef.current;
                                if (!cur || cur.kind !== 'dir-item' || cur.dirKey !== dirKey) return;
                                e.stopPropagation();
                                if (cur.key === wk) {
                                  clearDropHover(dirScopeKey, wk);
                                  return;
                                }
                                e.preventDefault();
                                e.dataTransfer.dropEffect = 'move';
                                updateDropHover(dirScopeKey, wk, computeDropPos(e));
                              }}
                              onDragLeave={(e) => {
                                if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                                  clearDropHover(dirScopeKey, wk);
                                }
                              }}
                              onDrop={(e) => {
                                const cur = dragRef.current;
                                if (!cur || cur.kind !== 'dir-item' || cur.dirKey !== dirKey) return;
                                e.stopPropagation();
                                e.preventDefault();
                                const pos = computeDropPos(e);
                                const draggedKey = cur.key;
                                clearDrag();
                                if (draggedKey !== wk) {
                                  commitDirSessions(
                                    dirKey,
                                    reorderDirectoryVisualItems(fullIds, visualItems, draggedKey, wk, pos),
                                  );
                                }
                              }}
                            >
                              <div className="wt-group-head">
                                <div
                                  role="button"
                                  tabIndex={0}
                                  className="wt-group-toggle"
                                  draggable={canDragDirItems || undefined}
                                  onDragStart={
                                    canDragDirItems
                                      ? (e) =>
                                          startDrag(
                                            e,
                                            { kind: 'dir-item', dirKey, key: wk },
                                            e.currentTarget.closest('.wt-group') as HTMLElement | null,
                                          )
                                      : undefined
                                  }
                                  onDragEnd={canDragDirItems ? clearDrag : undefined}
                                  onClick={() => {
                                    if (shouldSuppressClick()) return;
                                    toggleWtFold(wk);
                                  }}
                                  onKeyDown={(e) => {
                                    if (e.key === 'Enter' || e.key === ' ') {
                                      e.preventDefault();
                                      toggleWtFold(wk);
                                    }
                                  }}
                                  onContextMenu={(e) =>
                                    openMenu(e, [
                                      {
                                        label: tx('newSessionInBranch', { branch: item.branch }),
                                        icon: 'plus',
                                        disabled: !connected,
                                        run: () => openNewSession({ hostId: id, cwd: item.cwd }),
                                      },
                                      {
                                        label: tx('selectSessionsInBranch'),
                                        icon: 'check-sq',
                                        disabled: !connected,
                                        run: () => enterBatch(cwd, members.map((m) => m.id)),
                                      },
                                      {
                                        label: tx('manageWorktreeSpace'),
                                        icon: 'git-worktree',
                                        disabled: !connected,
                                        run: () => onOpenWorktreeSpace(id),
                                      },
                                      ...(wtCardReorderItems.length ? ['-' as const, ...wtCardReorderItems] : []),
                                    ])
                                  }
                                  title={`${item.branch} · ${item.cwd}`}
                                >
                                  <span className={`chev ${wtCollapsed ? '' : 'open'}`}>
                                    <Icon name="chevron" size={10} />
                                  </span>
                                  <Icon name="git-branch" size={11} />
                                  <span className="wt-group-branch truncate">{item.branch}</span>
                                  <span
                                    className="wt-group-meta"
                                    title={
                                      liveTerms > 0
                                        ? tx('wtGroupMetaWithTerms', { sessions: members.length, terms: liveTerms })
                                        : tx('wtGroupMetaSessions', { sessions: members.length })
                                    }
                                  >
                                    <span className="wt-count-pill">{members.length}</span>
                                    {renderWorktreeTermPill(liveTerms)}
                                    {wtSum && <GroupSummaryMark kind={wtSum} />}
                                  </span>
                                </div>
                                <button
                                  type="button"
                                  className={`wt-group-add ${connected ? '' : 'hidden'}`}
                                  draggable={false}
                                  title={tx('newSessionInBranch', { branch: item.branch })}
                                  onClick={() => openNewSession({ hostId: id, cwd: item.cwd })}
                                >
                                  <Icon name="plus" size={11} />
                                </button>
                              </div>
                              <div className="wt-group-body">
                                {(wtCollapsed ? members.filter(isActive) : members).map((m, mIdx) =>
                                  renderWorktreeMemberRow({
                                    hostId: id,
                                    s: m,
                                    active: isActive(m),
                                    sides: sideByParent.get(m.id),
                                    now,
                                    drag: makeRowDrag(
                                      { kind: 'wt-member', dirKey, wtKey: wk, id: m.id },
                                      wtScopeKey,
                                      m.id,
                                      (cur) =>
                                        cur.kind === 'wt-member' && cur.dirKey === dirKey && cur.wtKey === wk
                                          ? cur.id
                                          : null,
                                      (draggedId, pos) =>
                                        commitDirSessions(
                                          dirKey,
                                          reorderDirectorySubset(fullIds, memberIds, draggedId, m.id, pos),
                                        ),
                                      canDragWtMembers,
                                    ),
                                    reorderItems: canDragWtMembers
                                      ? buildTouchReorderItems(mIdx, memberIds.length, (dir) =>
                                          commitDirSessions(
                                            dirKey,
                                            moveDirectorySubsetByStep(fullIds, memberIds, m.id, dir),
                                          ),
                                        )
                                      : undefined,
                                    onSelectMultiple: selectMultipleFor(m),
                                    highlightQuery: q || undefined,
                                  }),
                                )}
                              </div>
                            </div>
                          );
                        })}
                        <OldList
                          k={dirKey}
                          old={old}
                          open={showOld.includes(dirKey)}
                          onToggle={toggleOld}
                          hostId={id}
                          isActive={isActive}
                          sideByParent={sideByParent}
                          now={now}
                          makeRowDrag={
                            canDragOldItems
                              ? (s) =>
                                  makeRowDrag(
                                    { kind: 'old-item', dirKey, id: s.id },
                                    oldScopeKey,
                                    s.id,
                                    (cur) => (cur.kind === 'old-item' && cur.dirKey === dirKey ? cur.id : null),
                                    (draggedId, pos) =>
                                      commitDirSessions(
                                        dirKey,
                                        reorderDirectorySubset(fullIds, oldIds, draggedId, s.id, pos),
                                      ),
                                    true,
                                  )
                              : undefined
                          }
                          makeRowReorderItems={
                            canDragOldItems
                              ? (s, oIdx) =>
                                  buildTouchReorderItems(oIdx, oldIds.length, (dir) =>
                                    commitDirSessions(
                                      dirKey,
                                      moveDirectorySubsetByStep(fullIds, oldIds, s.id, dir),
                                    ),
                                  )
                              : undefined
                          }
                          onSelectMultipleFor={selectMultipleFor}
                        />
                      </>
                    )}
                  </div>
                );
              })}
            </>
          )}
          {messageHits.length > 0 && (
            <div className="project side-msg-section">
              {hasUpperResults && <div className="side-msg-div" />}
              <div className="side-msg-hd">
                <Icon name="chat" size={12} />
                <span>{tx('userMessageMatches')}</span>
                <span className="side-msg-cnt">{messageHits.length}</span>
              </div>
              {messageHits.map(({ session, hit }) => (
                <MessageMatchSessionRow
                  key={session.id}
                  hostId={id}
                  s={session}
                  hit={hit}
                  query={q}
                  active={isActive(session)}
                  sides={sideByParent.get(session.id)}
                  now={now}
                  onSelectMultiple={selectMultipleFor(session)}
                />
              ))}
            </div>
          )}
          {filtering && !hasUpperResults && messageHits.length === 0 && (
            <div className="muted small pad-x">
              {contentSearch.loading ? tx('searchingUserMessages') : tx('noMatchingSessions')}
            </div>
          )}
          {!filtering && connected && sessions && !sessions.some(listed) && (
            <div className="muted small pad-x">
              {tx('noSessionsYetClickTo')}{' '}
              <button type="button" className="link-btn" onClick={() => navigate({ kind: 'history', hostId: id })}>
                {tx('importExternalHistoryLink')}
              </button>
            </div>
          )}
        </div>
      </div>
        </>
      )}
    </>
  );
}
