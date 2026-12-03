/**
 * Pure tab-list and post-close active-file reconciliation helpers for `FilePanel`.
 * Keeps `tabs` and the active `file` synchronized across async file loads,
 * rapid tab closes, "close others/left/right", shared normal/diff disk tabs, and daemon path expansion.
 */

import { isDiffTab, isDiskBackedTabKey, stripDiffTabPrefix } from './fileTabPredicates.ts';
import { normNavPath } from './panelNavHistory.ts';

export const MAX_OPEN_TABS = 30;

/** Strip Windows `\\?\` verbatim prefix from drive paths. */
export function stripVerbatimPath(p: string): string {
  return /^\\\\\?\\[a-z]:/i.test(p) ? p.slice(4) : p;
}

/**
 * Whether `tabs` contains another disk-backed tab (normal or `diff:`) outside `excluded`
 * that points to the same underlying `diskPath` (used to share unsaved drafts without spurious discard prompts).
 */
export function hasOtherTabForDiskPath(
  tabs: readonly string[],
  excluded: ReadonlySet<string>,
  diskPath: string,
): boolean {
  const targetNorm = normNavPath(stripDiffTabPrefix(diskPath));
  if (!targetNorm) return false;
  for (const t of tabs) {
    if (excluded.has(t) || !isDiskBackedTabKey(t)) continue;
    if (normNavPath(stripDiffTabPrefix(t)) === targetNorm) return true;
  }
  return false;
}

/**
 * Convert stale `diff:<path>` tabs (whose git changes were committed or discarded) into their
 * underlying normal file tab `<path>`, deduplicating against any already-open normal tab for the same path.
 */
export function convertDiffTabToNormal(tabs: readonly string[], diffTabKey: string, normalPath?: string): {
  tabs: string[];
  targetPath: string;
} {
  const disk = stripDiffTabPrefix(normalPath ?? diffTabKey);
  const diskNorm = normNavPath(disk);
  const existingNormal = tabs.find((t) => !isDiffTab(t) && isDiskBackedTabKey(t) && normNavPath(t) === diskNorm);
  const targetPath = existingNormal ?? disk;
  if (!tabs.includes(diffTabKey)) {
    return { tabs: tabs.slice(), targetPath };
  }
  const next = existingNormal
    ? tabs.filter((t) => t !== diffTabKey)
    : [...new Set(tabs.map((t) => (t === diffTabKey ? targetPath : t)))];
  return { tabs: next, targetPath };
}

/**
 * Add or update an opened file's tab entry using its canonical `openedPath` (`file.path`).
 * When `requestedPath` differs (e.g. `~/...` expanded by `fs.read`), any existing
 * `requestedPath` slot is replaced in place so `tabs` and `file.path` stay identical.
 */
export function upsertOpenTab(
  tabs: readonly string[],
  openedPath: string,
  requestedPath?: string,
  maxTabs = MAX_OPEN_TABS,
): string[] {
  let next: string[];
  if (requestedPath && requestedPath !== openedPath && tabs.includes(requestedPath)) {
    next = [...new Set(tabs.map((t) => (t === requestedPath ? openedPath : t)))];
  } else if (tabs.includes(openedPath)) {
    return tabs.slice();
  } else {
    next = [...tabs, openedPath];
  }
  return next.length > maxTabs ? next.slice(-maxTabs) : next;
}

/** Replace `from` with `to` in the tab list (deduplicated) without re-adding `to` if `from` was already closed. */
export function replaceTabPath(
  tabs: readonly string[],
  from: string,
  to: string,
  maxTabs = MAX_OPEN_TABS,
): string[] {
  if (from === to || !tabs.includes(from)) return tabs.slice();
  const next = [...new Set(tabs.map((t) => (t === from ? to : t)))];
  return next.length > maxTabs ? next.slice(-maxTabs) : next;
}

/**
 * Rename an existing tab key in place (e.g. browser navigation) without resurrecting a closed tab.
 * Returns `null` when `from === to` or `from` is no longer in `tabs`.
 */
export function renameOpenTabInPlace(
  tabs: readonly string[],
  from: string,
  to: string,
): string[] | null {
  if (from === to || !tabs.includes(from)) return null;
  const rest = tabs.filter((x) => x !== to);
  return rest.includes(from) ? rest.map((x) => (x === from ? to : x)) : null;
}

