import type { BranchEntry, WorktreeEntry } from './components/GitOpsDialogs';
import { isHostSession, normDirPath, type SessionInfo } from './types.ts';

export type WorktreeChoice =
  | { kind: 'main' }
  | { kind: 'new'; base: string; branch?: string }
  | { kind: 'existing'; path: string; branch: string };

export interface BoundWorktreeSession {
  id: string;
  title: string;
  running: boolean;
}

export interface PersistedRepoSummary {
  isGitRepo: boolean;
  repo: string;
  currentBranch: string;
  defaultBranch?: string | null;
  linkedWt?: { path: string; branch: string } | null;
  hasCommits?: boolean;
  detached?: boolean;
  detachedHead?: string | null;
  updatedAt: number;
}

export interface SessionGitHint {
  repo: string;
  currentBranch: string;
  linkedWt: { path: string; branch: string } | null;
}

const isSessionActive = (s: SessionInfo): boolean =>
  s.status === 'running' || s.status === 'starting' || s.status === 'waiting-permission';

const pathLeaf = (p: string): string => p.split(/[\\/]/).filter(Boolean).pop() || p;

/**
 * Tier-0 fallback: infer whether `cwd` is a Git main repo or linked worktree from already-loaded `hostSessions`
 * before `git.worktrees` returns or when no cached probe exists yet.
 */
export function inferGitHintFromSessions(cwd: string, hostSessions: readonly SessionInfo[]): SessionGitHint | null {
  const target = normDirPath(cwd);
  if (!target) return null;

  const worktreeSessions = hostSessions
    .filter((s) => isHostSession(s) && !!s.worktree)
    .sort((a, b) => (b.updatedAt ?? b.createdAt) - (a.updatedAt ?? a.createdAt));

  for (const s of worktreeSessions) {
    if (normDirPath(s.cwd) === target && s.worktree) {
      return {
        repo: s.worktree.repoRoot || s.cwd,
        currentBranch: s.worktree.branch || pathLeaf(s.cwd),
        linkedWt: { path: s.cwd, branch: s.worktree.branch || pathLeaf(s.cwd) },
      };
    }
  }

  for (const s of worktreeSessions) {
    if (s.worktree && normDirPath(s.worktree.repoRoot) === target) {
      return {
        repo: s.worktree.repoRoot,
        currentBranch: s.worktree.baseBranch || 'HEAD',
        linkedWt: null,
      };
    }
  }

  return null;
}

/** Whether a git worktree HEAD string represents an actual commit rather than an unborn (0000...) ref */
export function hasValidCommit(head?: string | null): boolean {
  const h = head?.trim() ?? '';
  return h.length > 0 && !/^0+$/.test(h);
}

/**
 * Resolve effective worktree selection: defaults to creating a new isolated worktree from `currentBranch`
 * on Git main checkouts, attaches when `cwd` is already a linked worktree, falls back to main when unborn
 * or handing off across tools (`defaultToMain`), and always respects explicit user picks.
 */
export function resolveWorktreeChoice({
  isGitRepo,
  userPick,
  curLinkedWt,
  currentBranch,
  hasCommits = true,
  defaultToMain = false,
}: {
  isGitRepo: boolean;
  userPick: WorktreeChoice | null;
  curLinkedWt: { path: string; branch?: string | null } | null;
  currentBranch: string;
  hasCommits?: boolean;
  defaultToMain?: boolean;
}): WorktreeChoice {
  if (!isGitRepo) return { kind: 'main' };
  if (userPick) return userPick;
  if (curLinkedWt) {
    return {
      kind: 'existing',
      path: curLinkedWt.path,
      branch: curLinkedWt.branch || pathLeaf(curLinkedWt.path),
    };
  }
  if (!hasCommits || defaultToMain) return { kind: 'main' };
  return { kind: 'new', base: currentBranch || 'HEAD' };
}

/**
 * Merge lightweight Tier-1 `git.worktrees` results with previously loaded Tier-2 detail stats
 * (`dirtyCount`, `ahead`, `behind`, `aheadBase`, `merged`) as long as `head`/`branch`/`prunable` are unchanged.
 */
