import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { rpc } from '../../transport';
import type { SessionInfo } from '../../types';
import type { BranchesResult, WorktreeEntry, WorktreesResult } from '../GitOpsDialogs';
import {
  gitCache,
  gitKey,
  GIT_POLL_COOLDOWN_MS,
  join,
  knownWorktreesByRepo,
  norm,
  sepOf,
  WT_POLL_COOLDOWN_MS,
  type BranchDiffInfo,
  type GitBlob,
  type GitFile,
  type GitInfo,
} from './utils';

/** Git status, branch/turn diff scopes, worktree discovery, and blob caches for `FilePanel`. */
export function useGitState({
  hostId,
  cwd,
  visible,
  sessInfo,
  bwOpen,
  commitOpen,
  reviewPresetOpen,
  onSwitchCwd,
  refreshCurDiff,
}: {
  hostId: string;
  cwd: string;
  visible: boolean;
  sessInfo: SessionInfo | undefined;
  bwOpen: boolean;
  commitOpen: boolean;
  reviewPresetOpen: boolean;
  onSwitchCwd?: (nextPath: string) => void;
  refreshCurDiff: React.MutableRefObject<() => void>;
}) {
  const [git, setGit] = useState<GitInfo | null>(() => gitCache.get(gitKey(hostId, cwd))?.git ?? null);
  // Until git status comes back we don't know whether this is a repo, so the snippets recorded in the session can't be shown as a diff yet
  const [gitReady, setGitReady] = useState(() => gitCache.has(gitKey(hostId, cwd)));
  const [gitLoading, setGitLoading] = useState(false);
  const [worktrees, setWorktrees] = useState<WorktreeEntry[]>([]);
  const [wtDefaultBranch, setWtDefaultBranch] = useState<string | null>(null);
  const [newWorktree, setNewWorktree] = useState<WorktreeEntry | null>(null);

  const turnCheckpoints = useMemo(
    () => (sessInfo?.checkpoints ?? []).filter((c) => c.filesChanged > 0 && !!c.endRef),
    [sessInfo?.checkpoints],
  );
  const [diffScope, setDiffScope] = useState<'uncommitted' | 'branch' | 'turn'>('uncommitted');
  const [selectedTurn, setSelectedTurn] = useState<number | null>(null);
  const activeTurnCkpt = useMemo(() => {
    if (!turnCheckpoints.length) return null;
    if (selectedTurn != null) {
      const exact = turnCheckpoints.find((c) => c.turn === selectedTurn);
      if (exact) return exact;
    }
    return turnCheckpoints[turnCheckpoints.length - 1];
  }, [turnCheckpoints, selectedTurn]);
  const [turnDiff, setTurnDiff] = useState<{ baseRef: string; endRef: string; total?: number | null; files: Map<string, GitFile> } | null>(null);
  const [turnDiffLoading, setTurnDiffLoading] = useState(false);
  const [branchBase, setBranchBase] = useState(() => sessInfo?.worktree?.baseBranch ?? '');
  useEffect(() => {
    setBranchBase(sessInfo?.worktree?.baseBranch ?? '');
  }, [sessInfo?.worktree?.branch, sessInfo?.worktree?.baseBranch]);
  const [branchDiff, setBranchDiff] = useState<BranchDiffInfo | null>(null);
  const [branchDiffLoading, setBranchDiffLoading] = useState(false);
  const [branchesInfo, setBranchesInfo] = useState<BranchesResult | null>(null);
  const [branchesLoading, setBranchesLoading] = useState(false);

  const [fileDiffs, setFileDiffs] = useState<Record<string, string | null>>({});
  const [blobs, setBlobs] = useState<Record<string, GitBlob | null>>({});
  const staleBlobs = useRef<{ key: string; blobs: Record<string, GitBlob | null> }>({ key: '', blobs: {} });

  const bwOpenRef = useRef(false);
  bwOpenRef.current = bwOpen;
  const wtScopeRef = useRef(`${hostId}\n${cwd}`);
  wtScopeRef.current = `${hostId}\n${cwd}`;
  const wtReqSeq = useRef(0);
  const wtAppliedSeq = useRef(0);

  const gitInFlightRef = useRef<Promise<void> | null>(null);
  const lastGitFetchAtRef = useRef(0);
  const lastWtFetchRef = useRef<{ scope: string; at: number }>({ scope: '', at: 0 });
  const diffInFlightRef = useRef<Set<string>>(new Set());
  const blobInFlightRef = useRef<Set<string>>(new Set());
  const gitCacheGenRef = useRef(0);

  // Summary of the last git status: periodic refreshes leave the UI alone if nothing changed, so an open diff doesn't flicker
  const gitSig = useRef(gitCache.get(gitKey(hostId, cwd))?.sig ?? '');
  const gitIgnSig = useRef(gitCache.get(gitKey(hostId, cwd))?.ignSig ?? '');
  const gitTrackSig = useRef(gitCache.get(gitKey(hostId, cwd))?.trackSig ?? '');

  const loadWorktrees = useCallback(
    (details = false) => {
      const wantDetails = details || bwOpenRef.current;
      const scope = `${hostId}\n${cwd}`;
      const seq = ++wtReqSeq.current;
      lastWtFetchRef.current = { scope, at: Date.now() };
      rpc<WorktreesResult>(hostId, 'git.worktrees', { cwd, ...(wantDetails ? { details: true } : {}) })
        .then((r) => {
          if (wtScopeRef.current !== scope || seq < wtAppliedSeq.current || (!wantDetails && seq < wtReqSeq.current)) {
            return;
          }
          wtAppliedSeq.current = seq;
          const list = (r.worktrees ?? []).filter((w) => !w.bare);
          if (wantDetails) {
            setWorktrees(list);
          } else {
            setWorktrees((prev) => {
              const prevByPath = new Map(prev.map((item) => [norm(item.path), item]));
              return list.map((w) => {
                const p = prevByPath.get(norm(w.path));
                if (!p || p.head !== w.head || (p.branch ?? null) !== (w.branch ?? null) || p.prunable !== w.prunable) {
                  return w;
                }
                return {
                  ...w,
                  ...(p.dirtyCount !== undefined ? { dirtyCount: p.dirtyCount } : {}),
                  ...(p.upstream !== undefined ? { upstream: p.upstream } : {}),
                  ...(p.ahead !== undefined ? { ahead: p.ahead } : {}),
                  ...(p.behind !== undefined ? { behind: p.behind } : {}),
                  ...(p.aheadBase !== undefined ? { aheadBase: p.aheadBase } : {}),
                  ...(p.merged !== undefined ? { merged: p.merged } : {}),
                };
              });
            });
          }
          if (r.defaultBranch !== undefined) setWtDefaultBranch(r.defaultBranch ?? null);
          if (!r.repo) return;
          const rk = `${hostId}\n${norm(r.repo)}`;
          const known = knownWorktreesByRepo.get(rk);
          const curKeys = new Set(list.map((w) => norm(w.path)));
          if (!known) {
            knownWorktreesByRepo.set(rk, curKeys);
          } else {
            const added = list.find((w) => !w.isCurrent && !known.has(norm(w.path)));
            for (const k of curKeys) known.add(k);
            if (added && onSwitchCwd) setNewWorktree(added);
          }
        })
        .catch(() => {});
    },
    [hostId, cwd, onSwitchCwd],
  );

  const loadBranchDiff = useCallback(
    (baseOverride?: string) => {
      const b = baseOverride !== undefined ? baseOverride : branchBase;
      setBranchDiffLoading(true);
      rpc<{
        repo: string | null;
        branch?: string;
        base?: string | null;
        mergeBase?: string | null;
        total?: number | null;
        files: { path: string; status: string; diff: string; added?: number | null; deleted?: number | null }[];
      }>(hostId, 'git.branchDiff', { cwd, base: b || undefined, diff: false })
        .then((r) => {
          setBranchDiffLoading(false);
          if (!r.repo) {
            setBranchDiff(null);
            return;
          }
          const files = new Map<string, GitFile>();
          const sep = sepOf(r.repo);
          for (const f of r.files) {
            const abs = join(r.repo, f.path.split('/').join(sep));
            files.set(norm(abs), { ...f, path: abs, rel: f.path });
          }
          setBranchDiff({
            repo: r.repo,
            branch: r.branch ?? '',
            base: r.base ?? null,
            mergeBase: r.mergeBase ?? null,
            total: r.total,
            files,
          });
        })
        .catch(() => setBranchDiffLoading(false));
    },
    [hostId, cwd, branchBase],
  );

  const loadTurnDiff = useCallback(
    (baseRef: string, endRef: string, paths?: string[]) => {
      setTurnDiffLoading(true);
      rpc<{
        repo: string | null;
        baseRef?: string;
        endRef?: string;
        total?: number | null;
        files: { path: string; status: string; diff: string; added?: number | null; deleted?: number | null }[];
      }>(hostId, 'git.refDiff', { cwd, baseRef, endRef, diff: false, ...(paths?.length ? { paths } : {}) })
        .then((r) => {
          setTurnDiffLoading(false);
          if (!r.repo) {
            setTurnDiff(null);
            return;
          }
          const files = new Map<string, GitFile>();
          const sep = sepOf(r.repo);
          for (const f of r.files) {
            const abs = join(r.repo, f.path.split('/').join(sep));
            files.set(norm(abs), { ...f, path: abs, rel: f.path });
          }
          setTurnDiff({ baseRef, endRef, total: r.total, files });
        })
        .catch(() => setTurnDiffLoading(false));
    },
    [hostId, cwd],
  );

  const loadBranches = useCallback(
    () =>
      rpc<BranchesResult>(hostId, 'git.branches', { cwd })
        .then((r) => {
          setBranchesInfo(r);
          return r;
        })
        .catch(() => null),
    [hostId, cwd],
  );

  /** quiet: background refresh (timer / window refocus); if the status didn't change, just quietly refetch the current file's diff */
  const loadGit = useCallback(
    (quiet = false) => {
      if (quiet && (gitInFlightRef.current || Date.now() - lastGitFetchAtRef.current < GIT_POLL_COOLDOWN_MS)) {
        return;
      }
      lastGitFetchAtRef.current = Date.now();
      if (!quiet) setGitLoading(true);
      // Without diffs: in a big repo with many changed files, running git diff for each takes ages, so fetch only the file that gets opened
      const p = rpc<{
        repo: string | null;
        branch?: string;
        head?: string | null;
        ahead?: number | null;
        behind?: number | null;
        total?: number | null;
        files: { path: string; oldPath?: string; status: string; diff: string; added?: number | null; deleted?: number | null }[];
        ignored?: string[];
      }>(hostId, 'git.changes', { cwd, diff: false })
        .then((r) => {
          setGitReady(true);
          const rawIgnored = r.ignored ?? [];
          const sig = `${r.repo}|${r.branch}|${r.head}|${r.files.map((f) => `${f.status} ${f.oldPath ?? ''} ${f.path} ${f.added ?? ''}/${f.deleted ?? ''}`).join('|')}`;
          const ignSig = rawIgnored.join('\0');
          const hasTrack = 'ahead' in r || 'behind' in r;
          const trackSig = hasTrack ? `${r.ahead ?? ''}|${r.behind ?? ''}` : '';
          const filesChanged = !quiet || sig !== gitSig.current;
          const ignChanged = !quiet || ignSig !== gitIgnSig.current;
          const trackChanged = !quiet || trackSig !== gitTrackSig.current;
          const wtScope = `${hostId}\n${cwd}`;
          if (
            r.repo &&
            (!quiet ||
              filesChanged ||
              lastWtFetchRef.current.scope !== wtScope ||
              Date.now() - lastWtFetchRef.current.at >= WT_POLL_COOLDOWN_MS)
          ) {
            loadWorktrees(false);
          }
          if (!filesChanged && !ignChanged && !trackChanged) return refreshCurDiff.current();
          gitSig.current = sig;
          gitIgnSig.current = ignSig;
          gitTrackSig.current = trackSig;
          if (filesChanged) {
            gitCacheGenRef.current += 1;
            setFileDiffs({});
            setBlobs((m) => {
              const key = gitKey(hostId, cwd);
              staleBlobs.current = { key, blobs: staleBlobs.current.key === key ? { ...staleBlobs.current.blobs, ...m } : m };
              return {};
            });
          }
          if (!r.repo) {
            gitCache.set(gitKey(hostId, cwd), { git: null, sig, ignSig, trackSig });
            setWorktrees([]);
            setBranchDiff(null);
            return setGit(null);
          }
          const files = new Map<string, GitFile>();
          const dirs = new Set<string>();
          for (const f of r.files) {
            const abs = join(r.repo, f.path.split('/').join(sepOf(r.repo)));
            const k = norm(abs);
            files.set(k, { ...f, path: abs, rel: f.path });
            for (let d = k.slice(0, k.lastIndexOf('/')); d.length > 1; d = d.slice(0, d.lastIndexOf('/'))) {
              if (dirs.has(d)) break;
              dirs.add(d);
            }
          }
          const ignoredFiles = new Set<string>();
          const ignoredDirs = new Set<string>([norm(join(r.repo, '.git'))]);
          const sep = sepOf(r.repo);
          for (const p of rawIgnored) {
            const isDir = p.endsWith('/');
            const relPath = isDir ? p.slice(0, -1) : p;
            const k = norm(join(r.repo, relPath.split('/').join(sep)));
            if (isDir) ignoredDirs.add(k);
            else ignoredFiles.add(k);
          }
          const info: GitInfo = {
            repo: r.repo,
            branch: r.branch ?? '',
            head: r.head,
            ahead: r.ahead,
            behind: r.behind,
            hasTrack,
            total: r.total,
            files,
            dirs,
            ignoredFiles,
            ignoredDirs,
          };
          gitCache.set(gitKey(hostId, cwd), { git: info, sig, ignSig, trackSig });
          setGit(info);
          if (!filesChanged) refreshCurDiff.current();
        })
        .catch(() => {
          setGitReady(true);
          if (!quiet) setGit(null);
        })
        .finally(() => {
          if (gitInFlightRef.current === p) gitInFlightRef.current = null;
          lastGitFetchAtRef.current = Date.now();
          if (!quiet) setGitLoading(false);
        });
      gitInFlightRef.current = p;
    },
    [hostId, cwd, loadWorktrees, refreshCurDiff],
  );

  useEffect(() => {
    gitCacheGenRef.current += 1;
    diffInFlightRef.current.clear();
    blobInFlightRef.current.clear();
    setFileDiffs({});
    setBlobs({});
  }, [hostId, cwd]);

  // With a cached status this is a background refresh: nothing changes on screen unless the status did
  useEffect(() => loadGit(gitCache.has(gitKey(hostId, cwd))), [loadGit, hostId, cwd]);
  useEffect(() => {
    if (git && (diffScope === 'branch' || reviewPresetOpen)) loadBranchDiff();
  }, [git, diffScope, branchBase, reviewPresetOpen, loadBranchDiff]);
  useEffect(() => {
    if (diffScope === 'turn') {
      if (!activeTurnCkpt?.endRef) {
        setDiffScope('uncommitted');
        setTurnDiff(null);
      } else if (git) {
        loadTurnDiff(activeTurnCkpt.baseRef, activeTurnCkpt.endRef, activeTurnCkpt.paths);
      }
    }
  }, [git, diffScope, activeTurnCkpt?.baseRef, activeTurnCkpt?.endRef, activeTurnCkpt?.paths, loadTurnDiff]);
  useEffect(() => {
    if (git && (bwOpen || commitOpen || reviewPresetOpen || diffScope === 'branch' || (!git.hasTrack && !branchesInfo))) {
      void loadBranches();
    }
  }, [git?.branch, git?.hasTrack, bwOpen, commitOpen, reviewPresetOpen, diffScope, loadBranches]); // eslint-disable-line react-hooks/exhaustive-deps

  // Commits made by the AI in a terminal or files changed by other programs aren't caught by the end-of-turn refresh: check again when the window regains focus and every 10 s (while visible)
  useEffect(() => {
    if (!visible) return;
    const tick = () => document.visibilityState === 'visible' && loadGit(true);
    const t = setInterval(tick, 10000);
    window.addEventListener('focus', tick);
    return () => {
      clearInterval(t);
      window.removeEventListener('focus', tick);
    };
  }, [loadGit, visible]);

  return {
    git,
    setGit,
    gitReady,
    gitLoading,
    worktrees,
    setWorktrees,
    wtDefaultBranch,
    newWorktree,
    setNewWorktree,
    turnCheckpoints,
    diffScope,
    setDiffScope,
    selectedTurn,
    setSelectedTurn,
    activeTurnCkpt,
    turnDiff,
    turnDiffLoading,
    branchBase,
    setBranchBase,
    branchDiff,
    branchDiffLoading,
    branchesInfo,
    branchesLoading,
    setBranchesLoading,
    fileDiffs,
    setFileDiffs,
    blobs,
    setBlobs,
    staleBlobs,
    gitCacheGenRef,
    gitInFlightRef,
    diffInFlightRef,
    blobInFlightRef,
    lastGitFetchAtRef,
    loadWorktrees,
    loadBranchDiff,
    loadTurnDiff,
    loadBranches,
    loadGit,
  };
}
