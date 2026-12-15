import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, trErr, useLang } from '../i18n';
import {
  entryKey,
  fetchHostHistory,
  filterHistoryEntries,
  formatFileSize,
  getHostHistoryCache,
  HISTORY_TOOLS,
  LOCAL_HISTORY_TOOLS,
  mergeHistoryWithLiveSessions,
  normDir,
  setHostHistoryCache,
} from '../historyCache';
import { closeCliImportModal, errorToast, navigate, toast, useStore } from '../store';
import { rpc } from '../transport';
import {
  TOOL_LABEL,
  type HistoryEntry,
  type HistoryImportResponse,
  type ToolKind,
} from '../types';
import { shortPath, timeAgo } from '../util';
import { Icon, ToolBadge } from './Icon';

const t = getT('historyView');

export function ContinueCliModalHost() {
  const modal = useStore((s) => s.cliImportModal);
  useBack(!!modal, closeCliImportModal);
  if (!modal) return null;
  return <ContinueCliModal key={`${modal.hostId}::${modal.cwd ?? ''}`} hostId={modal.hostId} initialCwd={modal.cwd} />;
}

function ContinueCliModal({ hostId, initialCwd }: { hostId: string; initialCwd?: string }) {
  const [, lang] = useLang();
  const liveSessions = useStore((s) => s.sessions[hostId]);
  const hello = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello);
  const home = hello?.home;

  const cached = getHostHistoryCache(hostId);
  const [rawList, setRawList] = useState<HistoryEntry[] | null>(() => cached?.entries ?? null);
  const [elapsedMs, setElapsedMs] = useState<number | null>(() => (cached ? cached.elapsedMs : null));
  const [pending, setPending] = useState<ToolKind[]>([]);
  const [dir, setDir] = useState(initialCwd ?? '');
  const [q, setQ] = useState('');
  const [tool, setTool] = useState<ToolKind | ''>('');
  const [hideImported, setHideImported] = useState(true);
  const [selectedKeys, setSelectedKeys] = useState<Set<string>>(() => new Set());
  const [focusIdx, setFocusIdx] = useState(0);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [busyBatch, setBusyBatch] = useState(false);

  const listRef = useRef<HTMLDivElement>(null);
  const loadGenRef = useRef(0);
  const agentLabel = (tk: string) =>
    hello?.agents?.find((a) => a.id === tk)?.displayName || TOOL_LABEL[tk as ToolKind] || tk;

  const toolsList = useMemo(() => {
    if (hello?.agents && hello.agents.length > 0) {
      return hello.agents
        .filter(
          (a) =>
            !a.custom &&
            a.capabilities.history.supported &&
            ((a.capabilities.history.localListable ?? a.capabilities.history.localReadable) || a.available),
        )
        .map((a) => a.id as ToolKind);
    }
    return HISTORY_TOOLS.filter(
      (k) => LOCAL_HISTORY_TOOLS.includes(k) || !hello || hello.tools.some((x) => x.kind === k && x.available),
    );
  }, [hello]);

  useEffect(() => {
    const gen = ++loadGenRef.current;
    const isAlive = () => loadGenRef.current === gen;
    let maxElapsed = 0;
    setPending(toolsList);

    const finish = (tk: ToolKind) => {
      if (!isAlive()) return;
      setPending((p) => p.filter((x) => x !== tk));
      setRawList((old) => old ?? []);
    };

    fetchHostHistory({
      hostId,
      tools: toolsList,
      cachedFirst: true,
      isAlive,
      onToolDone: (tk, res) => {
        if (res.elapsedMs > maxElapsed) {
          maxElapsed = res.elapsedMs;
          setElapsedMs(maxElapsed);
        }
        setRawList((old) => {
          const next = [...(old ?? []).filter((h) => (h.agent ?? h.tool) !== tk), ...res.entries].sort(
            (a, b) => b.updatedAt - a.updatedAt,
          );
          if (!cached) {
            setHostHistoryCache(hostId, {
              entries: next,
              noiseCount: res.noiseCount,
              elapsedMs: maxElapsed,
              updatedAt: Date.now(),
            });
          }
          return next;
        });
        finish(tk);
      },
      onSyncChange: () => {},
      onToolError: (tk, err) => {
        errorToast(err);
        finish(tk);
      },
    });

    return () => {
      loadGenRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId]);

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
        range: 'all',
      }),
    [list, dir, home, tool, q, hideImported],
  );

  const visibleRows = useMemo(() => filtered.slice(0, 60), [filtered]);

  useEffect(() => {
    setFocusIdx(0);
  }, [q, tool, dir, hideImported]);

  useEffect(() => {
    listRef.current?.querySelector('.qm-row.focused')?.scrollIntoView({ block: 'nearest' });
  }, [focusIdx]);

  const counts = useMemo(() => {
    const c: Record<string, number> = {};
    for (const h of inRange) {
      if (hideImported && h.importedSessionId) continue;
      const k = h.agent ?? h.tool;
      c[k] = (c[k] ?? 0) + 1;
    }
    return c;
  }, [inRange, hideImported]);

  const totalTabCount = useMemo(
    () => inRange.filter((h) => !(hideImported && h.importedSessionId)).length,
    [inRange, hideImported],
  );

  const visibleTools = useMemo(() => {
    const ordered: ToolKind[] = [];
    const seen = new Set<string>();
    const add = (tk: string) => {
      if (!seen.has(tk)) {
        seen.add(tk);
        ordered.push(tk as ToolKind);
      }
    };
    for (const tk of toolsList) add(tk);
    for (const tk of Object.keys(counts)) add(tk);
    for (const tk of pending) add(tk);
    return ordered.filter((tk) => (counts[tk] ?? 0) > 0 || pending.includes(tk));
  }, [toolsList, counts, pending]);

  const selectedItems = useMemo(
    () => visibleRows.filter((h) => !h.importedSessionId && selectedKeys.has(entryKey(h))),
    [visibleRows, selectedKeys],
  );

  const continueOne = async (h: HistoryEntry) => {
    if (h.importedSessionId) {
      closeCliImportModal();
      navigate({ kind: 'session', hostId, sessionId: h.importedSessionId });
      return;
    }
    if (busyKey || busyBatch) return;
    const k = entryKey(h);
    setBusyKey(k);
    try {
      const res = await rpc<HistoryImportResponse>(hostId, 'history.import', {
        items: [
          {
            agent: h.agent ?? h.tool,
            tool: h.tool,
            id: h.id,
            cwd: h.cwd || '~',
            title: h.title,
            updatedAt: h.updatedAt,
          },
        ],
        launch: true,
      });
      const first = res.results[0];
      if (first?.error || first?.errorDetail) {
        errorToast(trErr(first.error ?? '', first.errorDetail));
        return;
      }
      if (first?.sessionId) {
        closeCliImportModal();
        navigate({ kind: 'session', hostId, sessionId: first.sessionId });
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyKey(null);
    }
  };

  const batchImportSelected = async () => {
    if (!selectedItems.length || busyBatch || busyKey) return;
    setBusyBatch(true);
    try {
      const res = await rpc<HistoryImportResponse>(hostId, 'history.import', {
        items: selectedItems.map((h) => ({
          agent: h.agent ?? h.tool,
          tool: h.tool,
          id: h.id,
          cwd: h.cwd || '~',
          title: h.title,
          updatedAt: h.updatedAt,
        })),
        launch: false,
      });
      const map = new Map<string, string>();
      const succeeded = new Set<string>();
      for (const r of res.results) {
        if (!r.error) {
          const k = `${r.agent ?? r.tool}::${r.externalId}`;
          succeeded.add(k);
          if (r.sessionId) map.set(k, r.sessionId);
        }
      }
      if (map.size > 0) {
        setRawList((old) =>
          old ? old.map((h) => (map.has(entryKey(h)) ? { ...h, importedSessionId: map.get(entryKey(h))! } : h)) : old,
        );
      }
      setSelectedKeys((prev) => {
        const next = new Set(prev);
        for (const k of succeeded) next.delete(k);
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
      setBusyBatch(false);
    }
  };

  const toggleCheck = (h: HistoryEntry) => {
    if (h.importedSessionId) return;
    const k = entryKey(h);
    setSelectedKeys((prev) => {
      const next = new Set(prev);
      if (next.has(k)) next.delete(k);
      else next.add(k);
      return next;
    });
  };

  const scopeName = dir ? dir.replace(/\\/g, '/').replace(/\/+$/, '').split('/').filter(Boolean).pop() || dir : '';

  return (
    <div className="modal-bg qm-scrim" data-lang={lang} onMouseDown={closeCliImportModal}>
      <div
        className="modal qm-modal"
        role="dialog"
        aria-modal="true"
        aria-label={t('continueCliTitle')}
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229) return;
          const tag = (e.target as HTMLElement | null)?.tagName;
          const isControl = tag === 'BUTTON' || tag === 'A' || tag === 'SELECT' || tag === 'TEXTAREA';
          if (e.key === 'Escape') {
            e.preventDefault();
            closeCliImportModal();
          } else if (e.key === 'ArrowDown') {
            e.preventDefault();
            setFocusIdx((i) => Math.min(i + 1, Math.max(0, visibleRows.length - 1)));
          } else if (e.key === 'ArrowUp') {
            e.preventDefault();
            setFocusIdx((i) => Math.max(i - 1, 0));
          } else if (e.key === 'Enter' && !isControl && !busyKey && !busyBatch && visibleRows[focusIdx]) {
            e.preventDefault();
            void continueOne(visibleRows[focusIdx]);
          } else if (e.key === ' ' && !isControl && tag !== 'INPUT' && visibleRows[focusIdx]) {
            e.preventDefault();
            toggleCheck(visibleRows[focusIdx]);
          }
        }}
      >
        <div className="qm-head">
          <Icon name="history" size={16} />
          <h3>{t('continueCliTitle')}</h3>
          {dir && (
            <span className="qm-scope-chip" title={dir}>
              <Icon name="folder" size={12} />
              <span className="truncate">{scopeName}</span>
              <button type="button" className="icon-btn" title={t('allFolders')} onClick={() => setDir('')}>
                <Icon name="x" size={11} />
              </button>
            </span>
          )}
          <button
            type="button"
            className="link-btn qm-full-link"
            onClick={() => {
              const targetDir = dir || undefined;
              closeCliImportModal();
              navigate({ kind: 'history', hostId, cwd: targetDir });
            }}
          >
            {t('openFullImportPage')}
          </button>
          <button type="button" className="icon-btn" onClick={closeCliImportModal} title={t('close')}>
            <Icon name="x" size={15} />
          </button>
        </div>

        <div className="qm-filter">
          <div className="hi-search-wrap">
            <Icon name="search" size={14} />
            <input
              autoFocus
              value={q}
              onChange={(e) => setQ(e.target.value)}
              placeholder={t('searchModalPlaceholder')}
            />
            {q && (
              <button type="button" className="icon-btn" onClick={() => setQ('')} title={t('clear')}>
                <Icon name="x" size={12} />
              </button>
            )}
          </div>
          <div className="qm-pills-row">
            <button type="button" className={`qm-pill ${tool === '' ? 'active' : ''}`} onClick={() => setTool('')}>
              {t('all')} {totalTabCount}
            </button>
            {visibleTools.map((tk) => (
              <button
                key={tk}
                type="button"
                className={`qm-pill ${tool === tk ? 'active' : ''}`}
                onClick={() => setTool(tk)}
              >
                <ToolBadge tool={tk} size={14} />
                <span>{agentLabel(tk)}</span>
                <span>{pending.includes(tk) ? '…' : (counts[tk] ?? 0)}</span>
              </button>
            ))}
            <button
              type="button"
              className="qm-only-new"
              onClick={() => setHideImported((v) => !v)}
              aria-pressed={hideImported}
            >
              <span>{t('onlyUnimported')}</span>
              <span className={`qm-sw ${hideImported ? 'on' : ''}`} />
            </button>
          </div>
        </div>

        <div className="qm-list" ref={listRef}>
          {visibleRows.map((h, i) => {
            const k = entryKey(h);
            const imported = !!h.importedSessionId;
            const checked = selectedKeys.has(k);
            const focused = i === focusIdx;
            const showWt = h.projectRoot && h.cwd && normDir(h.cwd, home) !== normDir(h.projectRoot, home);
            const sizeText = formatFileSize(h.fileSize);
            return (
              <div
                key={k}
                className={`qm-row ${focused ? 'focused' : ''} ${imported ? 'imported' : ''}`}
                onMouseMove={() => setFocusIdx(i)}
                onClick={() => void continueOne(h)}
              >
                <button
                  type="button"
                  className={`hi-chk ${imported ? 'done' : checked ? 'on' : ''}`}
                  disabled={imported}
                  onClick={(e) => {
                    e.stopPropagation();
                    toggleCheck(h);
                  }}
                >
                  {(checked || imported) && <Icon name="check" size={11} />}
                </button>
                <ToolBadge tool={h.tool} size={20} />
                <div className="qm-info">
                  <div className="qm-title truncate">{h.title || getT('util')('untitledSession')}</div>
                  <div className="qm-meta truncate">
                    <span>{agentLabel(h.agent ?? h.tool)}</span>
                    {!dir && h.cwd && (
                      <>
                        <span>·</span>
                        <span>{shortPath(h.cwd, home)}</span>
                      </>
                    )}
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
                    {showWt && h.branch && <span className="hi-wt-tag">{t('wtTag', { branch: h.branch })}</span>}
                  </div>
                </div>
                <span className="qm-time">{timeAgo(h.updatedAt)}</span>
                {imported ? (
                  <span className="qm-act imported-btn">{t('openInSidebar')}</span>
                ) : (
                  <span className={`qm-act ${focused ? 'primary' : ''}`}>
                    {busyKey === k ? <span className="spinner mini" /> : focused ? t('continueEnter') : t('continueShortNoArrow')}
                  </span>
                )}
              </div>
            );
          })}
          {!rawList && pending.length > 0 && <div className="muted pad">{t('loading')}</div>}
          {rawList && pending.length === 0 && visibleRows.length === 0 && (
            <div className="hi-empty muted">
              <p>{hideImported && importedHidden > 0 ? t('allImportedHidden', { count: importedHidden }) : t('nothingHere')}</p>
              {hideImported && importedHidden > 0 && (
                <button type="button" className="btn small" onClick={() => setHideImported(false)}>
                  {t('showImportedNow')}
                </button>
              )}
            </div>
          )}
        </div>

        <div className="qm-foot">
          <div className="qm-kbd-hints">
            <span>
              <kbd>{t('kbdUp')}</kbd>
              <kbd>{t('kbdDown')}</kbd> {t('hintSelect')}
            </span>
            <span>
              <kbd>{t('kbdEnter')}</kbd> {t('hintContinue')}
            </span>
            <span>
              <kbd>{t('kbdSpace')}</kbd> {t('hintMultiSelect')}
            </span>
            <span>
              <kbd>{t('kbdEsc')}</kbd> {t('hintClose')}
            </span>
          </div>
          {selectedItems.length > 0 ? (
            <button
              type="button"
              className="btn primary small"
              disabled={busyBatch}
              onClick={() => void batchImportSelected()}
            >
              {busyBatch ? <span className="spinner mini" /> : null}
              <span>{t('batchImportModal', { count: selectedItems.length })}</span>
            </button>
          ) : elapsedMs !== null ? (
            <span className="qm-cache-hit">
              <Icon name="check" size={12} /> {t('cacheHitMs', { ms: elapsedMs })}
            </span>
          ) : null}
        </div>
      </div>
    </div>
  );
}
