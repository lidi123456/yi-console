import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { writeClipboard } from '../../clipboard';
import { getComposerSnapshot, setComposerRefs, subscribeComposer } from '../../composerState';
import { addContextRefToChat, type ContextRef } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import { normalizeReviewPath } from '../../reviewState';
import { skey as sessionKeyOf, toast } from '../../store';
import { rpc } from '../../transport';
import { lsGet, lsSet } from '../../util';
import { PaneDiff } from '../DiffView';
import { Icon } from '../Icon';
import { askText, openMenu } from '../Overlay';
import { FileIcon } from '../fileIcons';

const tx = getT('filePanel');
const EMPTY_COMPOSER_SNAP: { refs: ContextRef[] } = { refs: [] };

export interface CombinedDiffEntry {
  rel: string;
  abs: string;
  /** Session-relative display path (matching MergeDiff/Composer context refs even across worktrees). */
  refPath?: string;
  status: string;
  added?: number | null;
  deleted?: number | null;
  oldPath?: string;
}

export type CombinedDiffScope = 'uncommitted' | 'branch' | 'turn';

/**
 * Deterministic per-entry fingerprint persisted in localStorage for the "Viewed" checkmark.
 * Intentionally independent of lazy-loaded `diffText` so closing/reopening Combined Diff or
 * lazy-loading off-viewport files never wipes previously reviewed files.
 */
export function diffFingerprint(entry: CombinedDiffEntry): string {
  return `${entry.status}:${entry.added ?? 0}:${entry.deleted ?? 0}:${entry.oldPath ?? ''}`;
}

