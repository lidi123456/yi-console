import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { writeClipboard } from '../../clipboard';
import { getComposerSnapshot, setComposerRefs, subscribeComposer } from '../../composerState';
import { addContextRefToChat, type ContextRef } from '../../contextRefs';
import {
  filePanelViewedKey,
  readFilePanelViewed,
  writeFilePanelViewed,
} from '../../filePanelLayout';
import { getT, useLang } from '../../i18n';
import { normalizeReviewPath } from '../../reviewState';
import { skey as sessionKeyOf, toast } from '../../store';
import { rpc } from '../../transport';
import { PaneDiff } from '../DiffView';
import { Icon } from '../Icon';
import { askText, openMenu } from '../Overlay';
import { FileIcon } from '../fileIcons';

const tx = getT('filePanel');
const EMPTY_REFS: ContextRef[] = [];
/** Default line cap per file inside Combined Diff so huge new files (+1500 lines) render instantaneously. */
const COMBINED_INITIAL_MAX_LINES = 250;
/** Skip parsing giant minified/lockfile diffs (> 350 KB) until explicitly expanded by the user. */
const COMBINED_LARGE_DIFF_BYTES = 350_000;
const INITIAL_MOUNTED_COUNT = 5;
const FETCH_BATCH_SIZE = 4;
const FETCH_DEBOUNCE_MS = 60;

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

/** Estimate an offscreen file body height before first measurement so scrollbar proportions stay steady. */
function estimateBodyHeight(entry: CombinedDiffEntry): number {
  const changed = (entry.added ?? 0) + (entry.deleted ?? 0);
  if (changed <= 0) return 72;
  return Math.min(Math.max(changed * 20 + 48, 72), 340);
}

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

interface HunkPayload {
  fromLine: number;
  toLine: number;
  added?: number;
  deleted?: number;
  content: string;
}

const handleCopyHunkStatic = (content: string) => {
  void writeClipboard(content).then(() => toast(tx('diffCopied')));
};

