import { useRef, useState, type MutableRefObject } from 'react';
import { focusComposerAtEnd, insertOrAppendComposerText } from '../../composerState';
import { deleteDirtyDraft } from '../../draftCache';
import { isDiffTab, isWorkspaceFileTab, stripDiffTabPrefix, type OpenFile } from '../../fileTabPredicates';
import { convertDiffTabToNormal } from '../../fileTabState';
import { getT } from '../../i18n';
import { isBranchNotMerged } from '../../rpcError';
import { errorToast, toast } from '../../store';
import { rpc } from '../../transport';
import { isHostSession, normDirPath, type SessionInfo } from '../../types';
import { lsSet } from '../../util';
import { worktreeSlug, type BranchesResult, type WorktreeEntry } from '../GitOpsDialogs';
import { askConfirm, askText } from '../Overlay';
import { maybeApproveArchiveHook } from '../WorktreeSpaceModal';
import { baseName, norm, type GitFile, type GitInfo, type SaveState, type TreeRow } from './utils';

const tx = getT('filePanel');

export interface ConflictStatusState {
  inConflict: boolean;
  operation?: string | null;
  files: string[];
}

export function useGitActions(opts: {
  hostId: string;
  cwd: string;
  baseCwd?: string;
  sessionKey: string;
  standalone?: boolean;
  viewKey: string;
  git: GitInfo | null;
  worktrees: WorktreeEntry[];
  hostSessions: SessionInfo[];
  diffScope: 'uncommitted' | 'branch' | 'turn';
  uncommittedKeys: string[];
  bwOpen: boolean;
  conflictStatus: ConflictStatusState | null;
  fileRef: MutableRefObject<OpenFile | null>;
  openTabsRef: MutableRefObject<string[]>;
  onSwitchCwd?: (nextPath: string) => void;
  setNewWorktree: (w: WorktreeEntry | null) => void;
  setConflictStatus: (s: ConflictStatusState | null) => void;
  setPrRefreshTick: (updater: (n: number) => number) => void;
  setDockPreviewTick: (updater: (n: number) => number) => void;
  setView: (v: 'all' | 'changes' | 'search') => void;
  setBranchBase: (b: string) => void;
  setDiffScope: (s: 'uncommitted' | 'branch' | 'turn') => void;
  setCompare: (c: { path: string; text: string; replace?: boolean } | null) => void;
  setSaveState: (s: SaveState) => void;
  gitOf: (path: string) => GitFile | undefined;
  confirmDiscard: () => Promise<boolean>;
  clearFileCache: () => void;
  closeRemovedTabs: (matchPath: (absPath: string) => boolean) => Promise<void>;
  commitTabs: (next: string[] | ((prev: string[]) => string[])) => string[];
  commitFile: (next: OpenFile | null) => void;
  readFile: (path: string, quiet?: boolean, force?: boolean) => Promise<OpenFile | null>;
  previewFor: (path: string, at?: unknown) => void;
  refreshTree: () => void;
  refreshGitAll: (withDetails?: boolean) => void;
  loadWorktrees: (withDetails?: boolean) => void;
  loadBranches: () => Promise<BranchesResult | null>;
  loadBranchDiff: () => void;
}) {
  const [pushing, setPushing] = useState(false);
  const [fetching, setFetching] = useState(false);
  const [gitBusy, setGitBusy] = useState(false);
  const [discarding, setDiscarding] = useState(false);
  const discardingRef = useRef(false);

  const isUntrackedGit = (f: GitFile) => f.status === 'new' || f.status === '??';

  const uncommittedInDir = (dirPath: string): GitFile[] => {
    if (!opts.git) return [];
    const prefix = norm(dirPath) + '/';
    const out: GitFile[] = [];
    for (const [k, f] of opts.git.files) {
      if (k.startsWith(prefix)) out.push(f);
    }
    return out;
  };

  const discardPathsOf = (files: GitFile[]): string[] => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const f of files) {
      for (const p of f.oldPath ? [f.rel, f.oldPath] : [f.rel]) {
        if (!seen.has(p)) {
          seen.add(p);
          out.push(p);
        }
      }
    }
    return out;
  };

  const doDiscardFiles = async (files: GitFile[], title: string) => {
    if (!files.length || discarding) return;
    const untrackedCount = files.filter(isUntrackedGit).length;
    const trackedCount = files.length - untrackedCount;
    const message =
      untrackedCount === files.length
        ? untrackedCount === 1
          ? tx('discardUntrackedFileWarn')
          : tx('discardUntrackedManyWarn', { n: untrackedCount })
        : untrackedCount === 0
          ? tx('discardTrackedWarn')
          : tx('discardMixedWarn', { tracked: trackedCount, untracked: untrackedCount });
    const ok = await askConfirm({
      title,
      message,
      okText: tx('discard'),
      danger: true,
    });
    if (!ok) return;
    discardingRef.current = true;
    setDiscarding(true);
    try {
      await rpc(opts.hostId, 'git.discard', { cwd: opts.cwd, paths: discardPathsOf(files) });
      for (const f of files) deleteDirtyDraft(opts.hostId, norm(f.path));
      toast(tx('discardedChanges'));
      opts.clearFileCache();
      const removedNorms = new Set(
        files.filter((f) => isUntrackedGit(f) || f.status.startsWith('A') || !!f.oldPath).map((f) => norm(f.path)),
      );
      if (removedNorms.size) {
        await opts.closeRemovedTabs((p) => removedNorms.has(norm(p)));
      }
      const discardedTrackedNorms = new Set(
        files.filter((f) => !removedNorms.has(norm(f.path))).map((f) => norm(f.path)),
      );
      if (discardedTrackedNorms.size) {
        const activeBefore = opts.fileRef.current;
        const activeBeforePath = activeBefore?.path;
        opts.commitTabs((prev) => {
          let nextTabs = prev.slice();
          for (const t of prev) {
            if (!isDiffTab(t) || t === activeBeforePath) continue;
            const dp = stripDiffTabPrefix(t);
            if (!discardedTrackedNorms.has(norm(dp))) continue;
            nextTabs = convertDiffTabToNormal(nextTabs, t, dp).tabs;
          }
          return nextTabs;
        });
        if (activeBefore && isWorkspaceFileTab(activeBefore) && activeBefore.kind !== 'untitled') {
          const curPath = activeBefore.path;
          const curDisk = stripDiffTabPrefix(curPath);
          const curRev = activeBefore.rev;
          const curNorm = norm(curDisk);
          if (discardedTrackedNorms.has(curNorm)) {
            const next = await opts.readFile(curDisk, true, true);
            const live = opts.fileRef.current;
            if (!live || live.path !== curPath || live.rev !== curRev || !opts.openTabsRef.current.includes(curPath)) {
              if (isDiffTab(curPath) && opts.openTabsRef.current.includes(curPath)) {
                opts.commitTabs((prev) => convertDiffTabToNormal(prev, curPath, curDisk).tabs);
              }
            } else if (next) {
              if (isDiffTab(curPath)) {
                const conv = convertDiffTabToNormal(opts.openTabsRef.current, curPath, next.path);
                opts.commitTabs(conv.tabs);
                const normalized = next.path === conv.targetPath ? next : { ...next, path: conv.targetPath };
                opts.commitFile(normalized);
                opts.setCompare(null);
                opts.setSaveState(null);
                opts.previewFor(conv.targetPath);
              } else {
                const normalized = next.path === curPath ? next : { ...next, path: curPath };
                opts.commitFile(normalized);
                opts.setCompare(null);
                opts.setSaveState(null);
              }
            } else {
              await opts.closeRemovedTabs((p) => norm(p) === curNorm);
            }
          }
        }
      }
      opts.refreshTree();
      if (opts.diffScope === 'branch') opts.loadBranchDiff();
    } catch (e) {
      errorToast(e);
    } finally {
      discardingRef.current = false;
      setDiscarding(false);
    }
  };

  const discardFile = (f: GitFile) => void doDiscardFiles([f], tx('discardGitChangesTitle', { v: baseName(f.path) }));

  const discardFolder = (dirPath: string, displayName?: string) => {
    const files = uncommittedInDir(dirPath);
    if (!files.length) return;
    const label = displayName || baseName(dirPath);
    const title =
      files.length === 1
        ? tx('discardFolderChangesSingleTitle', { v: label })
        : tx('discardFolderChangesTitle', { v: label, n: files.length });
    void doDiscardFiles(files, title);
  };

  const discardAllUncommitted = () => {
    if (!opts.git || !opts.uncommittedKeys.length) return;
    const files = opts.uncommittedKeys.map((k) => opts.git!.files.get(k)).filter((f): f is GitFile => !!f);
    if (!files.length) return;
    if (files.length === 1) return discardFile(files[0]);
    void doDiscardFiles(files, tx('discardAllChangesTitle', { n: files.length }));
  };

  const discardRow = (r: TreeRow) => {
    if (r.isDir) return discardFolder(r.path, r.name);
    const g = opts.gitOf(r.path);
    if (g) discardFile(g);
  };

  const doPush = async (forceWithLease = false) => {
    if (pushing || gitBusy || !opts.git) return;
    if (forceWithLease) {
      const ok = await askConfirm({
        title: tx('forcePushLeaseConfirmTitle'),
        message: tx('forcePushLeaseConfirmMsg', { branch: opts.git.branch || 'HEAD' }),
        okText: tx('forcePushLeaseAction'),
        danger: true,
      });
      if (!ok) return;
    }
    setPushing(true);
    try {
      const r = await rpc<{ branch: string; remote: string }>(opts.hostId, 'git.push', {
        cwd: opts.cwd,
        setUpstream: true,
        forceWithLease,
      });
      toast(tx('pushedBranch', { branch: r.branch, remote: r.remote }));
      opts.setPrRefreshTick((n) => n + 1);
      opts.refreshGitAll(opts.bwOpen);
    } catch (e) {
      errorToast(e);
    } finally {
      setPushing(false);
    }
  };

  const doFetch = async () => {
    if (fetching || !opts.git) return;
    setFetching(true);
    try {
      await rpc(opts.hostId, 'git.fetch', { cwd: opts.cwd, prune: true });
      toast(tx('fetchedRemotesToast'));
      opts.loadWorktrees(true);
      void opts.loadBranches();
      opts.setDockPreviewTick((n) => n + 1);
    } catch (e) {
      errorToast(e);
    } finally {
      setFetching(false);
    }
  };

  const doPull = async (rebase = false) => {
    if (gitBusy || !opts.git) return;
    setGitBusy(true);
    try {
      const r = await rpc<{ branch: string }>(opts.hostId, 'git.pull', { cwd: opts.cwd, rebase });
      toast(tx('pulledBranchToast', { branch: r?.branch || opts.git.branch }));
      opts.refreshGitAll(true);
    } catch (e) {
      errorToast(e);
    } finally {
      setGitBusy(false);
    }
  };

  const switchWorktree = async (targetPath: string) => {
    if (!opts.onSwitchCwd || norm(targetPath) === norm(opts.cwd)) {
      opts.setNewWorktree(null);
      return;
    }
    if (!(await opts.confirmDiscard())) return;
    opts.setNewWorktree(null);
    opts.onSwitchCwd(targetPath);
  };

  const checkoutBranch = async (name: string) => {
    try {
      const r = await rpc<{ branch?: string }>(opts.hostId, 'git.checkout', { cwd: opts.cwd, branch: name });
      toast(tx('switchedToBranch', { branch: r?.branch || name }));
      opts.refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    }
  };

  const createBranch = async (base?: string) => {
    const name = (
      await askText({
        title: base ? tx('newBranchFromTitle', { base }) : tx('newBranch'),
        placeholder: tx('newBranchPlaceholder'),
      })
    )?.trim();
    if (!name) return;
    try {
      await rpc(opts.hostId, 'git.checkout', { cwd: opts.cwd, branch: name, create: true, ...(base ? { base } : {}) });
      toast(tx('switchedToBranch', { branch: name }));
      opts.refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    }
  };

  const doOpenBranchInWorktree = async (branch: string) => {
    const slug = worktreeSlug(branch, opts.worktrees.map((w) => w.path));
    setGitBusy(true);
    try {
      const res = await rpc<{ path: string; branch: string }>(opts.hostId, 'git.worktreeAdd', {
        cwd: opts.cwd,
        name: slug,
        branch,
        existingBranch: true,
        prepareEnv: true,
      });
      toast(tx('createdWorktreeToast', { branch: res.branch || branch }));
      opts.loadWorktrees(true);
      void opts.loadBranches();
      if (opts.onSwitchCwd) void switchWorktree(res.path);
    } catch (err) {
      errorToast(err);
    } finally {
      setGitBusy(false);
    }
  };

  const doAbortConflict = async () => {
    if (gitBusy) return;
    const ok = await askConfirm({
      title: tx('abortConflictConfirmTitle'),
      message: tx('abortConflictConfirmMsg'),
      okText: tx('abortConflictBtn'),
      danger: true,
    });
    if (!ok) return;
    setGitBusy(true);
    try {
      await rpc(opts.hostId, 'git.conflictAbort', { cwd: opts.cwd });
      toast(tx('conflictAbortedToast'));
      opts.setConflictStatus(null);
      opts.refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    } finally {
      setGitBusy(false);
    }
  };

  const resolveConflictsWithAi = () => {
    if (opts.standalone || !opts.conflictStatus?.inConflict) return;
    const filesText = opts.conflictStatus.files.join('\n- ');
    const prompt = tx('resolveConflictsAiPrompt', {
      op: opts.conflictStatus.operation || 'merge',
      files: filesText ? `- ${filesText}` : '',
    });
    insertOrAppendComposerText(opts.sessionKey, prompt);
    focusComposerAtEnd(opts.sessionKey);
    toast(tx('sentToComposerToast'));
  };

  const doCompareBranch = (branch: string) => {
    opts.setView('changes');
    lsSet(opts.viewKey, 'changes');
    opts.setBranchBase(branch);
    opts.setDiffScope('branch');
  };

  const doRenameBranch = async (oldName: string) => {
    const newName = (
      await askText({
        title: tx('renameBranchTitle', { branch: oldName }),
        value: oldName,
        placeholder: tx('newBranchPlaceholder'),
        okText: tx('save'),
      })
    )?.trim();
    if (!newName || newName === oldName) return;
    try {
      const r = await rpc<{ oldBranch: string; branch: string; changed: boolean }>(opts.hostId, 'git.renameBranch', {
        cwd: opts.cwd,
        oldBranch: oldName,
        newBranch: newName,
      });
      toast(tx('renamedBranchToast', { branch: r.branch || newName }));
      opts.refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    }
  };

  const doDeleteBranch = async (branch: string) => {
    const ok = await askConfirm({
      title: tx('deleteBranchConfirmTitle', { branch }),
      message: tx('deleteBranchConfirmMsg'),
      okText: tx('delete2'),
      danger: true,
    });
    if (!ok) return;
    try {
      await rpc(opts.hostId, 'git.branchDelete', { cwd: opts.cwd, branch, force: false });
      toast(tx('deletedBranchToast', { branch }));
      opts.loadWorktrees(true);
      void opts.loadBranches();
    } catch (err) {
      if (isBranchNotMerged(err)) {
        const forceOk = await askConfirm({
          title: tx('forceDeleteBranchTitle', { branch }),
          message: tx('forceDeleteBranchMsg'),
          okText: tx('delete2'),
          danger: true,
        });
        if (!forceOk) return;
        try {
          await rpc(opts.hostId, 'git.branchDelete', { cwd: opts.cwd, branch, force: true });
          toast(tx('deletedBranchToast', { branch }));
          opts.loadWorktrees(true);
          void opts.loadBranches();
        } catch (err2) {
          errorToast(err2);
        }
      } else {
        errorToast(err);
      }
    }
  };

  const doDeleteWorktree = async (wt: WorktreeEntry) => {
    const label = wt.branch || baseName(wt.path);
    const hasRunning = opts.hostSessions.some(
      (s) =>
        isHostSession(s) &&
        !s.sideChat &&
        !s.review &&
        !s.parentId &&
        norm(normDirPath(s.cwd)) === norm(wt.path) &&
        (s.status === 'running' || s.status === 'starting' || s.status === 'waiting-permission'),
    );
    const dirtyCount = wt.dirtyCount ?? 0;
    const warns: string[] = [];
    if (hasRunning) warns.push(tx('deleteWorktreeRunningWarn'));
    if (dirtyCount > 0) warns.push(tx('deleteWorktreeDirtyWarn', { n: dirtyCount }));
    warns.push(wt.merged ? tx('deleteWorktreeMergedMsg') : tx('deleteWorktreeSafeMsg'));
    const ok = await askConfirm({
      title: tx('deleteWorktreeConfirmTitle', { name: label }),
      message: warns.join('\n'),
      okText: tx('delete2'),
      danger: true,
    });
    if (!ok) return;
    const isViewingTarget = norm(wt.path) === norm(opts.cwd);
    const mainWt = opts.worktrees.find((w) => w.isMain);
    const fallbackCwd =
      opts.baseCwd && norm(opts.baseCwd) !== norm(wt.path)
        ? opts.baseCwd
        : mainWt && norm(mainWt.path) !== norm(wt.path)
          ? mainWt.path
          : opts.cwd;
    const force = dirtyCount > 0 || hasRunning;
    try {
      const approveArchiveSha256 = await maybeApproveArchiveHook(opts.hostId, fallbackCwd);
      await rpc(opts.hostId, 'git.worktreeRemove', {
        cwd: fallbackCwd,
        path: wt.path,
        force,
        deleteBranch: !!wt.merged,
        approveArchiveSha256,
      });
      toast(tx('deletedWorktreeToast', { name: label }));
      if (isViewingTarget && opts.onSwitchCwd && norm(fallbackCwd) !== norm(opts.cwd)) {
        void switchWorktree(fallbackCwd);
      } else {
        opts.loadWorktrees(true);
        void opts.loadBranches();
      }
    } catch (err) {
      errorToast(err);
    }
  };

  const doCleanupMergedWorktrees = async (candidates: WorktreeEntry[]) => {
    const runningDirs = new Set(
      opts.hostSessions
        .filter(
          (s) =>
            isHostSession(s) &&
            !s.sideChat &&
            !s.review &&
            !s.parentId &&
            (s.status === 'running' || s.status === 'starting' || s.status === 'waiting-permission'),
        )
        .map((s) => norm(normDirPath(s.cwd))),
    );
    const safe = candidates.filter(
      (w) =>
        !w.isMain &&
        norm(w.path) !== norm(opts.cwd) &&
        !runningDirs.has(norm(w.path)) &&
        (w.prunable || (!!w.merged && (w.dirtyCount ?? 0) === 0)),
    );
    const skippedCount = candidates.length - safe.length;
    if (!safe.length) {
      toast(tx('noSafeCleanupToast'), 'info');
      return;
    }
    const ok = await askConfirm({
      title: tx('cleanupMergedConfirmTitle', { n: safe.length }),
      message: tx('cleanupMergedConfirmMsg', { n: safe.length, skipped: skippedCount }),
      okText: tx('oneClickCleanup'),
      danger: true,
    });
    if (!ok) return;
    try {
      const r = await rpc<{ removed: string[]; skipped: { path: string; reason: string }[] }>(opts.hostId, 'git.worktreePrune', {
        cwd: opts.cwd,
        paths: safe.map((w) => w.path),
        deleteBranches: true,
      });
      const remN = r?.removed?.length ?? 0;
      const skipN = (r?.skipped?.length ?? 0) + skippedCount;
      toast(
        skipN > 0
          ? tx('cleanupMergedResultWithSkippedToast', { removed: remN, skipped: skipN })
          : tx('cleanupMergedResultToast', { removed: remN }),
      );
      opts.loadWorktrees(true);
      void opts.loadBranches();
    } catch (err) {
      errorToast(err);
    }
  };

  return {
    pushing,
    fetching,
    gitBusy,
    discarding,
    discardingRef,
    uncommittedInDir,
    discardFile,
    discardFolder,
    discardAllUncommitted,
    discardRow,
    doPush,
    doFetch,
    doPull,
    switchWorktree,
    checkoutBranch,
    createBranch,
    doOpenBranchInWorktree,
    doAbortConflict,
    resolveConflictsWithAi,
    doCompareBranch,
    doRenameBranch,
    doDeleteBranch,
    doDeleteWorktree,
    doCleanupMergedWorktrees,
  };
}
