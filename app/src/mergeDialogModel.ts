import { isHostSession, normDirPath, type SessionInfo } from './types.ts';

export type MergeDirection = 'into-target' | 'into-current';
export type MergeStrategy = 'merge' | 'squash' | 'rebase';

const normPath = (p: string) => p.replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();

/**
 * Resolve the smart default target branch for merging `anchorBranch`.
 * Always deterministic (no cross-open memory): `anchorBaseBranch` -> `defaultBranch` -> first other local branch.
 */
export function pickDefaultMergeTarget(
  anchorBranch: string,
  localBranches: string[],
  anchorBaseBranch?: string | null,
  defaultBranch?: string | null,
): string {
  const candidates = localBranches.filter((b) => !!b && b !== anchorBranch);
  if (!candidates.length) return '';
  if (anchorBaseBranch && candidates.includes(anchorBaseBranch)) return anchorBaseBranch;
  if (defaultBranch && candidates.includes(defaultBranch)) return defaultBranch;
  return candidates[0];
}

/**
 * When flipping from reverse mode (`other -> anchor`, which allows remote refs like `origin/release`)
 * back to forward mode (`anchor -> target`, local branches only), coerce a remote ref to its matching
 * local branch if present, otherwise fall back to `pickDefaultMergeTarget`.
 */
export function resolveTargetOnDirectionSwap(
  currentOther: string,
  anchorBranch: string,
  localBranches: string[],
  anchorBaseBranch?: string | null,
  defaultBranch?: string | null,
): string {
  const localSet = new Set(localBranches.filter((b) => !!b && b !== anchorBranch));
  if (currentOther && localSet.has(currentOther)) return currentOther;
  const slash = currentOther.indexOf('/');
  if (slash > 0) {
    const stripped = currentOther.slice(slash + 1);
    if (stripped && localSet.has(stripped)) return stripped;
  }
  return pickDefaultMergeTarget(anchorBranch, localBranches, anchorBaseBranch, defaultBranch);
}

/**
 * Build an informative default squash commit message from the actual commits in `target..source`.
 * Single commit uses its subject directly; multiple commits summarize with a bullet list (GitHub/Orca style).
 */
export function buildDefaultSquashMessage(
  sourceBranch: string,
  subjects?: string[] | null,
  totalCommits?: number | null,
): string {
  const clean = (subjects ?? []).map((s) => s.trim()).filter(Boolean);
  if (clean.length === 1 && (totalCommits == null || totalCommits <= 1)) {
    return clean[0];
  }
  if (clean.length >= 1) {
    const shown = clean.slice(0, 10);
    const lines = [shown[0], '', ...shown.map((s) => `- ${s}`)];
    const total = totalCommits ?? clean.length;
    if (total > shown.length) {
      lines.push(`- ... (+${total - shown.length})`);
    }
    return lines.join('\n');
  }
  return `feat: ${sourceBranch}`;
}

/**
 * Resolve the base branch associated with a worktree path by inspecting primary host sessions bound to that directory.
 */
export function resolveWorktreeBaseBranch(
  wtPath: string | null | undefined,
  hostSessions: SessionInfo[],
  fallbackBaseBranch?: string | null,
): string | null {
  if (wtPath) {
    const target = normPath(normDirPath(wtPath));
    const matches = hostSessions
      .filter((s) => isHostSession(s) && !s.sideChat && !s.review && !s.parentId && normPath(normDirPath(s.cwd)) === target)
      .sort((a, b) => (b.updatedAt ?? b.createdAt) - (a.updatedAt ?? a.createdAt));
    for (const s of matches) {
      if (s.worktree?.baseBranch) return s.worktree.baseBranch;
    }
  }
  return fallbackBaseBranch || null;
}

/**
 * Count primary host sessions bound to a worktree directory, and detect whether `currentSessionId` is among them.
 */
export function inspectWorktreeSessionBinding(
  wtPath: string | null | undefined,
  hostSessions: SessionInfo[],
  currentSessionId?: string,
): { count: number; includesCurrent: boolean } {
  if (!wtPath) return { count: 0, includesCurrent: false };
  const target = normPath(normDirPath(wtPath));
  let count = 0;
  let includesCurrent = false;
  for (const s of hostSessions) {
    if (!isHostSession(s) || s.sideChat || s.review || s.parentId) continue;
    if (normPath(normDirPath(s.cwd)) !== target) continue;
    count++;
    if (currentSessionId && s.id === currentSessionId) includesCurrent = true;
  }
  return { count, includesCurrent };
}