export type PostCloseAction =
  | { kind: 'clear' }
  | { kind: 'cancel-pending' }
  | { kind: 'keep' }
  | { kind: 'activate'; target: string };

/**
 * Pick the nearest surviving tab in `liveTabs` around `preferredIndex` that has not been
 * attempted yet (honoring `preferredPath` first when still open and untried).
 */
export function pickNextFallbackTab(
  liveTabs: readonly string[],
  preferredIndex: number,
  tried: ReadonlySet<string>,
  preferredPath?: string | null,
): string | null {
  if (!liveTabs.length) return null;
  if (preferredPath && liveTabs.includes(preferredPath) && !tried.has(preferredPath)) {
    return preferredPath;
  }
  const base = Math.max(0, Math.min(preferredIndex, liveTabs.length - 1));
  if (!tried.has(liveTabs[base])) return liveTabs[base];
  for (let delta = 1; delta < liveTabs.length; delta++) {
    const left = base - delta;
    if (left >= 0 && !tried.has(liveTabs[left])) return liveTabs[left];
    const right = base + delta;
    if (right < liveTabs.length && !tried.has(liveTabs[right])) return liveTabs[right];
  }
  return null;
}

/**
 * Decide how the active view should respond after one or more tabs are removed.
 * Ensures emptying `remainingTabs` always clears the active view (and cancels any
 * in-flight load), and closing a tab that is active or currently loading switches
 * to a surviving neighbor instead of stranding orphaned editor content.
 */
export function decidePostCloseAction(args: {
  remainingTabs: readonly string[];
  activePath: string | null;
  pendingPath: string | null;
  closedPaths: ReadonlySet<string>;
  preferredIndex: number;
  preferredPath?: string | null;
}): PostCloseAction {
  const { remainingTabs, activePath, pendingPath, closedPaths, preferredIndex, preferredPath } = args;
  if (remainingTabs.length === 0) return { kind: 'clear' };

  const activeSurvives = activePath !== null && remainingTabs.includes(activePath);
  if (activeSurvives) {
    if (pendingPath !== null && closedPaths.has(pendingPath)) {
      return { kind: 'cancel-pending' };
    }
    return { kind: 'keep' };
  }

  // Active file is missing or already removed (either just now or in an earlier close whose fallback is still loading).
  const wantsExplicitPreferred = !!preferredPath && remainingTabs.includes(preferredPath);
  if (
    pendingPath !== null &&
    !closedPaths.has(pendingPath) &&
    remainingTabs.includes(pendingPath) &&
    (!wantsExplicitPreferred || pendingPath === preferredPath)
  ) {
    return { kind: 'keep' };
  }

  const target = pickNextFallbackTab(remainingTabs, preferredIndex, new Set(), preferredPath);
  return target ? { kind: 'activate', target } : { kind: 'clear' };
}

export type FallbackLoadOutcome<T> =
  | { status: 'stale' }
  | { status: 'empty' }
  | { status: 'loaded'; requestedPath: string; value: T };

/**
 * Iteratively load the next surviving tab after a close or removal.
 * Re-checks staleness and live tab membership after every `await` so closing remaining
 * tabs while a fallback load is in flight never resurrects a closed file.
 */
export async function resolveFallbackTab<T>(opts: {
  getTabs: () => readonly string[];
  isStale: () => boolean;
  preferredIndex: number;
  preferredPath?: string | null;
  initialTried?: ReadonlySet<string>;
  onAttempt?: (path: string) => void;
  load: (path: string) => Promise<T | null>;
}): Promise<FallbackLoadOutcome<T>> {
  const tried = new Set(opts.initialTried);
  for (;;) {
    if (opts.isStale()) return { status: 'stale' };
    const target = pickNextFallbackTab(opts.getTabs(), opts.preferredIndex, tried, opts.preferredPath);
    if (!target) return { status: 'empty' };
    tried.add(target);
    opts.onAttempt?.(target);
    const loaded = await opts.load(target);
    if (opts.isStale()) return { status: 'stale' };
    const liveTabs = opts.getTabs();
    if (!liveTabs.includes(target)) continue;
    if (loaded !== null) {
      return { status: 'loaded', requestedPath: target, value: loaded };
    }
  }
}
