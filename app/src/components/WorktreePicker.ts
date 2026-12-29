import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../i18n';
import { rpc } from '../transport';
import { isHostSession, normDirPath, type SessionInfo } from '../types';
import { lsGet, lsSet } from '../util';
import {
  afterSubmitWorktreeChoice,
  hasValidCommit,
  inferGitHintFromSessions,
  mergeWorktreeDetails,
  overlayStaleWorktreeDetails,
  resolveWorktreeChoice,
  type PersistedRepoSummary,
  type WorktreeChoice,
} from '../worktreePickerModel';
import type { BranchEntry, BranchesResult, WorktreeEntry, WorktreesResult } from './GitOpsDialogs';

export type { WorktreeChoice } from '../worktreePickerModel';

const tx = getT('newSession');

const PERSIST_KEY = 'wt-probe-v1';
const MAX_MEM_CACHE = 60;
const MAX_PERSIST_CACHE = 40;
const PERSIST_TTL_MS = 7 * 24 * 60 * 60_000;
const TIER2_TTL_MS = 20_000;
const SUBMIT_WAIT_MS = 4000;

interface WorktreeCacheEntry {
  isGitRepo: boolean;
  worktrees: WorktreesResult | null;
  worktreesAt: number;
  worktreesSeq: number;
  detailsLoaded: boolean;
  detailsAt: number;
  detailsSeq: number;
  branches: BranchesResult | null;
  branchesAt: number;
}

let wtReqSeq = 0;

const probeCache = new Map<string, WorktreeCacheEntry>();
const inFlightTier1 = new Map<string, Promise<WorktreesResult | null>>();
const inFlightBranches = new Map<string, Promise<BranchesResult | null>>();
const inFlightDetails = new Map<string, Promise<WorktreesResult | null>>();
const cacheSubs = new Map<string, Set<() => void>>();

function subscribeKey(dirKey: string, cb: () => void): () => void {
  let set = cacheSubs.get(dirKey);
  if (!set) {
    set = new Set();
    cacheSubs.set(dirKey, set);
  }
  set.add(cb);
  return () => {
    const cur = cacheSubs.get(dirKey);
    if (!cur) return;
    cur.delete(cb);
    if (cur.size === 0) cacheSubs.delete(dirKey);
  };
}

function notifyKey(dirKey: string) {
  const set = cacheSubs.get(dirKey);
  if (!set) return;
  for (const cb of set) cb();
}

function touchMemCache(dirKey: string, entry: WorktreeCacheEntry) {
  if (probeCache.has(dirKey)) probeCache.delete(dirKey);
  probeCache.set(dirKey, entry);
  while (probeCache.size > MAX_MEM_CACHE) {
    const oldest = probeCache.keys().next().value;
    if (oldest === undefined) break;
    probeCache.delete(oldest);
  }
}

function loadPersistedSummary(dirKey: string): PersistedRepoSummary | null {
  const map = lsGet<Record<string, PersistedRepoSummary>>(PERSIST_KEY, {});
  const entry = map[dirKey];
  if (!entry || !entry.isGitRepo || typeof entry.updatedAt !== 'number') return null;
  if (Date.now() - entry.updatedAt > PERSIST_TTL_MS) return null;
  return entry;
}

function deletePersistedSummary(dirKey: string) {
  const map = lsGet<Record<string, PersistedRepoSummary>>(PERSIST_KEY, {});
  if (!(dirKey in map)) return;
  delete map[dirKey];
  lsSet(PERSIST_KEY, map);
}

function savePersistedSummary(dirKey: string, summary: PersistedRepoSummary) {
  const map = lsGet<Record<string, PersistedRepoSummary>>(PERSIST_KEY, {});
  map[dirKey] = summary;
  const entries = Object.entries(map);
  if (entries.length > MAX_PERSIST_CACHE) {
    entries.sort((a, b) => (b[1]?.updatedAt ?? 0) - (a[1]?.updatedAt ?? 0));
    const trimmed: Record<string, PersistedRepoSummary> = {};
    for (const [k, v] of entries.slice(0, MAX_PERSIST_CACHE)) {
      trimmed[k] = v;
    }
    lsSet(PERSIST_KEY, trimmed);
    return;
  }
  lsSet(PERSIST_KEY, map);
}