export function mergeWorktreeDetails(
  fresh: readonly WorktreeEntry[],
  prev?: readonly WorktreeEntry[] | null,
): WorktreeEntry[] {
  if (!prev || prev.length === 0) return [...fresh];
  const prevByPath = new Map(prev.map((item) => [normDirPath(item.path), item]));
  return fresh.map((w) => {
    const p = prevByPath.get(normDirPath(w.path));
    if (!p || p.head !== w.head || (p.branch ?? null) !== (w.branch ?? null) || p.prunable !== w.prunable) {
      return w;
    }
    return {
      ...w,
      ...(w.dirtyCount === undefined && p.dirtyCount !== undefined ? { dirtyCount: p.dirtyCount } : {}),
      ...(w.upstream === undefined && p.upstream !== undefined ? { upstream: p.upstream } : {}),
      ...(w.ahead === undefined && p.ahead !== undefined ? { ahead: p.ahead } : {}),
      ...(w.behind === undefined && p.behind !== undefined ? { behind: p.behind } : {}),
      ...(w.aheadBase === undefined && p.aheadBase !== undefined ? { aheadBase: p.aheadBase } : {}),
      ...(w.merged === undefined && p.merged !== undefined ? { merged: p.merged } : {}),
    };
  });
}

/**
 * Apply detail fields from a slower `git.worktrees({ details: true })` response onto a newer lightweight
 * `current` list without rolling back added/removed entries or renamed branches.
 */
export function overlayStaleWorktreeDetails(
  current: readonly WorktreeEntry[],
  staleDetails: readonly WorktreeEntry[],
): WorktreeEntry[] {
  if (current.length === 0 || staleDetails.length === 0) return [...current];
  const detailByPath = new Map(staleDetails.map((item) => [normDirPath(item.path), item]));
  return current.map((w) => {
    const d = detailByPath.get(normDirPath(w.path));
    if (!d || d.head !== w.head || (d.branch ?? null) !== (w.branch ?? null) || d.prunable !== w.prunable) {
      return w;
    }
    return {
      ...w,
      ...(d.dirtyCount !== undefined ? { dirtyCount: d.dirtyCount } : {}),
      ...(d.upstream !== undefined ? { upstream: d.upstream } : {}),
      ...(d.ahead !== undefined ? { ahead: d.ahead } : {}),
      ...(d.behind !== undefined ? { behind: d.behind } : {}),
      ...(d.aheadBase !== undefined ? { aheadBase: d.aheadBase } : {}),
      ...(d.merged !== undefined ? { merged: d.merged } : {}),
    };
  });
}

/** Map normalized session working directory -> primary top-level session (active runs take priority over newest idle) */
export function buildSessionByDir(hostSessions: readonly SessionInfo[]): Map<string, BoundWorktreeSession> {
  const map = new Map<string, BoundWorktreeSession>();
  const sorted = hostSessions
    .filter((s) => isHostSession(s) && !s.sideChat && !s.review && !s.parentId)
    .sort((a, b) => {
      const ar = isSessionActive(a) ? 1 : 0;
      const br = isSessionActive(b) ? 1 : 0;
      if (ar !== br) return br - ar;
      return (b.updatedAt ?? b.createdAt) - (a.updatedAt ?? a.createdAt);
    });
  for (const s of sorted) {
    const key = normDirPath(s.cwd);
    if (!map.has(key)) {
      map.set(key, { id: s.id, title: s.title, running: isSessionActive(s) });
    }
  }
  return map;
}

/** Whether `branchName` is a temporary worktree branch (e.g. `tmp/*`, legacy `yi/*`, or living under `.../worktrees/...`) */
export function isOccupiedTempBranch(
  branchName: string,
  wt: WorktreeEntry | undefined,
  currentBranch: string,
  defaultBranch?: string | null,
): boolean {
  if (!wt || wt.isMain) return false;
  if (branchName === currentBranch) return false;
  if (defaultBranch && branchName === defaultBranch) return false;
  return branchName.startsWith('tmp/') || branchName.startsWith('yi/') || /[/\\]worktrees[/\\]/i.test(wt.path);
}

/**
 * Order and partition base branches into primary base branches and collapsible worktree-occupied temporary branches,
 * keeping `currentBranch` first even before Tier-2 `git.branches` finishes loading.
 */