const CombinedDiffFileCard = memo(
  function CombinedDiffFileCard({
    entry,
    done,
    diffText,
    loading,
    inWindow,
    placeholderHeight,
    expanded,
    entryReviews,
    canComment,
    sectionRef,
    onBodyHeight,
    onToggleViewed,
    onOpenSingleFile,
    onAddFileComment,
    onAddHunk,
    onExpand,
    onEditReview,
    onDeleteReview,
  }: {
  entry: CombinedDiffEntry;
  done: boolean;
  diffText: string | null | undefined;
  loading: boolean;
  inWindow: boolean;
  placeholderHeight: number;
  expanded: boolean;
  entryReviews: ContextRef[];
  canComment: boolean;
  sectionRef: (el: HTMLElement | null) => void;
  onBodyHeight: (rel: string, height: number) => void;
  onToggleViewed: (entry: CombinedDiffEntry) => void;
  onOpenSingleFile: (absPath: string) => void;
  onAddFileComment: (entry: CombinedDiffEntry) => void;
  onAddHunk: (entry: CombinedDiffEntry, hunk: HunkPayload) => void;
  onExpand: (rel: string) => void;
  onEditReview: (hr: ContextRef) => void;
  onDeleteReview: (id: string) => void;
}) {
  useLang();
  const bodyRef = useRef<HTMLDivElement>(null);
  const stCode = (entry.status || 'M')[0].toUpperCase();
  const isGiantDiff = !expanded && typeof diffText === 'string' && diffText.length > COMBINED_LARGE_DIFF_BYTES;

  // Keep FileDiff object & callbacks referentially stable so React.memo(PaneDiff) hits on sibling updates.
  const fileDiff = useMemo(
    () => (diffText ? { path: entry.rel, unified: diffText } : null),
    [entry.rel, diffText],
  );
  const handleAddHunk = useCallback(
    (hunk: HunkPayload) => onAddHunk(entry, hunk),
    [onAddHunk, entry],
  );
  const handleExpand = useCallback(() => onExpand(entry.rel), [onExpand, entry.rel]);

  // Capture rendered body height into parent ref map (no state update) so offscreen placeholders keep scroll steady.
  useLayoutEffect(() => {
    if (!inWindow || done || diffText == null) return;
    const el = bodyRef.current;
    if (!el) return;
    const record = () => {
      const h = el.offsetHeight;
      if (h > 40) onBodyHeight(entry.rel, h);
    };
    record();
    return record;
  }, [inWindow, done, diffText, expanded, entry.rel, onBodyHeight]);

  return (
    <section
      data-rel={entry.rel}
      ref={sectionRef}
      className={`cdiff-file ${done ? 'viewed' : ''}`}
    >
      <header className="cdiff-file-head">
        <label className="cdiff-viewed-check">
          <input type="checkbox" checked={done} onChange={() => onToggleViewed(entry)} />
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
        {canComment && (
          <button
            type="button"
            className="btn small ghost cdiff-comment-btn"
            onClick={() => onAddFileComment(entry)}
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
                  onClick={() => onEditReview(hr)}
                >
                  <Icon name="edit" size={11} />
                </button>
                <button
                  type="button"
                  className="btn small ghost"
                  onClick={() => onDeleteReview(hr.id)}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
              <div className="human-inline-review-body">{hr.comment}</div>
            </div>
          ))}
        </div>
      )}
      {!done &&
        (inWindow ? (
          <div className="cdiff-file-body" ref={bodyRef}>
            {(loading && diffText == null) || diffText == null ? (
              <div className="muted small pad">{tx('loadingDiff')}</div>
            ) : isGiantDiff ? (
              <div className="cdiff-large-guard">
                <span className="muted small">
                  {tx('largeDiffCollapsedHint', { size: Math.round(diffText.length / 1024) })}
                </span>
                <button type="button" className="btn small ghost" onClick={handleExpand}>
                  {tx('expandLargeDiff')}
                </button>
                <button type="button" className="btn small ghost" onClick={() => onOpenSingleFile(entry.abs)}>
                  {tx('openSingleDiff')}
                </button>
              </div>
            ) : fileDiff ? (
              <PaneDiff
                diff={fileDiff}
                layout="unified"
                maxLines={expanded ? undefined : COMBINED_INITIAL_MAX_LINES}
                onShowMore={expanded ? undefined : handleExpand}
                onAddHunk={canComment ? handleAddHunk : undefined}
                onCopyHunk={handleCopyHunkStatic}
              />
            ) : (
              <div className="muted small pad">{tx('binaryOrEmptyDiff')}</div>
            )}
          </div>
        ) : (
          <div className="cdiff-offscreen" style={{ height: placeholderHeight }} aria-hidden="true" />
        ))}
    </section>
  );
},
  (prev, next) =>
    prev.done === next.done &&
    prev.diffText === next.diffText &&
    prev.loading === next.loading &&
    prev.inWindow === next.inWindow &&
    (prev.inWindow || prev.placeholderHeight === next.placeholderHeight) &&
    prev.expanded === next.expanded &&
    prev.entryReviews === next.entryReviews &&
    prev.canComment === next.canComment &&
    prev.sectionRef === next.sectionRef &&
    prev.onBodyHeight === next.onBodyHeight &&
    prev.onToggleViewed === next.onToggleViewed &&
    prev.onOpenSingleFile === next.onOpenSingleFile &&
    prev.onAddFileComment === next.onAddFileComment &&
    prev.onAddHunk === next.onAddHunk &&
    prev.onExpand === next.onExpand &&
    prev.onEditReview === next.onEditReview &&
    prev.onDeleteReview === next.onDeleteReview &&
    prev.entry.rel === next.entry.rel &&
    prev.entry.abs === next.entry.abs &&
    prev.entry.refPath === next.entry.refPath &&
    prev.entry.status === next.entry.status &&
    prev.entry.added === next.entry.added &&
    prev.entry.deleted === next.entry.deleted &&
    prev.entry.oldPath === next.entry.oldPath,
);

/**
 * Combined Diff continuous review view: stacks changed files vertically with sticky headers,
 * persistent Viewed checkboxes (resetting on content change), windowed viewport mounting + debounced
 * lazy diff fetching across Uncommitted / Branch / Turn scopes, and inline comment injection.
 */
