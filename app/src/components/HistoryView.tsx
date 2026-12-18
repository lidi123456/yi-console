import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, trErr, useLang } from '../i18n';
import {
  clearHostHistoryCache,
  entryKey,
  fetchHostHistory,
  filterHistoryEntries,
  formatFileSize,
  getHostHistoryCache,
  groupHistoryByProject,
  mergeHistoryWithLiveSessions,
  normDir,
  resolveHistoryAgents,
  setHostHistoryCache,
  type HistoryRange,
} from '../historyCache';
import { errorToast, hostStatus, navigate, openNewSession, toast, useStore } from '../store';
import { rpc } from '../transport';
import {
  resolveAgentDisplay,
  type AgentId,
  type HistoryEntry,
  type HistoryImportItem,
  type HistoryImportResponse,
  type HistoryReadResponse,
  type HubEvent,
} from '../types';
import { shortPath, timeAgo } from '../util';
import { AgentBadgeStack, AgentFilterStrip } from './AgentFilterStrip';
import { useNarrowViewport } from './AgentPicker';
import { ChatView } from './ChatView';
import { Icon, ToolBadge } from './Icon';
import { openMenu } from './Overlay';

const t = getT('historyView');
const tap = getT('agentPicker');
const PAGE = 100;

interface PreviewState {
  events: HubEvent[];
  truncated: boolean;
  fileSize?: number | null;
}