function deriveSnapshot({
  dirKey,
  cwd,
  enabled,
  hostSessions,
}: {
  dirKey: string;
  cwd: string;
  enabled: boolean;
  hostSessions: readonly SessionInfo[];
}) {
  const mem = probeCache.get(dirKey) ?? null;
  const persisted = !mem ? loadPersistedSummary(dirKey) : null;
  const sessionHint = !mem && !persisted && enabled ? inferGitHintFromSessions(cwd, hostSessions) : null;

  const wtRes = mem?.worktrees ?? null;
  const branchesRes = mem?.branches ?? null;
  const isGitRepo = enabled
    ? mem
      ? mem.isGitRepo
      : persisted
        ? persisted.isGitRepo
        : !!sessionHint
    : false;

  const mainDir = wtRes?.repo || persisted?.repo || sessionHint?.repo || cwd.trim();
  const mainWt = wtRes?.worktrees.find((w) => w.isMain);
  const existingWorktrees: WorktreeEntry[] = (wtRes?.worktrees ?? []).filter((w) => !w.isMain && !w.bare);
  const hasCommits = mainWt ? hasValidCommit(mainWt.head) : (persisted?.hasCommits ?? true);
  const canUseWorktree = isGitRepo && (hasCommits || existingWorktrees.some((w) => hasValidCommit(w.head)));
  const detachedHead = mainWt ? !!mainWt.detached : (persisted?.detached ?? false);
  const detachedSha = mainWt
    ? mainWt.detached && hasValidCommit(mainWt.head)
      ? mainWt.head.slice(0, 7)
      : null
    : persisted?.detached
      ? (persisted.detachedHead ?? null)
      : null;
  const currentBranch = detachedHead
    ? 'HEAD'
    : mainWt?.branch ||
      branchesRes?.current ||
      persisted?.currentBranch ||
      sessionHint?.currentBranch ||
      branchesRes?.defaultBranch ||
      wtRes?.defaultBranch ||
      'HEAD';
  const defaultBranch = wtRes?.defaultBranch ?? branchesRes?.defaultBranch ?? persisted?.defaultBranch ?? null;

  const curLinkedWt: { path: string; branch?: string | null } | null =
    wtRes?.worktrees.find((w) => w.isCurrent && !w.isMain && !w.bare && !w.prunable) ??
    persisted?.linkedWt ??
    sessionHint?.linkedWt ??
    null;

  const branches: BranchEntry[] = branchesRes?.branches ?? [];

  return {
    mem,
    persisted,
    sessionHint,
    isGitRepo,
    canUseWorktree,
    hasCommits,
    detachedHead,
    detachedSha,
    mainDir,
    currentBranch,
    defaultBranch,
    curLinkedWt,
    existingWorktrees,
    branches,
  };
}

