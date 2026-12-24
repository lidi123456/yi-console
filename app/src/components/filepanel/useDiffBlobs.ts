import { useEffect, useMemo, useRef, type MutableRefObject } from 'react';
import { hasTextBuffer, type OpenFile } from '../../fileTabPredicates';
import { rpc } from '../../transport';
import type { TurnCheckpoint } from '../../types';
import {
  blobKey,
  gitKey,
  type BranchDiffInfo,
  type GitBlob,
  type GitFile,
  type GitInfo,
} from './utils';

export function useDiffBlobs(opts: {
  hostId: string;
  cwd: string;
  root: string | null;
  file: OpenFile | null;
  viewing: 'file' | 'diff' | 'compare';
  isDiff: boolean;
  curKey: string;
  curDiffCacheKey: string;
  curGit: GitFile | undefined;
  git: GitInfo | null;
  diffScope: 'uncommitted' | 'branch' | 'turn';
  branchBase: string;
  effBranchBase: string;
  branchDiff: BranchDiffInfo | null;
  activeTurnCkpt: TurnCheckpoint | null;
  isTurnSnapshot: boolean;
  ipynb: boolean;
  ipynbHasDetached: boolean;
  nbDiffUpgradeFailedKey: string | null;
  activeNbDiffKey: string | null;
  compare: { path: string; text: string; replace?: boolean } | null;
  fileDiffs: Record<string, string | null>;
  setFileDiffs: (updater: (m: Record<string, string | null>) => Record<string, string | null>) => void;
  blobs: Record<string, GitBlob | null>;
  setBlobs: (updater: (m: Record<string, GitBlob | null>) => Record<string, GitBlob | null>) => void;
  staleBlobs: MutableRefObject<{ key: string; blobs: Record<string, GitBlob | null> }>;
  gitCacheGenRef: MutableRefObject<number>;
  diffInFlightRef: MutableRefObject<Set<string>>;
  blobInFlightRef: MutableRefObject<Set<string>>;
  refreshCurDiff: MutableRefObject<() => void>;
  allChanged: string[];
  activeChangesGit: GitInfo | null;
  relOpen: (r: string) => string;
  displayRefPath: (targetPath: string, commitHash?: string) => string;
  diskNorm: (path: string) => string;
  diffCacheKey: (path: string) => string;
}) {
  const {
    hostId,
    cwd,
    root,
    file,
    viewing,
    isDiff,
    curKey,
    curDiffCacheKey,
    curGit,
    git,
    diffScope,
    branchBase,
    effBranchBase,
    branchDiff,
    activeTurnCkpt,
    isTurnSnapshot,
    ipynb,
    ipynbHasDetached,
    nbDiffUpgradeFailedKey,
    activeNbDiffKey,
    compare,
    fileDiffs,
    setFileDiffs,
    blobs,
    setBlobs,
    staleBlobs,
    gitCacheGenRef,
    diffInFlightRef,
    blobInFlightRef,
    refreshCurDiff,
    allChanged,
    activeChangesGit,
    relOpen,
    displayRefPath,
    diskNorm,
    diffCacheKey,
  } = opts;

  useEffect(() => {
    if (!isDiff || !curKey || !curGit || curGit.diff || curDiffCacheKey in fileDiffs) return;
    const k = curDiffCacheKey;
    const gen = gitCacheGenRef.current;
    const inflightKey = `${gen}\n${hostId}\n${cwd}\n${k}`;
    if (diffInFlightRef.current.has(inflightKey)) return;
    diffInFlightRef.current.add(inflightKey);
    const req =
      diffScope === 'turn' && activeTurnCkpt?.endRef
        ? rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.refDiff', {
            cwd,
            baseRef: activeTurnCkpt.baseRef,
            endRef: activeTurnCkpt.endRef,
            paths: [curGit.rel],
          })
        : diffScope === 'branch'
          ? rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.branchDiff', {
              cwd,
              base: branchBase || undefined,
              paths: [curGit.rel],
            })
          : rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.changes', {
              cwd,
              paths: curGit.oldPath ? [curGit.rel, curGit.oldPath] : [curGit.rel],
            });
    req
      .then((r) => {
        if (gitCacheGenRef.current !== gen) return;
        setFileDiffs((m) => ({ ...m, [k]: r.files.find((f) => f.path === curGit.rel)?.diff ?? '' }));
      })
      .catch(() => {
        if (gitCacheGenRef.current !== gen) return;
        setFileDiffs((m) => ({ ...m, [k]: '' }));
      })
      .finally(() => diffInFlightRef.current.delete(inflightKey));
  }, [isDiff, curKey, curDiffCacheKey, curGit, fileDiffs, diffScope, branchBase, activeTurnCkpt?.baseRef, activeTurnCkpt?.endRef]); // eslint-disable-line react-hooks/exhaustive-deps

  refreshCurDiff.current = () => {
    if (!isDiff || !curKey || !curGit || !(curDiffCacheKey in fileDiffs) || diffScope === 'turn') return;
    const k = curDiffCacheKey;
    const gen = gitCacheGenRef.current;
    const inflightKey = `${gen}\n${hostId}\n${cwd}\n${k}`;
    if (diffInFlightRef.current.has(inflightKey)) return;
    diffInFlightRef.current.add(inflightKey);
    const req =
      diffScope === 'branch'
        ? rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.branchDiff', {
            cwd,
            base: branchBase || undefined,
            paths: [curGit.rel],
          })
        : rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.changes', {
            cwd,
            paths: curGit.oldPath ? [curGit.rel, curGit.oldPath] : [curGit.rel],
          });
    req
      .then((r) => {
        if (gitCacheGenRef.current !== gen) return;
        const d = r.files.find((f) => f.path === curGit.rel)?.diff ?? '';
        setFileDiffs((m) => (m[k] === d ? m : { ...m, [k]: d }));
      })
      .catch(() => {})
      .finally(() => diffInFlightRef.current.delete(inflightKey));
  };

  const diffBaseRev = isTurnSnapshot
    ? activeTurnCkpt!.baseRef
    : diffScope === 'branch' && branchDiff?.mergeBase
      ? branchDiff.mergeBase
      : 'HEAD';
  const diffEndRev = isTurnSnapshot ? activeTurnCkpt!.endRef! : '';
  const blobSpecs: [string, string][] = !file
    ? []
    : file.kind === 'commit'
      ? [
          [file.commit.baseHash ?? `${file.commit.hash}^`, file.commit.rel],
          [file.commit.hash, file.commit.rel],
        ]
      : viewing === 'diff' && curGit && isTurnSnapshot
        ? [
            [diffBaseRev, curGit.rel],
            [diffEndRev, curGit.rel],
          ]
        : viewing === 'diff' && curGit && ((file.kind === 'text' && !file.truncated) || file.kind === 'deleted')
          ? [[diffBaseRev, !isTurnSnapshot && diffBaseRev === 'HEAD' ? (curGit.oldPath ?? curGit.rel) : curGit.rel]]
          : [];
  const blobWant = blobSpecs.map(([r, p]) => blobKey(r, p)).join('|');

  useEffect(() => {
    const gen = gitCacheGenRef.current;
    for (const [r, p] of blobSpecs) {
      const k = blobKey(r, p);
      const inflightKey = `${gen}\n${hostId}\n${cwd}\n${k}`;
      if (k in blobs || blobInFlightRef.current.has(inflightKey)) continue;
      blobInFlightRef.current.add(inflightKey);
      const revArg = r === 'HEAD' && git?.head ? git.head : r;
      rpc<GitBlob>(hostId, 'git.blob', { cwd, path: p, rev: revArg })
        .then((b) => {
          if (gitCacheGenRef.current !== gen) return;
          setBlobs((m) => ({ ...m, [k]: b }));
        })
        .catch(() => {
          if (gitCacheGenRef.current !== gen) return;
          setBlobs((m) => ({ ...m, [k]: null }));
        })
        .finally(() => blobInFlightRef.current.delete(inflightKey));
    }
  }, [hostId, cwd, blobWant, blobs, git?.head]); // eslint-disable-line react-hooks/exhaustive-deps

  const blobText = (b: GitBlob | null | undefined): string | null | undefined =>
    b === undefined ? undefined : !b || b.binary || b.tooLarge ? null : b.exists ? (b.text ?? '') : '';

  const full: { a: string; b: string } | null | undefined = (() => {
    if (!file) return null;
    if (viewing === 'compare') {
      if (ipynbHasDetached) return null;
      return compare && hasTextBuffer(file) && (file.kind === 'untitled' || !file.truncated)
        ? { a: file.draft, b: compare.text }
        : null;
    }
    if (!blobSpecs.length) return null;
    if (viewing === 'diff' && ipynb && !isTurnSnapshot && file.kind === 'text' && ipynbHasDetached) {
      if (file.draft !== file.content || nbDiffUpgradeFailedKey === activeNbDiffKey) return null;
      return undefined;
    }
    const stale = staleBlobs.current.key === gitKey(hostId, cwd) ? staleBlobs.current.blobs : {};
    const texts = blobSpecs.map(([r, p]) => {
      const k = blobKey(r, p);
      return blobText(k in blobs ? blobs[k] : stale[k]);
    });
    if (texts.some((x) => x === null)) return null;
    if (texts.some((x) => x === undefined)) return undefined;
    return file.kind === 'commit' || isTurnSnapshot
      ? { a: texts[0]!, b: texts[1]! }
      : { a: texts[0]!, b: file.kind === 'deleted' ? '' : hasTextBuffer(file) ? file.draft : '' };
  })();

  const combinedRefreshSeqRef = useRef(0);
  const combinedRefreshRev = useMemo(
    () => String(++combinedRefreshSeqRef.current),
    [activeChangesGit, diffScope, effBranchBase, activeTurnCkpt?.baseRef, activeTurnCkpt?.endRef],
  );
  const combinedDiffEntries = useMemo(
    () =>
      allChanged
        .map((k) => activeChangesGit?.files.get(k))
        .filter((f): f is GitFile => !!f)
        .map((f) => {
          const abs = relOpen(f.rel);
          return {
            rel: f.rel,
            abs,
            refPath: displayRefPath(abs),
            status: f.status,
            added: f.added,
            deleted: f.deleted,
            oldPath: f.oldPath,
          };
        }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [allChanged, activeChangesGit, root],
  );
  const combinedInitialDiffs = useMemo(() => {
    const out: Record<string, string | null> = {};
    for (const f of combinedDiffEntries) {
      const g = activeChangesGit?.files.get(diskNorm(f.abs));
      const d = g?.diff || fileDiffs[diffCacheKey(f.abs)];
      if (d != null) out[f.rel] = d;
    }
    return out;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    combinedDiffEntries,
    activeChangesGit,
    fileDiffs,
    diffScope,
    branchDiff?.mergeBase,
    activeTurnCkpt?.baseRef,
    activeTurnCkpt?.endRef,
  ]);

  return {
    diffBaseRev,
    diffEndRev,
    full,
    combinedRefreshRev,
    combinedDiffEntries,
    combinedInitialDiffs,
  };
}