export function CombinedDiffView({
  hostId,
  cwd,
  sessionId,
  storageSessionKey,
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
  storageSessionKey?: string;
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
  // Subscribe only to `refs` (never `text`), so typing in the Composer triggers zero CombinedDiff re-renders.
  const composerRefs = useSyncExternalStore(
    useCallback((cb: () => void) => (sKey ? subscribeComposer(sKey, cb) : () => {}), [sKey]),
    () => (sKey ? getComposerSnapshot(sKey).refs : EMPTY_REFS),
    () => (sKey ? getComposerSnapshot(sKey).refs : EMPTY_REFS),
  );
  const humanReviewsByPath = useMemo(() => {
    const map = new Map<string, ContextRef[]>();
    for (const r of composerRefs) {
      if (r.kind !== 'review' || r.reviewSource || r.commit) continue;
      const k = normalizeReviewPath(r.path);
      if (!k) continue;
      const arr = map.get(k);
      if (arr) arr.push(r);
      else map.set(k, [r]);
    }
    return map;
  }, [composerRefs]);

  const reviewsByRel = useMemo(() => {
    const map = new Map<string, ContextRef[]>();
    if (humanReviewsByPath.size === 0) return map;
    for (const entry of entries) {
      const k1 = normalizeReviewPath(entry.refPath || entry.rel);
      const k2 = normalizeReviewPath(entry.rel);
      const r1 = k1 ? (humanReviewsByPath.get(k1) ?? EMPTY_REFS) : EMPTY_REFS;
      const r2 = k2 && k2 !== k1 ? (humanReviewsByPath.get(k2) ?? EMPTY_REFS) : EMPTY_REFS;
      if (r1.length === 0 && r2.length === 0) continue;
      if (r2.length === 0) {
        map.set(entry.rel, r1);
        continue;
      }
      if (r1.length === 0) {
        map.set(entry.rel, r2);
        continue;
      }
      const seenIds = new Set<string>();
      const merged: ContextRef[] = [];
      for (const r of [...r1, ...r2]) {
        if (seenIds.has(r.id)) continue;
        seenIds.add(r.id);
        merged.push(r);
      }
      map.set(entry.rel, merged);
    }
    return map;
  }, [entries, humanReviewsByPath]);

  const scopeTag =
    scope === 'turn'
      ? `turn:${turnBaseRef ?? ''}:${turnEndRef ?? ''}`
      : scope === 'branch'
        ? `branch:${branchBase ?? ''}`
        : 'uncommitted';
  const viewedSessionKey = storageSessionKey || sKey || hostId;
  const storageKey = filePanelViewedKey(viewedSessionKey, cwd, scopeTag);
  const [viewed, setViewed] = useState<Record<string, string>>(() => readFilePanelViewed(viewedSessionKey, cwd, scopeTag));
  const [diffs, setDiffs] = useState<Record<string, string | null>>(() => ({ ...initialDiffs }));
  const [loadingMap, setLoadingMap] = useState<Record<string, boolean>>({});
  const [hideViewed, setHideViewed] = useState(false);
  const [expandedRels, setExpandedRels] = useState<Set<string>>(() => new Set());
  const [mountedRels, setMountedRels] = useState<Set<string>>(
    () => new Set(entries.slice(0, INITIAL_MOUNTED_COUNT).map((e) => e.rel)),
  );

  const listRef = useRef<HTMLDivElement>(null);
  const observerRef = useRef<IntersectionObserver | null>(null);
  const sectionNodesRef = useRef<Map<string, HTMLElement>>(new Map());
  const refCallbacksRef = useRef<Map<string, (el: HTMLElement | null) => void>>(new Map());
  const bodyHeightsRef = useRef<Map<string, number>>(new Map());
  const inFlightRef = useRef<Set<string>>(new Set());
  const staleRelsRef = useRef<Set<string>>(new Set());
  const diffsRef = useRef(diffs);
  diffsRef.current = diffs;
  const mountedRelsRef = useRef(mountedRels);
  mountedRelsRef.current = mountedRels;
  const unmountedRef = useRef(false);
  const epochRef = useRef(0);
  const refreshRevRef = useRef(refreshRev);
  refreshRevRef.current = refreshRev;
  const prevScopeKeyRef = useRef(`${hostId}::${cwd}::${scopeTag}`);
  const prevRefreshRevRef = useRef(refreshRev);
  // Tracks content hashes observed in this session so silent edits with unchanged +/- counts still reopen Viewed.
  const loadedHashRef = useRef<Record<string, string>>({});

  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
    };
  }, []);

  useEffect(() => {
    loadedHashRef.current = {};
    setViewed(readFilePanelViewed(viewedSessionKey, cwd, scopeTag));
  }, [storageKey, viewedSessionKey, cwd, scopeTag]);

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
          writeFilePanelViewed(viewedSessionKey, cwd, scopeTag, next);
          return next;
        });
      }
    },
    [viewedSessionKey, cwd, scopeTag],
  );

  // Hard reset only when repo/scope changes; soft-mark cached diffs stale on background refreshRev polls so
  // live AI sessions do not flash "Loading…" or wipe offscreen diffs every 2 seconds.
  useEffect(() => {
    const scopeKey = `${hostId}::${cwd}::${scopeTag}`;
    const scopeChanged = prevScopeKeyRef.current !== scopeKey;
    const revChanged = prevRefreshRevRef.current !== refreshRev;
    prevScopeKeyRef.current = scopeKey;
    prevRefreshRevRef.current = refreshRev;

    if (scopeChanged) {
      epochRef.current++;
      inFlightRef.current.clear();
      staleRelsRef.current.clear();
      bodyHeightsRef.current.clear();
      setExpandedRels(new Set());
      setLoadingMap({});
      setDiffs({ ...initialDiffs });
      setMountedRels(new Set(entries.slice(0, INITIAL_MOUNTED_COUNT).map((e) => e.rel)));
      if (listRef.current) listRef.current.scrollTop = 0;
      // Re-observe existing sections so reused DOM nodes re-emit intersection against the reset viewport.
      if (observerRef.current) {
        observerRef.current.disconnect();
        for (const node of sectionNodesRef.current.values()) {
          observerRef.current.observe(node);
        }
      }
      return;
    }

    if (revChanged) {
      const validRels = new Set(entries.map((e) => e.rel));
      for (const rel of Object.keys(diffsRef.current)) {
        if (validRels.has(rel)) staleRelsRef.current.add(rel);
      }
      setMountedRels((prev) => {
        let changed = false;
        const next = new Set<string>();
        for (const rel of prev) {
          if (validRels.has(rel)) next.add(rel);
          else changed = true;
        }
        if (next.size === 0 && entries.length > 0) {
          for (const e of entries.slice(0, INITIAL_MOUNTED_COUNT)) next.add(e.rel);
          changed = true;
        }
        return changed ? next : prev;
      });
    }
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
          staleRelsRef.current.delete(k);
          changed = true;
        }
      }
      return changed ? next : cur;
    });
  }, [initialDiffs, recordLoadedDiffs]);

  // Persistent IntersectionObserver: mounts cards within ±900px of the viewport and unmounts far-offscreen
  // diff bodies (keeping measured placeholder heights) so 65+ changed files stay smooth at 60fps.
  useEffect(() => {
    const root = listRef.current;
    if (typeof IntersectionObserver === 'undefined') {
      setMountedRels(new Set(entries.map((e) => e.rel)));
      return;
    }
    const obs = new IntersectionObserver(
      (obsEntries) => {
        const entering: string[] = [];
        const leaving: string[] = [];
        for (const oe of obsEntries) {
          const rel = (oe.target as HTMLElement).dataset.rel;
          if (!rel) continue;
          if (oe.isIntersecting) entering.push(rel);
          else leaving.push(rel);
        }
        if (!entering.length && !leaving.length) return;
        setMountedRels((prev) => {
          let changed = false;
          const next = new Set(prev);
          for (const r of entering) {
            if (!next.has(r)) {
              next.add(r);
              changed = true;
            }
          }
          for (const r of leaving) {
            if (next.has(r)) {
              next.delete(r);
              changed = true;
            }
          }
          return changed ? next : prev;
        });
      },
      { root, rootMargin: '900px 0px' },
    );
    observerRef.current = obs;
    for (const node of sectionNodesRef.current.values()) obs.observe(node);
    return () => {
      obs.disconnect();
      if (observerRef.current === obs) observerRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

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

  const recordBodyHeight = useCallback((rel: string, height: number) => {
    bodyHeightsRef.current.set(rel, height);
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

  const isEntryViewed = useCallback(
    (entry: CombinedDiffEntry): boolean => {
      const saved = viewed[entry.rel];
      if (!saved) return false;
      return saved === diffFingerprint(entry);
    },
    [viewed],
  );

  const activeFetchKey = useMemo(
    () =>
      entries
        .filter((e) => mountedRels.has(e.rel) && (!isEntryViewed(e) || staleRelsRef.current.has(e.rel)))
        .map((e) => `${e.rel}:${isEntryViewed(e) ? 'v' : 'u'}`)
        .join('\n'),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, mountedRels, isEntryViewed, refreshRev],
  );

  // Debounced lazy diff fetch for viewport files (4 files/batch): skips first-time load of already-viewed
  // collapsed files, but still soft-refreshes stale viewed files in viewport so silent same-line-count edits
  // reopen Viewed via loadedHashRef. In-flight chunks commit as long as component is mounted and epoch matches.
  useEffect(() => {
    const myEpoch = epochRef.current;
    const myRev = refreshRev;
    let cancelled = false;
    const timer = window.setTimeout(() => {
      if (cancelled || unmountedRef.current || epochRef.current !== myEpoch) return;
      const targets = entries
        .filter((e) => {
          if (!mountedRelsRef.current.has(e.rel)) return false;
          if (inFlightRef.current.has(e.rel)) return false;
          if (staleRelsRef.current.has(e.rel)) return true;
          return !isEntryViewed(e) && diffsRef.current[e.rel] == null;
        })
        .map((e) => e.rel);
      if (!targets.length) return;

      const run = async () => {
        for (let i = 0; i < targets.length && !cancelled && !unmountedRef.current && epochRef.current === myEpoch; i += FETCH_BATCH_SIZE) {
          // Skip files the user already scrolled past while an earlier batch was in flight.
          const chunk = targets
            .slice(i, i + FETCH_BATCH_SIZE)
            .filter((r) => mountedRelsRef.current.has(r) && !inFlightRef.current.has(r));
          if (!chunk.length) continue;

          chunk.forEach((r) => inFlightRef.current.add(r));
          const initialLoads = chunk.filter((r) => diffsRef.current[r] == null);
          if (initialLoads.length > 0) {
            setLoadingMap((m) => {
              const next = { ...m };
              initialLoads.forEach((r) => {
                next[r] = true;
              });
              return next;
            });
          }
          try {
            const res = await fetchChunk(chunk);
            if (unmountedRef.current || epochRef.current !== myEpoch) return;
            const got: Record<string, string> = {};
            for (const f of res?.files ?? []) {
              if (typeof f.path === 'string') got[f.path] = f.diff ?? '';
            }
            for (const r of chunk) {
              if (!(r in got)) got[r] = '';
              if (refreshRevRef.current === myRev) staleRelsRef.current.delete(r);
            }
            recordLoadedDiffs(got);
            setDiffs((cur) => {
              let changed = false;
              const next = { ...cur };
              for (const [k, v] of Object.entries(got)) {
                if (next[k] !== v) {
                  next[k] = v;
                  changed = true;
                }
              }
              return changed ? next : cur;
            });
          } catch {
            if (unmountedRef.current || epochRef.current !== myEpoch) return;
            setDiffs((cur) => {
              let changed = false;
              const next = { ...cur };
              for (const r of chunk) {
                if (refreshRevRef.current === myRev) staleRelsRef.current.delete(r);
                if (next[r] == null) {
                  next[r] = '';
                  changed = true;
                }
              }
              return changed ? next : cur;
            });
          } finally {
            if (epochRef.current === myEpoch) {
              chunk.forEach((r) => inFlightRef.current.delete(r));
            }
            if (initialLoads.length > 0 && !unmountedRef.current && epochRef.current === myEpoch) {
              setLoadingMap((m) => {
                let changed = false;
                const next = { ...m };
                for (const r of initialLoads) {
                  if (r in next) {
                    delete next[r];
                    changed = true;
                  }
                }
                return changed ? next : m;
              });
            }
          }
        }
      };
      void run();
    }, FETCH_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, cwd, scopeTag, refreshRev, activeFetchKey]);

  const toggleViewed = useCallback(
    (entry: CombinedDiffEntry) => {
      const fp = diffFingerprint(entry);
      setViewed((cur) => {
        const next = { ...cur };
        if (next[entry.rel] === fp) delete next[entry.rel];
        else next[entry.rel] = fp;
        writeFilePanelViewed(viewedSessionKey, cwd, scopeTag, next);
        return next;
      });
    },
    [viewedSessionKey, cwd, scopeTag],
  );

  const expandFile = useCallback((rel: string) => {
    setExpandedRels((prev) => {
      if (prev.has(rel)) return prev;
      const next = new Set(prev);
      next.add(rel);
      return next;
    });
  }, []);

  const reviewedCount = useMemo(
    () => entries.reduce((acc, e) => acc + (isEntryViewed(e) ? 1 : 0), 0),
    [entries, isEntryViewed],
  );

  const visibleEntries = useMemo(
    () => (hideViewed ? entries.filter((e) => !isEntryViewed(e)) : entries),
    [entries, hideViewed, isEntryViewed],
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
      writeFilePanelViewed(viewedSessionKey, cwd, scopeTag, next);
      return next;
    });
  };

  const jumpToFile = (relPath: string) => {
    const entry = entriesByRel.get(relPath);
    if (entry && hideViewed && isEntryViewed(entry)) {
      setHideViewed(false);
    }
    setMountedRels((prev) => {
      if (prev.has(relPath)) return prev;
      const next = new Set(prev);
      next.add(relPath);
      return next;
    });
    requestAnimationFrame(() => {
      sectionNodesRef.current.get(relPath)?.scrollIntoView({ behavior: 'auto', block: 'start' });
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

  const addFileComment = useCallback(
    async (entry: CombinedDiffEntry) => {
      if (!sessionId) return;
      const comment = (
        await askText({
          title: tx('addInlineReviewCommentTitle'),
          label: entry.refPath || entry.rel,
          placeholder: tx('addInlineReviewCommentPh'),
        })
      )?.trim();
      if (!comment) return;
      let rawDiff = diffsRef.current[entry.rel];
      if (rawDiff == null || staleRelsRef.current.has(entry.rel)) {
        const myEpoch = epochRef.current;
        try {
          const res = await fetchChunk([entry.rel]);
          const found = (res?.files ?? []).find((f) => f.path === entry.rel)?.diff ?? '';
          rawDiff = found;
          if (!unmountedRef.current && epochRef.current === myEpoch) {
            staleRelsRef.current.delete(entry.rel);
            recordLoadedDiffs({ [entry.rel]: found });
            setDiffs((cur) => (cur[entry.rel] !== found ? { ...cur, [entry.rel]: found } : cur));
          }
        } catch {
          rawDiff = rawDiff ?? '';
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
    },
    [sessionId, fetchChunk, recordLoadedDiffs],
  );

  const addHunkToChat = useCallback(
    (entry: CombinedDiffEntry, hunk: HunkPayload) => {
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
    },
    [sessionId],
  );

  const handleEditReview = useCallback(
    async (hr: ContextRef) => {
      const next = (
        await askText({
          title: tx('editInlineReviewTitle'),
          label: `${hr.path}:${hr.fromLine}`,
          value: hr.comment ?? '',
        })
      )?.trim();
      if (next && sKey) {
        setComposerRefs(sKey, (cur) => cur.map((x) => (x.id === hr.id ? { ...x, comment: next } : x)));
      }
    },
    [sKey],
  );

  const onOpenSingleFileRef = useRef(onOpenSingleFile);
  onOpenSingleFileRef.current = onOpenSingleFile;
  const handleOpenSingleFile = useCallback((absPath: string) => {
    onOpenSingleFileRef.current(absPath);
  }, []);

  const handleDeleteReview = useCallback(
    (id: string) => {
      if (sKey) setComposerRefs(sKey, (cur) => cur.filter((x) => x.id !== id));
    },
    [sKey],
  );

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
          visibleEntries.map((entry) => (
            <CombinedDiffFileCard
              key={entry.rel}
              entry={entry}
              done={isEntryViewed(entry)}
              diffText={diffs[entry.rel]}
              loading={!!loadingMap[entry.rel]}
              inWindow={mountedRels.has(entry.rel)}
              placeholderHeight={bodyHeightsRef.current.get(entry.rel) ?? estimateBodyHeight(entry)}
              expanded={expandedRels.has(entry.rel)}
              entryReviews={reviewsByRel.get(entry.rel) ?? EMPTY_REFS}
              canComment={!!sessionId}
              sectionRef={bindSectionRef(entry.rel)}
              onBodyHeight={recordBodyHeight}
              onToggleViewed={toggleViewed}
              onOpenSingleFile={handleOpenSingleFile}
              onAddFileComment={addFileComment}
              onAddHunk={addHunkToChat}
              onExpand={expandFile}
              onEditReview={handleEditReview}
              onDeleteReview={handleDeleteReview}
            />
          ))
        )}
      </div>
    </div>
  );
}