export function HistoryView({ hostId, cwd }: { hostId: string; cwd?: string }) {
  const [, lang] = useLang();
  const isMobileVp = useNarrowViewport(760);
  const isNarrowVp = useNarrowViewport(1024);
  const maxFilterVisible = isMobileVp ? 2 : isNarrowVp ? 3 : 5;
  const hosts = useStore((s) => s.hosts);
  const liveSessions = useStore((s) => s.sessions[hostId]);
  const hostName = hosts.find((h) => h.config.id === hostId)?.config.name ?? '';
  const hello = hostStatus(hostId).hello;
  const home = hello?.home;

  const cachedInit = getHostHistoryCache(hostId);
  const [rawList, setRawList] = useState<HistoryEntry[] | null>(() => cachedInit?.entries ?? null);
  const [noiseCount, setNoiseCount] = useState<number>(() => cachedInit?.noiseCount ?? 0);
  const [elapsedMs, setElapsedMs] = useState<number | null>(() => (cachedInit ? cachedInit.elapsedMs : null));
  const [tool, setTool] = useState<AgentId | ''>('');
  const [q, setQ] = useState('');
  const [range, setRange] = useState<HistoryRange>('30d');
  const [layout, setLayout] = useState<'project' | 'time'>('project');
  const [hideImported, setHideImported] = useState(true);
  const [includeNoise, setIncludeNoise] = useState(false);
  const [collapsedProjects, setCollapsedProjects] = useState<Record<string, boolean>>({});
  const [selectedKeys, setSelectedKeys] = useState<Set<string>>(() => new Set());
  const [sel, setSel] = useState<HistoryEntry | null>(null);
  useBack(!!sel, () => setSel(null));

  const [preview, setPreview] = useState<PreviewState | null>(null);
  const [pending, setPending] = useState<AgentId[]>([]);
  const [syncingTools, setSyncingTools] = useState<AgentId[]>([]);
  const [busyImport, setBusyImport] = useState(false);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [limit, setLimit] = useState(PAGE);
  const [dir, setDir] = useState(cwd ?? '');
  useEffect(() => setDir(cwd ?? ''), [cwd]);

  const loadGenRef = useRef(0);
  const agentDisplay = (tk: string) => resolveAgentDisplay(tk, hello?.agents);
  const agentLabel = (tk: string) => agentDisplay(tk).label;
  const toolsList = useMemo(() => resolveHistoryAgents(hello), [hello]);
  const toolsKey = toolsList.join(',');

  const load = (forceRefresh = false, nextIncludeNoise = includeNoise) => {
    const gen = ++loadGenRef.current;
    const isAlive = () => loadGenRef.current === gen;
    const noiseByTool = new Map<AgentId, number>();
    let maxElapsed = 0;

    if (forceRefresh) {
      clearHostHistoryCache(hostId);
    }
    if (!getHostHistoryCache(hostId) && !rawList) {
      setRawList(toolsList.length ? null : []);
    }
    setPending(toolsList);
    setSyncingTools([]);

    const finishPending = (tk: AgentId) => {
      if (!isAlive()) return;
      setPending((p) => p.filter((x) => x !== tk));
      setRawList((old) => old ?? []);
    };

    fetchHostHistory({
      hostId,
      tools: toolsList,
      includeNoise: nextIncludeNoise,
      refresh: forceRefresh,
      cachedFirst: !forceRefresh,
      isAlive,
      onToolDone: (tk, res) => {
        noiseByTool.set(tk, res.noiseCount);
        let sumNoise = 0;
        for (const n of noiseByTool.values()) sumNoise += n;
        setNoiseCount(sumNoise);
        if (res.elapsedMs > maxElapsed) {
          maxElapsed = res.elapsedMs;
          setElapsedMs(maxElapsed);
        }
        setRawList((old) => {
          const next = [...(old ?? []).filter((h) => (h.agent ?? h.tool) !== tk), ...res.entries].sort(
            (a, b) => b.updatedAt - a.updatedAt,
          );
          if (!nextIncludeNoise) {
            setHostHistoryCache(hostId, {
              entries: next,
              noiseCount: sumNoise,
              elapsedMs: maxElapsed,
              updatedAt: Date.now(),
            });
          }
          return next;
        });
        finishPending(tk);
      },
      onSyncChange: (tk, syncing) => {
        setSyncingTools((prev) =>
          syncing ? (prev.includes(tk) ? prev : [...prev, tk]) : prev.filter((x) => x !== tk),
        );
      },
      onToolError: (tk, err) => {
        errorToast(err);
        finishPending(tk);
      },
    });
  };

  useEffect(() => {
    load(false, includeNoise);
    return () => {
      loadGenRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, includeNoise, toolsKey]);

  useEffect(() => setLimit(PAGE), [tool, q, dir, range, hideImported, layout]);

  useEffect(() => {
    setPreview(null);
    if (!sel?.readable) return;
    let alive = true;
    rpc<HistoryReadResponse | HubEvent[]>(hostId, 'history.read', {
      agent: sel.agent ?? sel.tool,
      tool: sel.tool,
      id: sel.id,
      limit: 30,
      envelope: true,
    })
      .then((res) => {
        if (!alive) return;
        if (Array.isArray(res)) {
          setPreview({ events: res, truncated: false, fileSize: sel.fileSize });
        } else {
          setPreview({
            events: res.events,
            truncated: res.truncated,
            fileSize: res.fileSize ?? sel.fileSize,
          });
        }
      })
      .catch((e) => alive && errorToast(e));
    return () => {
      alive = false;
    };
  }, [sel, hostId]);

  const list = useMemo(() => {
    if (!rawList) return null;
    return mergeHistoryWithLiveSessions(rawList, liveSessions);
  }, [rawList, liveSessions]);

  const { inRange, filtered, importedHidden } = useMemo(
    () =>
      filterHistoryEntries(list ?? [], {
        dir,
        home,
        tool,
        q,
        hideImported,
        range,
      }),
    [list, dir, home, tool, q, hideImported, range],
  );

  // Sync currently selected item metadata when list updates
  useEffect(() => {
    if (!sel || !list) return;
    const updated = list.find((x) => (x.agent ?? x.tool) === (sel.agent ?? sel.tool) && x.id === sel.id);
    if (updated && updated.importedSessionId !== sel.importedSessionId) {
      setSel(updated);
    }
  }, [list, sel]);

  // Prune any selected keys that are no longer importable or visible
  const importableByKey = useMemo(() => {
    const m = new Map<string, HistoryEntry>();
    for (const h of filtered) {
      if (!h.importedSessionId) m.set(entryKey(h), h);
    }
    return m;
  }, [filtered]);

  const activeSelected = useMemo(() => {
    const items: HistoryEntry[] = [];
    for (const k of selectedKeys) {
      const h = importableByKey.get(k);
      if (h) items.push(h);
    }
    return items;
  }, [selectedKeys, importableByKey]);

  const selectedProjectCount = useMemo(() => {
    const roots = new Set<string>();
    for (const h of activeSelected) {
      roots.add(normDir(h.projectRoot || h.cwd || '__unknown__', home));
    }
    return roots.size;
  }, [activeSelected, home]);

  const counts = useMemo(() => {
    const c: Record<string, number> = {};
    for (const h of inRange) {
      if (hideImported && h.importedSessionId) continue;
      const k = h.agent ?? h.tool;
      c[k] = (c[k] ?? 0) + 1;
    }
    return c;
  }, [inRange, hideImported]);

  const totalTabCount = useMemo(() => {
    if (!list) return null;
    return inRange.filter((h) => !(hideImported && h.importedSessionId)).length;
  }, [list, inRange, hideImported]);

  const visibleTools = useMemo(() => {
    const ordered: AgentId[] = [];
    const seen = new Set<string>();
    const add = (tk: string) => {
      if (!seen.has(tk)) {
        seen.add(tk);
        ordered.push(tk);
      }
    };
    for (const tk of toolsList) add(tk);
    for (const tk of Object.keys(counts)) add(tk);
    for (const tk of pending) add(tk);
    for (const tk of syncingTools) add(tk);
    const availSet = new Set<string>(
      hello?.agents?.length
        ? hello.agents.filter((a) => !a.custom && a.available).map((a) => a.id)
        : (hello?.tools ?? []).filter((x) => x.available).map((x) => x.kind),
    );
    return ordered.filter(
      (tk) =>
        (counts[tk] ?? 0) > 0 ||
        pending.includes(tk) ||
        syncingTools.includes(tk) ||
        !hello ||
        availSet.has(tk),
    );
  }, [toolsList, counts, pending, syncingTools, hello]);

  const projectGroups = useMemo(
    () => groupHistoryByProject(filtered.slice(0, limit), home, toolsList),
    [filtered, limit, home, toolsList],
  );

  const toImportItem = (h: HistoryEntry, mode?: 'structured' | 'terminal'): HistoryImportItem => ({
    agent: h.agent ?? h.tool,
    tool: h.tool,
    id: h.id,
    cwd: h.cwd || '~',
    title: h.title,
    updatedAt: h.updatedAt,
    mode,
  });

  const markImportedLocally = (results: { agent?: string; tool: string; externalId: string; sessionId: string; error?: string | null }[]) => {
    const map = new Map<string, string>();
    for (const r of results) {
      if (!r.error && r.sessionId) map.set(`${r.agent ?? r.tool}::${r.externalId}`, r.sessionId);
    }
    if (!map.size) return;
    setRawList((old) =>
      old
        ? old.map((h) => {
            const sid = map.get(entryKey(h));
            return sid ? { ...h, importedSessionId: sid } : h;
          })
        : old,
    );
  };

  const importAndContinue = async (h: HistoryEntry, mode?: 'structured' | 'terminal') => {
    if (h.importedSessionId && !mode) {
      navigate({ kind: 'session', hostId, sessionId: h.importedSessionId });
      return;
    }
    const k = entryKey(h);
    setBusyKey(k);
    try {
      const res = await rpc<HistoryImportResponse>(hostId, 'history.import', {
        items: [toImportItem(h, mode)],
        launch: true,
      });
      const first = res.results[0];
      if (first?.error || first?.errorDetail) {
        errorToast(trErr(first.error ?? '', first.errorDetail));
        return;
      }
      if (first?.sessionId) {
        markImportedLocally(res.results);
        navigate({ kind: 'session', hostId, sessionId: first.sessionId });
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyKey(null);
    }
  };

  const importSilently = async (items: HistoryEntry[]) => {
    if (!items.length || busyImport) return;
    setBusyImport(true);
    try {
      const res = await rpc<HistoryImportResponse>(hostId, 'history.import', {
        items: items.map((h) => toImportItem(h)),
        launch: false,
      });
      markImportedLocally(res.results);
      setSelectedKeys((prev) => {
        const next = new Set(prev);
        for (const r of res.results) {
          if (!r.error) next.delete(`${r.agent ?? r.tool}::${r.externalId}`);
        }
        return next;
      });
      const firstErrItem = res.results.find((r) => r.error || r.errorDetail);
      const firstErr = firstErrItem ? trErr(firstErrItem.error ?? '', firstErrItem.errorDetail) : '';
      if (res.failed > 0) {
        if (res.imported === 0 && res.skipped === 0) {
          errorToast(firstErr || t('batchImportFailed'));
        } else if (res.skipped > 0) {
          errorToast(t('batchImportedAllCounts', { imported: res.imported, skipped: res.skipped, failed: res.failed }));
        } else {
          errorToast(t('batchImportedWithFailed', { imported: res.imported, failed: res.failed }));
        }
      } else {
        toast(
          res.skipped > 0
            ? t('batchImportedWithSkipped', { imported: res.imported, skipped: res.skipped })
            : t('batchImported', { count: res.imported }),
        );
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyImport(false);
    }
  };

  const toggleRow = (h: HistoryEntry) => {
    if (h.importedSessionId) return;
    const k = entryKey(h);
    setSelectedKeys((prev) => {
      const next = new Set(prev);
      if (next.has(k)) next.delete(k);
      else next.add(k);
      return next;
    });
  };

  const toggleGroup = (entries: HistoryEntry[]) => {
    const importable = entries.filter((h) => !h.importedSessionId);
    if (!importable.length) return;
    const allChecked = importable.every((h) => selectedKeys.has(entryKey(h)));
    setSelectedKeys((prev) => {
      const next = new Set(prev);
      for (const h of importable) {
        if (allChecked) next.delete(entryKey(h));
        else next.add(entryKey(h));
      }
      return next;
    });
  };

  const openMoreContinueMenu = (e: React.MouseEvent<HTMLElement>, h: HistoryEntry) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
      {
        label: t('continueInTerminal'),
        icon: 'terminal',
        run: () => void importAndContinue(h, 'terminal'),
      },
      {
        label: t('moreLaunchOptions'),
        icon: 'settings',
        run: () => {
          const isCustomAcp = !!h.agent?.startsWith('acp:');
          openNewSession({
            hostId,
            tool: isCustomAcp ? 'acp' : (h.agent ?? h.tool),
            acpAgentId: isCustomAcp ? h.agent!.slice(4) : undefined,
            cwd: h.cwd || '~',
            resumeId: h.id,
            title: h.title,
          });
        },
      },
    ]);
  };

  const renderRow = (h: HistoryEntry, showFolder: boolean) => {
    const k = entryKey(h);
    const checked = selectedKeys.has(k);
    const imported = !!h.importedSessionId;
    const isSel = !!sel && entryKey(sel) === k;
    const sizeText = formatFileSize(h.fileSize);
    const isRowBusy = busyKey === k;
    const showWt = h.projectRoot && h.cwd && normDir(h.cwd, home) !== normDir(h.projectRoot, home);
    return (
      <div
        key={k}
        className={`hi-row ${isSel ? 'selected' : ''} ${imported ? 'imported' : ''}`}
        onClick={() => setSel(h)}
      >
        <button
          type="button"
          className={`hi-chk ${imported ? 'done' : checked ? 'on' : ''}`}
          disabled={imported}
          title={imported ? t('alreadyInSidebar') : t('selectForBatchImport')}
          onClick={(e) => {
            e.stopPropagation();
            toggleRow(h);
          }}
        >
          {(checked || imported) && <Icon name="check" size={11} />}
        </button>
        <ToolBadge
          tool={h.agent ?? h.tool}
          size={20}
          label={agentDisplay(h.agent ?? h.tool).label}
          color={agentDisplay(h.agent ?? h.tool).color}
        />
        <div className="hi-row-main">
          <div className="hi-row-title truncate">{h.title || getT('util')('untitledSession')}</div>
          <div className="hi-row-meta truncate">
            {showFolder && (
              <>
                <span>{shortPath(h.cwd, home) || t('unknownFolder')}</span>
                <span>·</span>
              </>
            )}
            <span>{timeAgo(h.updatedAt)}</span>
            {h.messageCount ? (
              <>
                <span>·</span>
                <span>{t('turnsCount', { count: h.messageCount })}</span>
              </>
            ) : sizeText ? (
              <>
                <span>·</span>
                <span>{sizeText}</span>
              </>
            ) : null}
            {!h.readable && (
              <>
                <span>·</span>
                <span>{t('replayOnOpen')}</span>
              </>
            )}
            {showWt && h.branch && <span className="hi-wt-tag">{t('wtTag', { branch: h.branch })}</span>}
          </div>
        </div>
        {imported ? (
          <button
            type="button"
            className="hi-row-cta hi-row-open"
            onClick={(e) => {
              e.stopPropagation();
              navigate({ kind: 'session', hostId, sessionId: h.importedSessionId! });
            }}
          >
            {t('openInSidebar')}
          </button>
        ) : (
          <button
            type="button"
            className={`hi-row-cta ${isSel ? 'primary' : ''}`}
            disabled={isRowBusy}
            onClick={(e) => {
              e.stopPropagation();
              void importAndContinue(h);
            }}
          >
            {isRowBusy ? <span className="spinner mini" /> : isSel ? t('importAndContinueShort') : t('continueShort')}
          </button>
        )}
      </div>
    );
  };

  return (
    <div className={`page split hi-page ${sel ? 'has-sel' : ''}`} data-lang={lang}>
      <div className="hi-workspace">
        {/* Top Header */}
        <div className="hi-head">
          <div className="hi-title-row">
            <h2>{t('history')}</h2>
            {hostName && (
              <span className="hi-host-chip">
                <Icon name="server" size={12} />
                <span>{hostName}</span>
              </span>
            )}
            {elapsedMs !== null && pending.length === 0 && (
              <span className="hi-status-pill ok">
                <span className="hi-dot" />
                {t('localIndexReady', { ms: elapsedMs })}
              </span>
            )}
            {pending.length > 0 && (
              <span
                className="hi-status-pill sync"
                title={pending.map((tk) => agentLabel(tk)).join(getT('util')('listSep'))}
              >
                <span className="spinner mini" />
                {pending.length > 2
                  ? tap('scanningCount', { count: pending.length })
                  : `${t('reading')} ${pending.map((tk) => agentLabel(tk)).join(getT('util')('listSep'))}…`}
              </span>
            )}
            {syncingTools.length > 0 && (
              <span
                className="hi-status-pill sync"
                title={syncingTools.map((tk) => agentLabel(tk)).join(getT('util')('listSep'))}
              >
                <span className="spinner mini" />
                {syncingTools.length > 2
                  ? tap('syncingCount', { count: syncingTools.length })
                  : t('bgSyncing', { tools: syncingTools.map((tk) => agentLabel(tk)).join(getT('util')('listSep')) })}
              </span>
            )}
            <div className="hi-head-right">
              <button
                type="button"
                className="btn small"
                disabled={pending.length > 0}
                onClick={() => load(true, includeNoise)}
                title={t('refresh')}
              >
                <Icon name="refresh" size={14} />
                <span>{t('rescan')}</span>
              </button>
            </div>
          </div>

          {dir && (
            <div className="history-dir" title={dir}>
              <Icon name="folder" size={13} />
              <span className="truncate grow">
                {shortPath(dir, home)}
                {t('includingSubfolders')}
              </span>
              <button type="button" className="icon-btn" title={t('allFolders')} onClick={() => setDir('')}>
                <Icon name="x" size={13} />
              </button>
            </div>
          )}

          {/* Toolbar */}
          <div className="hi-toolbar">
            <div className="hi-search-wrap">
              <Icon name="search" size={14} />
              <input
                value={q}
                onChange={(e) => setQ(e.target.value)}
                placeholder={dir ? t('searchTitlesInThisFolder') : t('searchProjectsOrTitles')}
                autoFocus={!!dir}
              />
              {q && (
                <button type="button" className="icon-btn" onClick={() => setQ('')} title={t('clear')}>
                  <Icon name="x" size={12} />
                </button>
              )}
            </div>

            <div className="hi-seg" role="group" aria-label={t('timeRange')}>
              {(['7d', '30d', 'all'] as HistoryRange[]).map((r) => (
                <button key={r} type="button" className={range === r ? 'active' : ''} onClick={() => setRange(r)}>
                  {t(`range_${r}`)}
                </button>
              ))}
            </div>

            <div className="hi-seg" role="group" aria-label={t('groupMode')}>
              <button type="button" className={layout === 'project' ? 'active' : ''} onClick={() => setLayout('project')}>
                {t('byProject')}
              </button>
              <button type="button" className={layout === 'time' ? 'active' : ''} onClick={() => setLayout('time')}>
                {t('byTime')}
              </button>
            </div>

            <button
              type="button"
              className="hi-hide-toggle"
              onClick={() => setHideImported((v) => !v)}
              aria-pressed={hideImported}
            >
              <span className={`hi-chk ${hideImported ? 'on' : ''}`}>{hideImported && <Icon name="check" size={11} />}</span>
              <span>{t('hideImported', { count: importedHidden })}</span>
            </button>
          </div>

          {/* Tool Filter Strip */}
          <div className="hi-tool-pills">
            <AgentFilterStrip
              items={visibleTools.map((tk) => {
                const disp = agentDisplay(tk);
                return {
                  id: tk,
                  label: disp.label,
                  color: disp.color,
                  count: counts[tk] ?? 0,
                  pending: pending.includes(tk),
                };
              })}
              activeId={tool}
              onSelect={setTool}
              allLabel={t('all')}
              allCount={totalTabCount}
              maxVisible={maxFilterVisible}
              freezeOrder={pending.length > 0}
              keepZeroCountInOverflow
            />
          </div>
        </div>

        {/* Split Main Content */}
        <div className="hi-body">
          <div className="hi-list-pane">
            <div className={`hi-list-scroll ${activeSelected.length > 0 ? 'has-batch' : ''}`}>
              {layout === 'project' ? (
                projectGroups.map((g) => {
                  const collapsed = !!collapsedProjects[g.key];
                  const importable = g.entries.filter((h) => !h.importedSessionId);
                  const checkedInGroup = importable.filter((h) => selectedKeys.has(entryKey(h))).length;
                  const allChecked = importable.length > 0 && checkedInGroup === importable.length;
                  const someChecked = checkedInGroup > 0 && !allChecked;
                  return (
                    <div key={g.key} className="hi-proj-card">
                      <div
                        className={`hi-proj-head ${collapsed ? 'collapsed' : ''}`}
                        onClick={() => setCollapsedProjects((p) => ({ ...p, [g.key]: !p[g.key] }))}
                      >
                        <span className={`chev ${collapsed ? '' : 'open'}`}>
                          <Icon name="chevron" size={12} />
                        </span>
                        <Icon name="folder" size={14} />
                        <span className="hi-proj-name truncate">{g.name || t('unknownFolder')}</span>
                        {g.path && <span className="hi-proj-path truncate">{shortPath(g.path, home)}</span>}
                        {g.branch && <span className="hi-git-pill">{g.branch}</span>}
                        {g.worktreeCount > 0 && (
                          <span className="hi-wt-pill">{t('worktreesMerged', { count: g.worktreeCount })}</span>
                        )}
                        {collapsed && (
                          <AgentBadgeStack
                            className="hi-mini-badges"
                            max={4}
                            size={15}
                            items={g.tools.map((tk) => {
                              const d = agentDisplay(tk);
                              return { id: tk, label: d.label, color: d.color };
                            })}
                          />
                        )}
                        <div className="hi-proj-right">
                          <span>
                            {g.importableCount > 0
                              ? t('importableCount', { count: g.importableCount })
                              : t('entriesCount', { count: g.entries.length })}
                          </span>
                          {importable.length > 0 && (
                            <button
                              type="button"
                              className={`hi-chk ${allChecked ? 'on' : someChecked ? 'ind' : ''}`}
                              title={t('selectProjectSessions')}
                              onClick={(e) => {
                                e.stopPropagation();
                                toggleGroup(g.entries);
                              }}
                            >
                              {allChecked && <Icon name="check" size={11} />}
                              {someChecked && <span className="hi-ind-bar" />}
                            </button>
                          )}
                        </div>
                      </div>
                      {!collapsed && g.entries.map((h) => renderRow(h, false))}
                    </div>
                  );
                })
              ) : (
                <div className="hi-proj-card">{filtered.slice(0, limit).map((h) => renderRow(h, true))}</div>
              )}

              {filtered.length > limit && (
                <button type="button" className="btn more-btn" onClick={() => setLimit((n) => n + PAGE)}>
                  {t('showMoreLeft', { v: filtered.length - limit })}
                </button>
              )}

              {list && pending.length === 0 && filtered.length === 0 && (
                <div className="hi-empty muted">
                  <p>
                    {dir && !q && !tool
                      ? t('noHistoryInThisFolder')
                      : hideImported && importedHidden > 0
                        ? t('allImportedHidden', { count: importedHidden })
                        : t('nothingHere')}
                  </p>
                  {hideImported && importedHidden > 0 && (
                    <button type="button" className="btn small" onClick={() => setHideImported(false)}>
                      {t('showImportedNow')}
                    </button>
                  )}
                </div>
              )}

              {(noiseCount > 0 || includeNoise) && (
                <div className="hi-noise-note">
                  <span>{includeNoise ? t('showingNoiseEntries') : t('filteredNoiseEntries', { count: noiseCount })}</span>
                  <button
                    type="button"
                    className="link-btn"
                    onClick={() => setIncludeNoise((v) => !v)}
                  >
                    {includeNoise ? t('hideNoise') : t('showNoise')}
                  </button>
                </div>
              )}
            </div>

            {activeSelected.length > 0 && (
              <div className="hi-batch-bar">
                <div className="hi-batch-left">
                  <div className="hi-batch-title">
                    {t('selectedSummary', { count: activeSelected.length, projects: selectedProjectCount })}
                  </div>
                  <div className="hi-batch-sub">{t('silentImportHint')}</div>
                </div>
                <div className="hi-batch-actions">
                  <button type="button" className="btn small" onClick={() => setSelectedKeys(new Set())}>
                    {t('clearSelection')}
                  </button>
                  <button
                    type="button"
                    className="btn primary small"
                    disabled={busyImport}
                    onClick={() => void importSilently(activeSelected)}
                  >
                    {busyImport ? <span className="spinner mini" /> : <Icon name="download" size={13} />}
                    <span>{t('batchImportAction', { count: activeSelected.length })}</span>
                  </button>
                </div>
              </div>
            )}
          </div>

          {/* Right Preview Inspector */}
          <div className="split-detail hi-detail">
            {sel ? (
              <>
                <div className="hi-pv-head">
                  <div className="hi-pv-title-row">
                    <button type="button" className="icon-btn show-mobile" onClick={() => setSel(null)}>
                      <Icon name="x" />
                    </button>
                    <ToolBadge
                      tool={sel.agent ?? sel.tool}
                      size={22}
                      label={agentDisplay(sel.agent ?? sel.tool).label}
                      color={agentDisplay(sel.agent ?? sel.tool).color}
                    />
                    <div className="hi-pv-title">{sel.title || getT('util')('untitledSession')}</div>
                  </div>
                  <div className="hi-pv-chips">
                    {sel.cwd && <span className="hi-pv-chip">{shortPath(sel.cwd, home)}</span>}
                    <span className="hi-pv-chip">{agentLabel(sel.agent ?? sel.tool)}</span>
                    <span className="hi-pv-chip">{timeAgo(sel.updatedAt)}</span>
                    <span className="hi-pv-chip">{sel.id.slice(0, 8)}</span>
                    {sel.fileSize ? <span className="hi-pv-chip">{formatFileSize(sel.fileSize)}</span> : null}
                  </div>
                </div>

                {sel.readable ? (
                  preview ? (
                    <div className="hi-pv-chat-wrap">
                      <ChatView events={preview.events} live={new Map()} onAnswer={() => {}} />
                      {preview.truncated && (
                        <div className="hi-pv-notice">
                          <Icon name="history" size={14} />
                          <span>
                            {t('previewTruncatedNotice', {
                              count: preview.events.length,
                              size: formatFileSize(preview.fileSize) || '—',
                            })}
                          </span>
                        </div>
                      )}
                    </div>
                  ) : (
                    <div className="muted pad">{t('loading')}</div>
                  )
                ) : (
                  <div className="center-msg">
                    <ToolBadge
                      tool={sel.agent ?? sel.tool}
                      size={32}
                      label={agentDisplay(sel.agent ?? sel.tool).label}
                      color={agentDisplay(sel.agent ?? sel.tool).color}
                    />
                    <p>{t('historyIsShownAfterYou', { v: agentLabel(sel.agent ?? sel.tool) })}</p>
                    {sel.importedSessionId ? (
                      <button
                        type="button"
                        className="btn primary"
                        onClick={() => navigate({ kind: 'session', hostId, sessionId: sel.importedSessionId! })}
                      >
                        {t('openExistingSession')}
                      </button>
                    ) : (
                      <button
                        type="button"
                        className="btn primary"
                        disabled={busyKey === entryKey(sel)}
                        onClick={() => void importAndContinue(sel)}
                      >
                        <Icon name="play" size={14} /> {t('importAndContinue')}
                      </button>
                    )}
                  </div>
                )}

                <div className="hi-pv-foot">
                  {sel.importedSessionId ? (
                    <button
                      type="button"
                      className="btn primary grow"
                      onClick={() => navigate({ kind: 'session', hostId, sessionId: sel.importedSessionId! })}
                    >
                      {t('openExistingSession')}
                    </button>
                  ) : (
                    <>
                      <div className="hi-split-btn">
                        <button
                          type="button"
                          className="hi-split-main"
                          disabled={busyKey === entryKey(sel)}
                          onClick={() => void importAndContinue(sel)}
                        >
                          {busyKey === entryKey(sel) ? (
                            <span className="spinner mini" />
                          ) : (
                            <Icon name="play" size={13} />
                          )}
                          <span>{t('importAndContinue')}</span>
                        </button>
                        <button
                          type="button"
                          className="hi-split-caret"
                          title={t('moreLaunchOptions')}
                          onClick={(e) => openMoreContinueMenu(e, sel)}
                        >
                          <Icon name="down" size={12} />
                        </button>
                      </div>
                      <button
                        type="button"
                        className="btn"
                        disabled={busyImport}
                        onClick={() => void importSilently([sel])}
                      >
                        {t('silentImportOne')}
                      </button>
                    </>
                  )}
                </div>
              </>
            ) : (
              <div className="center-msg muted">{t('selectASessionToView')}</div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