function applyWorktreesResult(dirKey: string, wt: WorktreesResult, details: boolean, seq: number) {
  const prev = probeCache.get(dirKey);
  const now = Date.now();
  if (!details && prev && seq < prev.worktreesSeq) return;
  if (details && prev && seq < prev.detailsSeq) return;
  if (details && prev && seq < prev.worktreesSeq) {
    if (!prev.isGitRepo || !prev.worktrees || !wt.repo) return;
    const merged = overlayStaleWorktreeDetails(prev.worktrees.worktrees, wt.worktrees);
    const allEnriched = merged.filter((w) => !w.isMain && !w.bare && !w.prunable).every((w) => w.dirtyCount !== undefined);
    touchMemCache(dirKey, {
      ...prev,
      worktrees: { ...prev.worktrees, worktrees: merged },
      detailsLoaded: allEnriched || prev.detailsLoaded,
      detailsAt: allEnriched ? now : prev.detailsAt,
      detailsSeq: seq,
    });
    return;
  }

  const isGit = !!wt.repo;
  const normalizedWt: WorktreesResult | null = isGit
    ? {
        ...wt,
        worktrees: details
          ? wt.worktrees
          : mergeWorktreeDetails(wt.worktrees, prev?.worktrees?.worktrees),
      }
    : null;
  const next: WorktreeCacheEntry = {
    isGitRepo: isGit,
    worktrees: normalizedWt,
    worktreesAt: now,
    worktreesSeq: seq,
    detailsLoaded: isGit ? (details ? true : prev?.detailsLoaded ?? false) : false,
    detailsAt: isGit ? (details ? now : prev?.detailsAt ?? 0) : 0,
    detailsSeq: isGit ? (details ? seq : prev?.detailsSeq ?? 0) : 0,
    branches: isGit ? (prev?.branches ?? null) : null,
    branchesAt: isGit ? (prev?.branchesAt ?? 0) : 0,
  };
  touchMemCache(dirKey, next);

  if (!isGit) {
    deletePersistedSummary(dirKey);
    return;
  }

  const mainWt = normalizedWt?.worktrees.find((w) => w.isMain);
  const hasCommits = mainWt ? hasValidCommit(mainWt.head) : true;
  const detached = !!mainWt?.detached;
  const detachedHead = detached && mainWt && hasValidCommit(mainWt.head) ? mainWt.head.slice(0, 7) : null;
  const linked = normalizedWt?.worktrees.find((w) => w.isCurrent && !w.isMain && !w.bare && !w.prunable);
  const linkedWt = linked
    ? { path: linked.path, branch: linked.branch || linked.path.split(/[\\/]/).filter(Boolean).pop() || linked.path }
    : null;
  const curBr = detached
    ? 'HEAD'
    : mainWt?.branch ||
      prev?.branches?.current ||
      normalizedWt?.defaultBranch ||
      prev?.branches?.defaultBranch ||
      'HEAD';
  savePersistedSummary(dirKey, {
    isGitRepo: true,
    repo: normalizedWt?.repo || '',
    currentBranch: curBr,
    defaultBranch: normalizedWt?.defaultBranch ?? prev?.branches?.defaultBranch ?? null,
    linkedWt,
    hasCommits,
    detached,
    detachedHead,
    updatedAt: now,
  });
}

function fetchTier1(hostId: string, cwdTrimmed: string, dirKey: string): Promise<WorktreesResult | null> {
  const existing = inFlightTier1.get(dirKey);
  if (existing) return existing;
  const seq = ++wtReqSeq;
  const p = rpc<WorktreesResult>(hostId, 'git.worktrees', { cwd: cwdTrimmed })
    .then((wt) => {
      if (wt) applyWorktreesResult(dirKey, wt, false, seq);
      return wt ?? null;
    })
    .catch(() => null)
    .finally(() => {
      inFlightTier1.delete(dirKey);
      notifyKey(dirKey);
    });
  inFlightTier1.set(dirKey, p);
  return p;
}

function fetchDetails(hostId: string, cwdTrimmed: string, dirKey: string): Promise<WorktreesResult | null> {
  const existing = inFlightDetails.get(dirKey);
  if (existing) return existing;
  const seq = ++wtReqSeq;
  const p = rpc<WorktreesResult>(hostId, 'git.worktrees', { cwd: cwdTrimmed, details: true })
    .then((wt) => {
      if (wt) applyWorktreesResult(dirKey, wt, true, seq);
      return wt ?? null;
    })
    .catch(() => null)
    .finally(() => {
      inFlightDetails.delete(dirKey);
      notifyKey(dirKey);
    });
  inFlightDetails.set(dirKey, p);
  notifyKey(dirKey);
  return p;
}