export function partitionBaseBranches({
  branches,
  currentBranch,
  defaultBranch,
  existingWorktrees,
  query,
  detachedHead = false,
  detachedSha = null,
  hasCommits = true,
}: {
  branches: readonly BranchEntry[];
  currentBranch: string;
  defaultBranch?: string | null;
  existingWorktrees: readonly WorktreeEntry[];
  query: string;
  detachedHead?: boolean;
  detachedSha?: string | null;
  hasCommits?: boolean;
}): { primary: BranchEntry[]; tempOccupied: BranchEntry[]; totalCount: number } {
  const wtByBranch = new Map<string, WorktreeEntry>();
  for (const w of existingWorktrees) {
    if (w.branch && !w.isMain && !w.bare && !w.prunable) {
      wtByBranch.set(w.branch, w);
    }
  }

  const byName = new Map<string, BranchEntry>();
  for (const b of branches) {
    if (b.name && !byName.has(b.name)) byName.set(b.name, b);
  }

  const ordered: BranchEntry[] = [];
  const seen = new Set<string>();
  const pushName = (name: string | null | undefined, isCurrentFallback = false) => {
    if (!name || seen.has(name)) return;
    seen.add(name);
    ordered.push(byName.get(name) ?? { name, current: isCurrentFallback });
  };

  if (
    currentBranch &&
    (hasCommits || byName.has(currentBranch)) &&
    (currentBranch !== 'HEAD' || detachedHead || branches.length === 0)
  ) {
    pushName(currentBranch, true);
  }
  if (defaultBranch && defaultBranch !== currentBranch && (hasCommits || byName.has(defaultBranch))) {
    pushName(defaultBranch, false);
  }
  for (const b of branches) {
    pushName(b.name, b.current);
  }

  const term = query.trim().toLowerCase();
  const primary: BranchEntry[] = [];
  const tempOccupied: BranchEntry[] = [];

  for (const b of ordered) {
    if (term) {
      const displayHay =
        b.name === 'HEAD' && detachedHead && detachedSha
          ? `${b.name} head@${detachedSha}`.toLowerCase()
          : b.name.toLowerCase();
      if (!displayHay.includes(term)) continue;
    }
    if (isOccupiedTempBranch(b.name, wtByBranch.get(b.name), currentBranch, defaultBranch)) {
      tempOccupied.push(b);
    } else {
      primary.push(b);
    }
  }

  return {
    primary,
    tempOccupied,
    totalCount: ordered.length,
  };
}

/** Partition linked worktrees into active vs merged/prunable groups and rank active ones by activity/dirty state */
export function partitionExistingWorktrees({
  existingWorktrees,
  sessionByDir,
  query,
}: {
  existingWorktrees: readonly WorktreeEntry[];
  sessionByDir: ReadonlyMap<string, BoundWorktreeSession>;
  query: string;
}): { active: WorktreeEntry[]; merged: WorktreeEntry[]; totalCount: number } {
  const term = query.trim().toLowerCase();
  const linked = existingWorktrees.filter((w) => !w.isMain && !w.bare);

  const filtered = linked.filter((w) => {
    if (!term) return true;
    const sess = sessionByDir.get(normDirPath(w.path));
    const hay = [w.branch ?? '', pathLeaf(w.path), w.path, sess?.title ?? ''].join('\n').toLowerCase();
    return hay.includes(term);
  });

  const isCollapsedMerged = (w: WorktreeEntry) =>
    !!w.prunable || (!!w.merged && (w.dirtyCount ?? 0) === 0 && !sessionByDir.get(normDirPath(w.path))?.running);
  const merged = filtered.filter(isCollapsedMerged);
  const active = filtered
    .filter((w) => !isCollapsedMerged(w))
    .sort((a, b) => {
      const sa = sessionByDir.get(normDirPath(a.path));
      const sb = sessionByDir.get(normDirPath(b.path));
      const ra = sa?.running ? 2 : sa ? 1 : 0;
      const rb = sb?.running ? 2 : sb ? 1 : 0;
      if (ra !== rb) return rb - ra;
      const da = (a.dirtyCount ?? 0) > 0 || (a.ahead ?? 0) > 0 || (a.aheadBase ?? 0) > 0 ? 1 : 0;
      const db = (b.dirtyCount ?? 0) > 0 || (b.ahead ?? 0) > 0 || (b.aheadBase ?? 0) > 0 ? 1 : 0;
      if (da !== db) return db - da;
      return (a.branch ?? a.path).localeCompare(b.branch ?? b.path);
    });

  return {
    active,
    merged,
    totalCount: linked.length,
  };
}

/** Compact display suffix for worktree paths (`~/.yi-console/worktrees/.../s-afd9c1bd` -> `…/s-afd9c1bd`) */
export function formatWorktreeTail(wtPath: string): string {
  const segs = wtPath.split(/[\\/]+/).filter(Boolean);
  if (segs.length === 0) return wtPath;
  const leaf = segs[segs.length - 1];
  if (segs.length >= 2 && segs.some((s) => s.toLowerCase() === 'worktrees')) {
    return `…/${leaf}`;
  }
  return leaf;
}

/** Preserve explicit mode after QuickStart submit; only clear a one-off custom branch name to avoid collisions */
export function afterSubmitWorktreeChoice(choice: WorktreeChoice | null): WorktreeChoice | null {
  if (!choice) return null;
  if (choice.kind === 'new' && choice.branch) {
    return { kind: 'new', base: choice.base };
  }
  return choice;
}