function hashDiffText(diffText: string): string {
  let h = 2166136261;
  for (let i = 0; i < diffText.length; i++) {
    h ^= diffText.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return (h >>> 0).toString(16);
}

/**
 * Combined Diff continuous review view: stacks all changed files vertically with sticky headers,
 * persistent Viewed checkboxes (resetting on content change), viewport IntersectionObserver lazy diff fetching
 * across Uncommitted / Branch / Turn scopes, and quick inline comment injection into the session Composer.
 */
/** Parse the real new-file line span from unified diff hunk headers (`@@ -a,b +c,d @@`). */
export function diffNewLineRange(unified: string): { fromLine: number; toLine: number } {
  if (!unified) return { fromLine: 1, toLine: 1 };
  let minFrom = Infinity;
  let maxTo = 0;
  const re = /^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@/gm;
  let m: RegExpExecArray | null;
  while ((m = re.exec(unified)) !== null) {
    const start = Number(m[1]);
    const count = m[2] === undefined ? 1 : Number(m[2]);
    const from = Math.max(1, start);
    const to = count === 0 ? from : from + count - 1;
    if (from < minFrom) minFrom = from;
    if (to > maxTo) maxTo = to;
  }
  if (!Number.isFinite(minFrom)) return { fromLine: 1, toLine: 1 };
  return { fromLine: minFrom, toLine: Math.max(minFrom, maxTo) };
}

export function CombinedDiffView({
  hostId,
  cwd,
  sessionId,
  scope = 'uncommitted',
  branchBase,
  turnBaseRef,
  turnEndRef,
  refreshRev = '',
  entries,
  initialDiffs,
  onOpenSingleFile,
  onClose,
}: {
  hostId: string;
  cwd: string;
  sessionId?: string;
  scope?: CombinedDiffScope;
  branchBase?: string;
  turnBaseRef?: string;
  turnEndRef?: string;
  refreshRev?: string;
  entries: CombinedDiffEntry[];
  initialDiffs: Record<string, string | null>;
  onOpenSingleFile: (absPath: string) => void;
  onClose?: () => void;
}) {
  useLang();
  const sKey = sessionId ? sessionKeyOf(hostId, sessionId) : '';
  const composerSnap = useSyncExternalStore(
    useCallback((cb: () => void) => (sKey ? subscribeComposer(sKey, cb) : () => {}), [sKey]),
    () => (sKey ? getComposerSnapshot(sKey) : EMPTY_COMPOSER_SNAP),
    () => (sKey ? getComposerSnapshot(sKey) : EMPTY_COMPOSER_SNAP),
  );
  const humanReviewsByPath = useMemo(() => {
    const map = new Map<string, ContextRef[]>();
    for (const r of composerSnap.refs) {
      if (r.kind !== 'review' || r.reviewSource || r.commit) continue;
      const k = normalizeReviewPath(r.path);
      if (!k) continue;
      const arr = map.get(k);
      if (arr) arr.push(r);
      else map.set(k, [r]);
    }
    return map;
  }, [composerSnap.refs]);
  const scopeTag =
    scope === 'turn'
      ? `turn:${turnBaseRef ?? ''}:${turnEndRef ?? ''}`
      : scope === 'branch'
        ? `branch:${branchBase ?? ''}`
        : 'uncommitted';
  const storageKey = `wt-viewed-${hostId}::${cwd}::${scopeTag}`;
  const [viewed, setViewed] = useState<Record<string, string>>(() => lsGet<Record<string, string>>(storageKey, {}));
  const [diffs, setDiffs] = useState<Record<string, string | null>>(() => ({ ...initialDiffs }));
  const [loadingMap, setLoadingMap] = useState<Record<string, boolean>>({});
  const [hideViewed, setHideViewed] = useState(false);
  const [visibleRels, setVisibleRels] = useState<Set<string>>(() => new Set(entries.slice(0, 6).map((e) => e.rel)));
  const listRef = useRef<HTMLDivElement>(null);
  const observerRef = useRef<IntersectionObserver | null>(null);
  const sectionNodesRef = useRef<Map<string, HTMLElement>>(new Map());
  const refCallbacksRef = useRef<Map<string, (el: HTMLElement | null) => void>>(new Map());
  const inFlightRef = useRef<Set<string>>(new Set());
  const epochRef = useRef(0);
  // Tracks content hashes observed in this session so silent edits with unchanged +/- counts still reopen Viewed.
  const loadedHashRef = useRef<Record<string, string>>({});

  useEffect(() => {
    loadedHashRef.current = {};
    setViewed(lsGet<Record<string, string>>(storageKey, {}));
  }, [storageKey]);

  const recordLoadedDiffs = useCallback(
    (incoming: Record<string, string | null | undefined>) => {
      const changedViewed: string[] = [];
      for (const [rel, text] of Object.entries(incoming)) {
        if (text == null) continue;
        const h = hashDiffText(text);
        const prev = loadedHashRef.current[rel];
        if (prev !== undefined && prev !== h) {
          changedViewed.push(rel);
        }
        loadedHashRef.current[rel] = h;
      }
      if (changedViewed.length > 0) {
        setViewed((cur) => {
          let dirty = false;
          const next = { ...cur };
          for (const rel of changedViewed) {
            if (rel in next) {
              delete next[rel];
              dirty = true;
            }
          }
          if (!dirty) return cur;
          lsSet(storageKey, next);
          return next;
        });
      }
    },
    [storageKey],
  );

  // Reset cached diffs when scope, repo, or git revision refreshes so silent content edits update diffs and invalidate Viewed.
  useEffect(() => {
    epochRef.current++;
    inFlightRef.current.clear();
    setLoadingMap({});
    setDiffs({ ...initialDiffs });
    setVisibleRels((prev) => {
      const next = new Set<string>(entries.slice(0, 6).map((e) => e.rel));
      for (const rel of prev) {
        if (entries.some((e) => e.rel === rel)) next.add(rel);
      }
      return next;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, cwd, scopeTag, refreshRev]);

  useEffect(() => {
    if (!initialDiffs) return;
    recordLoadedDiffs(initialDiffs);
    setDiffs((cur) => {
      let changed = false;
      const next = { ...cur };
      for (const [k, v] of Object.entries(initialDiffs)) {
        if (v != null && next[k] !== v) {
          next[k] = v;
          changed = true;
        }
      }
      return changed ? next : cur;
    });
  }, [initialDiffs, recordLoadedDiffs]);

  // Viewport IntersectionObserver: only fetch diffs for files scrolled near the visible viewport
  useEffect(() => {
    const root = listRef.current;
    if (typeof IntersectionObserver === 'undefined') {
      setVisibleRels(new Set(entries.map((e) => e.rel)));
      return;
    }
    const obs = new IntersectionObserver(
      (obsEntries) => {
        const newlyVisible: string[] = [];
        for (const oe of obsEntries) {
          if (oe.isIntersecting) {
            const rel = (oe.target as HTMLElement).dataset.rel;
            if (rel) newlyVisible.push(rel);
          }
        }
        if (newlyVisible.length) {
          setVisibleRels((prev) => {
            let added = false;
            const next = new Set(prev);
            for (const r of newlyVisible) {
              if (!next.has(r)) {
                next.add(r);
                added = true;
              }
            }
            return added ? next : prev;
          });
        }
      },
      { root, rootMargin: '400px 0px' },
    );
    observerRef.current = obs;
    for (const node of sectionNodesRef.current.values()) obs.observe(node);
    return () => {
      obs.disconnect();
      if (observerRef.current === obs) observerRef.current = null;
    };
  }, [entries]);

  const bindSectionRef = useCallback((rel: string) => {
    let cb = refCallbacksRef.current.get(rel);
    if (!cb) {
      cb = (el: HTMLElement | null) => {
        const prev = sectionNodesRef.current.get(rel);
        if (prev && prev !== el) {
          observerRef.current?.unobserve(prev);
          sectionNodesRef.current.delete(rel);
        }
        if (el) {
          sectionNodesRef.current.set(rel, el);
          observerRef.current?.observe(el);
        }
      };
      refCallbacksRef.current.set(rel, cb);
    }
    return cb;
  }, []);

  const entriesByRel = useMemo(() => new Map(entries.map((e) => [e.rel, e])), [entries]);

  const fetchChunk = useCallback(
    async (chunk: string[]) => {
      if (scope === 'turn' && turnBaseRef && turnEndRef) {
        return rpc<{ files?: Array<{ path: string; diff?: string }> }>(hostId, 'git.refDiff', {
          cwd,
          baseRef: turnBaseRef,
          endRef: turnEndRef,
          paths: chunk,
        });
      }
      if (scope === 'branch') {
        return rpc<{ files?: Array<{ path: string; diff?: string }> }>(hostId, 'git.branchDiff', {
          cwd,
          base: branchBase || undefined,
          paths: chunk,
        });
      }
      const reqPaths = new Set<string>();
      for (const r of chunk) {
        reqPaths.add(r);
        const oldP = entriesByRel.get(r)?.oldPath;
        if (oldP) reqPaths.add(oldP);
      }
      return rpc<{ files?: Array<{ path: string; diff?: string }> }>(hostId, 'git.changes', {
        cwd,
        diff: true,
        paths: [...reqPaths],
      });
    },
    [scope, turnBaseRef, turnEndRef, hostId, cwd, branchBase, entriesByRel],
  );

  const visibleKey = useMemo(() => [...visibleRels].sort().join('\n'), [visibleRels]);

  // Lazily fetch diffs only for visible/near-viewport files in small batches of 6
  useEffect(() => {
    const myEpoch = epochRef.current;
    let alive = true;
    const missing = entries
      .map((e) => e.rel)
      .filter((rel) => visibleRels.has(rel) && diffs[rel] == null && !inFlightRef.current.has(rel));
    if (!missing.length) return;

    const batchSize = 6;

    const run = async () => {
      for (let i = 0; i < missing.length && alive && epochRef.current === myEpoch; i += batchSize) {
        const chunk = missing.slice(i, i + batchSize);
        chunk.forEach((r) => inFlightRef.current.add(r));
        setLoadingMap((m) => {
          const next = { ...m };
          chunk.forEach((r) => {
            next[r] = true;
          });
          return next;
        });
        try {
          const res = await fetchChunk(chunk);
          if (!alive || epochRef.current !== myEpoch) return;
          const got: Record<string, string> = {};
          for (const f of res?.files ?? []) {
            if (typeof f.path === 'string') got[f.path] = f.diff ?? '';
          }
          for (const r of chunk) {
            if (!(r in got)) got[r] = '';
          }
          recordLoadedDiffs(got);
          setDiffs((cur) => ({ ...cur, ...got }));
        } catch {
          if (!alive || epochRef.current !== myEpoch) return;
          setDiffs((cur) => {
            const next = { ...cur };
            for (const r of chunk) if (!(r in next)) next[r] = '';
            return next;
          });
        } finally {
          chunk.forEach((r) => inFlightRef.current.delete(r));
          if (alive && epochRef.current === myEpoch) {
            setLoadingMap((m) => {
              const next = { ...m };
              chunk.forEach((r) => {
                delete next[r];
              });
              return next;
            });
          }
        }
      }
    };
    void run();
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, cwd, scopeTag, refreshRev, visibleKey]);

  const isEntryViewed = (entry: CombinedDiffEntry): boolean => {
    const saved = viewed[entry.rel];
    if (!saved) return false;
    return saved === diffFingerprint(entry);
  };

  const toggleViewed = (entry: CombinedDiffEntry) => {
    const fp = diffFingerprint(entry);
    setViewed((cur) => {
      const next = { ...cur };
      if (next[entry.rel] === fp) delete next[entry.rel];
      else next[entry.rel] = fp;
      lsSet(storageKey, next);
      return next;
    });
  };

  const reviewedCount = useMemo(
    () => entries.reduce((acc, e) => acc + (isEntryViewed(e) ? 1 : 0), 0),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, viewed],
  );

  const visibleEntries = useMemo(
    () => (hideViewed ? entries.filter((e) => !isEntryViewed(e)) : entries),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, hideViewed, viewed],
  );

  const allReviewed = entries.length > 0 && reviewedCount === entries.length;

  const toggleMarkAllViewed = () => {
    setViewed((cur) => {
      const next = { ...cur };
      if (allReviewed) {
        for (const e of entries) delete next[e.rel];
      } else {
        for (const e of entries) next[e.rel] = diffFingerprint(e);
      }
      lsSet(storageKey, next);
      return next;
    });
  };

  const jumpToFile = (relPath: string) => {
    const entry = entriesByRel.get(relPath);
    if (entry && hideViewed && isEntryViewed(entry)) {
      setHideViewed(false);
    }
    setVisibleRels((prev) => {
      if (prev.has(relPath)) return prev;
      const next = new Set(prev);
      next.add(relPath);
      return next;
    });
    requestAnimationFrame(() => {
      sectionNodesRef.current.get(relPath)?.scrollIntoView({ behavior: 'smooth', block: 'start' });
    });
  };

  const openJumpMenu = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (!entries.length) return;
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.left, clientY: r.bottom + 4 },
      entries.map((entry) => ({
        label: entry.rel,
        hint: [entry.added ? `+${entry.added}` : '', entry.deleted ? `-${entry.deleted}` : ''].filter(Boolean).join(' '),
        active: isEntryViewed(entry),
        icon: isEntryViewed(entry) ? 'check' : 'file',
        run: () => jumpToFile(entry.rel),
      })),
    );
  };

  const addFileComment = async (entry: CombinedDiffEntry) => {
    if (!sessionId) return;
    const comment = (
      await askText({
        title: tx('addInlineReviewCommentTitle'),
        label: entry.refPath || entry.rel,
        placeholder: tx('addInlineReviewCommentPh'),
      })
    )?.trim();
    if (!comment) return;
    let rawDiff = diffs[entry.rel];
    if (rawDiff == null) {
      const myEpoch = epochRef.current;
      try {
        const res = await fetchChunk([entry.rel]);
        const found = (res?.files ?? []).find((f) => f.path === entry.rel)?.diff ?? '';
        rawDiff = found;
        if (epochRef.current === myEpoch) {
          recordLoadedDiffs({ [entry.rel]: found });
          setDiffs((cur) => (cur[entry.rel] == null ? { ...cur, [entry.rel]: found } : cur));
        }
      } catch {
        rawDiff = '';
      }
    }
    const { fromLine, toLine } = diffNewLineRange(rawDiff);
    addContextRefToChat(
      sessionId,
      {
        kind: 'review',
        path: entry.refPath || entry.rel,
        fromLine,
        toLine,
        added: entry.added ?? undefined,
        deleted: entry.deleted ?? undefined,
        comment,
        content: rawDiff.slice(0, 6000) || entry.rel,
      },
      { focus: false },
    );
  };

  const addHunkToChat = (
    entry: CombinedDiffEntry,
    hunk: { fromLine: number; toLine: number; added?: number; deleted?: number; content: string },
  ) => {
    if (!sessionId) return;
    addContextRefToChat(
      sessionId,
      {
        kind: 'diff',
        path: entry.refPath || entry.rel,
        fromLine: hunk.fromLine,
        toLine: hunk.toLine,
        added: hunk.added,
        deleted: hunk.deleted,
        content: hunk.content,
      },
      { focus: true },
    );
  };

  return (
    <div className="cdiff-wrap">
      <div className="wp-head cdiff-top">
        <div className="cdiff-progress">
          <Icon name="diff" size={14} />
          <strong className="truncate">{tx('combinedDiffTitle')}</strong>
          {entries.length > 0 && (
            <button type="button" className="cdiff-jump-btn" onClick={openJumpMenu} title={tx('jumpToFile')}>
              <span>{tx('jumpToFile')}</span>
              <Icon name="down" size={10} />
            </button>
          )}
          <span className="cdiff-pill mono">
            {tx('combinedDiffReviewedCount', { done: reviewedCount, total: entries.length })}
          </span>
        </div>
        <div className="cdiff-top-acts">
          <label className="cdiff-toggle">
            <input type="checkbox" checked={hideViewed} onChange={(e) => setHideViewed(e.target.checked)} />
            <span>{tx('hideViewedFiles')}</span>
          </label>
          {entries.length > 0 && (
            <button type="button" className="btn small ghost cdiff-mark-all" onClick={toggleMarkAllViewed}>
              {allReviewed ? tx('unmarkAllViewed') : tx('markAllViewed')}
            </button>
          )}
          {onClose && (
            <button type="button" className="icon-btn" title={tx('close')} onClick={onClose}>
              <Icon name="x" size={14} />
            </button>
          )}
        </div>
      </div>
      <div className="cdiff-list" ref={listRef}>
        {visibleEntries.length === 0 ? (
          <div className="muted small pad">{entries.length ? tx('allFilesReviewed') : tx('noChanges')}</div>
        ) : (
          visibleEntries.map((entry) => {
            const done = isEntryViewed(entry);
            const diffText = diffs[entry.rel];
            const loading = !!loadingMap[entry.rel];
            const nearViewport = visibleRels.has(entry.rel);
            const stCode = (entry.status || 'M')[0].toUpperCase();
            const k1 = normalizeReviewPath(entry.refPath || entry.rel);
            const k2 = normalizeReviewPath(entry.rel);
            const r1 = k1 ? (humanReviewsByPath.get(k1) ?? []) : [];
            const r2 = k2 && k2 !== k1 ? (humanReviewsByPath.get(k2) ?? []) : [];
            const seenIds = new Set<string>();
            const entryReviews: ContextRef[] = [];
            for (const r of [...r1, ...r2]) {
              if (seenIds.has(r.id)) continue;
              seenIds.add(r.id);
              entryReviews.push(r);
            }
            return (
              <section
                key={entry.rel}
                data-rel={entry.rel}
                ref={bindSectionRef(entry.rel)}
                className={`cdiff-file ${done ? 'viewed' : ''}`}
              >
                <header className="cdiff-file-head">
                  <label className="cdiff-viewed-check">
                    <input type="checkbox" checked={done} onChange={() => toggleViewed(entry)} />
                    <span>{tx('viewedLabel')}</span>
                  </label>
                  <FileIcon name={entry.rel} size={13} />
                  <button
                    type="button"
                    className="cdiff-file-path mono truncate"
                    title={tx('openSingleDiff')}
                    onClick={() => onOpenSingleFile(entry.abs)}
                  >
                    {entry.rel}
                  </button>
                  <span className={`wp-commit-st st-${stCode}`}>{stCode}</span>
                  {(entry.added || entry.deleted) && (
                    <span className="cdiff-stat mono">
                      {!!entry.added && <span className="ls-a">+{entry.added}</span>}
                      {!!entry.deleted && <span className="ls-d">−{entry.deleted}</span>}
                    </span>
                  )}
                  {sessionId && (
                    <button
                      type="button"
                      className="btn small ghost cdiff-comment-btn"
                      onClick={() => void addFileComment(entry)}
                      title={tx('addInlineReviewCommentTitle')}
                    >
                      <Icon name="comment" size={12} />
                      <span>{tx('commentBtn')}</span>
                    </button>
                  )}
                </header>
                {entryReviews.length > 0 && (
                  <div className="cdiff-file-reviews">
                    {entryReviews.map((hr) => (
                      <div key={hr.id} className="human-inline-review">
                        <div className="human-inline-review-head">
                          <Icon name="comment" size={12} />
                          <strong>{tx('myInlineReviewLabel')}</strong>
                          <span className="muted small mono">
                            L{hr.fromLine}
                            {hr.toLine > hr.fromLine ? `-${hr.toLine}` : ''}
                          </span>
                          <div className="grow" />
                          <button
                            type="button"
                            className="btn small ghost"
                            onClick={async () => {
                              const next = (
                                await askText({
                                  title: tx('editInlineReviewTitle'),
                                  label: `${hr.path}:${hr.fromLine}`,
                                  value: hr.comment ?? '',
                                })
                              )?.trim();
                              if (next && sKey) {
                                setComposerRefs(sKey, (cur) =>
                                  cur.map((x) => (x.id === hr.id ? { ...x, comment: next } : x)),
                                );
                              }
                            }}
                          >
                            <Icon name="edit" size={11} />
                          </button>
                          <button
                            type="button"
                            className="btn small ghost"
                            onClick={() =>
                              sKey && setComposerRefs(sKey, (cur) => cur.filter((x) => x.id !== hr.id))
                            }
                          >
                            <Icon name="x" size={11} />
                          </button>
                        </div>
                        <div className="human-inline-review-body">{hr.comment}</div>
                      </div>
                    ))}
                  </div>
                )}
                {!done && (
                  <div className="cdiff-file-body">
                    {!nearViewport || (loading && diffText == null) || diffText == null ? (
                      <div className="muted small pad">{tx('loadingDiff')}</div>
                    ) : diffText ? (
                      <PaneDiff
                        diff={{ path: entry.rel, unified: diffText }}
                        layout="unified"
                        onAddHunk={sessionId ? (hunk) => addHunkToChat(entry, hunk) : undefined}
                        onCopyHunk={(content) => void writeClipboard(content).then(() => toast(tx('diffCopied')))}
                      />
                    ) : (
                      <div className="muted small pad">{tx('binaryOrEmptyDiff')}</div>
                    )}
                  </div>
                )}
              </section>
            );
          })
        )}
      </div>
    </div>
  );
}