function fetchBranches(hostId: string, cwdTrimmed: string, dirKey: string): Promise<BranchesResult | null> {
  const existing = inFlightBranches.get(dirKey);
  if (existing) return existing;
  const p = rpc<BranchesResult>(hostId, 'git.branches', { cwd: cwdTrimmed, includeRemote: false })
    .then((br) => {
      if (br) {
        const prev = probeCache.get(dirKey);
        const isGit = !!br.repo;
        const next: WorktreeCacheEntry = {
          isGitRepo: prev ? prev.isGitRepo || isGit : isGit,
          worktrees: prev?.worktrees ?? null,
          worktreesAt: prev?.worktreesAt ?? 0,
          worktreesSeq: prev?.worktreesSeq ?? 0,
          detailsLoaded: prev?.detailsLoaded ?? false,
          detailsAt: prev?.detailsAt ?? 0,
          detailsSeq: prev?.detailsSeq ?? 0,
          branches: isGit ? br : null,
          branchesAt: Date.now(),
        };
        touchMemCache(dirKey, next);
      }
      return br ?? null;
    })
    .catch(() => null)
    .finally(() => {
      inFlightBranches.delete(dirKey);
      notifyKey(dirKey);
    });
  inFlightBranches.set(dirKey, p);
  notifyKey(dirKey);
  return p;
}

/**
 * Shared progressive-loading worktree selector hook for NewSession and Overview QuickStart:
 * - Tier 0: 0ms SWR memory + localStorage summary + session inference.
 * - Tier 1: Lightweight `git.worktrees` probe on mount / directory switch.
 * - Tier 2: On-demand `git.branches` (`includeRemote: false`) and `git.worktrees({ details: true })` when opening the popover.
 * - Defaults to creating a new isolated worktree from the current branch on Git main checkouts.
 */
export function useWorktreeChoice({
  hostId,
  connected,
  cwd,
  enabled,
  hostSessions,
  defaultToMain = false,
}: {
  hostId: string;
  connected: boolean;
  cwd: string;
  enabled: boolean;
  hostSessions: SessionInfo[];
  defaultToMain?: boolean;
}) {
  const [, lang] = useLang();
  const [, setTick] = useState(0);
  const [manual, setManual] = useState<{ key: string; choice: WorktreeChoice } | null>(null);
  const mountProbeRef = useRef<{
    key: string;
    settled: boolean;
    ok: boolean;
    promise: Promise<WorktreesResult | null>;
  } | null>(null);

  const trimmed = cwd.trim();
  const dirKey = `${hostId}::${normDirPath(cwd)}`;

  useEffect(() => subscribeKey(dirKey, () => setTick((t) => t + 1)), [dirKey]);

  // Tier 1: Lightweight mount/cwd probe (`git.worktrees` only, never `git.branches`)
  useEffect(() => {
    if (!enabled || !hostId || !connected || !trimmed) return;
    let cancelled = false;
    const promise = fetchTier1(hostId, trimmed, dirKey);
    const rec = { key: dirKey, settled: false, ok: false, promise };
    mountProbeRef.current = rec;
    void promise.then((wt) => {
      if (!cancelled && mountProbeRef.current === rec) {
        rec.settled = true;
        rec.ok = wt !== null;
      }
    });
    return () => {
      cancelled = true;
    };
  }, [hostId, connected, trimmed, enabled, dirKey]);

  const snap = deriveSnapshot({ dirKey, cwd, enabled, hostSessions });
  const {
    isGitRepo,
    canUseWorktree,
    hasCommits,
    detachedHead,
    detachedSha,
    mainDir,
    currentBranch,
    defaultBranch,
    curLinkedWt,
    existingWorktrees,
    branches,
  } = snap;

  const busyInMain = useMemo(() => {
    if (!isGitRepo) return false;
    const target = normDirPath(mainDir);
    return hostSessions.some(
      (s) =>
        isHostSession(s) &&
        !s.worktree &&
        normDirPath(s.cwd) === target &&
        (s.status === 'running' || s.status === 'starting' || s.status === 'waiting-permission'),
    );
  }, [isGitRepo, mainDir, hostSessions]);

  const userPick = manual && manual.key === dirKey ? manual.choice : null;

  const choice: WorktreeChoice = useMemo(
    () =>
      resolveWorktreeChoice({
        isGitRepo,
        userPick,
        curLinkedWt,
        currentBranch,
        hasCommits,
        defaultToMain,
      }),
    [isGitRepo, userPick, curLinkedWt, currentBranch, hasCommits, defaultToMain],
  );

  const chipLabel = useMemo(() => {
    if (choice.kind === 'new') {
      if (choice.branch) return tx('worktreeChipNewNamed', { branch: choice.branch });
      if (!choice.base || choice.base === 'HEAD') {
        if (detachedHead) {
          return tx('worktreeChipNew', { base: detachedSha ? `HEAD@${detachedSha}` : 'HEAD' });
        }
        return tx('worktreeChipNewDefault');
      }
      return tx('worktreeChipNew', { base: choice.base });
    }
    if (choice.kind === 'existing') return tx('worktreeChipExisting', { branch: choice.branch });
    return tx('mainDirectory');
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [choice, detachedHead, detachedSha, lang]);

  // Tier 2: On-demand popover data (branches for `new`, detailed stats for `existing`)
  const ensureExpandedData = useCallback(
    (tab: 'new' | 'existing') => {
      if (!enabled || !hostId || !connected || !trimmed) return;
      const cur = probeCache.get(dirKey);
      const now = Date.now();
      if (!cur?.branches || now - cur.branchesAt > TIER2_TTL_MS) {
        void fetchBranches(hostId, trimmed, dirKey);
      }
      if (tab === 'existing' || (cur?.worktrees && cur.worktrees.worktrees.length > 1)) {
        if (!cur?.detailsLoaded || now - cur.detailsAt > TIER2_TTL_MS) {
          void fetchDetails(hostId, trimmed, dirKey);
        }
      }
    },
    [enabled, hostId, connected, trimmed, dirKey],
  );

  const latestRef = useRef({ enabled, hostId, connected, trimmed, dirKey, userPick, hostSessions, defaultToMain });
  latestRef.current = { enabled, hostId, connected, trimmed, dirKey, userPick, hostSessions, defaultToMain };

  /** Await the current mount probe (up to SUBMIT_WAIT_MS) when auto-selecting execution dir so stale caches cannot miss git init */
  const resolveForSubmit = useCallback(async () => {
    const cur = latestRef.current;
    if (!cur.enabled || !cur.trimmed) {
      return {
        isGitRepo: false,
        mainDir: cur.trimmed,
        curLinkedWt: null,
        choice: { kind: 'main' } as WorktreeChoice,
      };
    }
    if (!cur.userPick && !cur.defaultToMain && cur.hostId && cur.connected) {
      const rec = mountProbeRef.current;
      if (!(rec && rec.key === cur.dirKey && rec.settled && rec.ok)) {
        const pending =
          (rec && rec.key === cur.dirKey && !rec.settled ? rec.promise : null) ??
          inFlightTier1.get(cur.dirKey) ??
          fetchTier1(cur.hostId, cur.trimmed, cur.dirKey);
        await Promise.race([pending, new Promise<void>((r) => setTimeout(r, SUBMIT_WAIT_MS))]);
      }
    }
    const after = deriveSnapshot({
      dirKey: cur.dirKey,
      cwd: cur.trimmed,
      enabled: cur.enabled,
      hostSessions: cur.hostSessions,
    });
    return {
      isGitRepo: after.isGitRepo,
      mainDir: after.mainDir,
      curLinkedWt: after.curLinkedWt,
      choice: resolveWorktreeChoice({
        isGitRepo: after.isGitRepo,
        userPick: cur.userPick,
        curLinkedWt: after.curLinkedWt,
        currentBranch: after.currentBranch,
        hasCommits: after.hasCommits,
        defaultToMain: cur.defaultToMain,
      }),
    };
  }, []);

  return {
    isGitRepo,
    canUseWorktree,
    hasCommits,
    detachedHead,
    detachedSha,
    mainDir,
    curLinkedWt,
    currentBranch,
    defaultBranch,
    busyInMain,
    choice,
    chipLabel,
    branches,
    branchesLoading: inFlightBranches.has(dirKey),
    existingWorktrees,
    detailsLoading: inFlightDetails.has(dirKey),
    selectChoice: (c: WorktreeChoice) => setManual({ key: dirKey, choice: c }),
    ensureExpandedData,
    resolveForSubmit,
    onSubmitted: () =>
      setManual((cur) => {
        if (!cur || cur.key !== dirKey) return cur;
        const next = afterSubmitWorktreeChoice(cur.choice);
        return next ? { key: cur.key, choice: next } : null;
      }),
  };
}
