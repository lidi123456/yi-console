/**
 * Pure Back/Forward navigation history logic for FilePanel (files, diffs, commits, side chats, review tabs).
 * Leaf module with zero React, store, or DOM dependencies so Node tests can exercise all state transitions directly.
 */

export type PanelNavPoint = {
  path: string;
  line: number;
  col: number;
  diff?: boolean;
  side?: 'a' | 'b' | 'del-file';
  comparePath?: string;
  rev?: string;
};

export interface PanelNavHistoryState {
  entries: PanelNavPoint[];
  index: number;
}

export const PANEL_NAV_HISTORY_LIMIT = 50;

/** Normalize paths for case-insensitive Windows drives and slash separators (preserving `diff:` tab prefixes). */
export const normNavPath = (p: string): string => {
  if (p.startsWith('diff:')) return `diff:${normNavPath(p.slice(5))}`;
  const s = p.replace(/\\/g, '/').replace(/\/+$/, '');
  return /^[a-z]:/i.test(s) ? s.toLowerCase() : s;
};

/** Whether a panel tab key represents a side chat or legacy review tab (no editor cursor position). */
export const isSideOrReviewNavPath = (p: string): boolean => p.startsWith('side:') || p.startsWith('review:');

/** Whether a tab path participates in FilePanel Back/Forward history (excludes web/aiweb/untitled). */
export const isNavTrackablePath = (p: string): boolean =>
  !!p && !p.startsWith('web:') && !p.startsWith('aiweb:') && !p.startsWith('untitled:');

export function sameNavPoint(a?: PanelNavPoint, b?: PanelNavPoint): boolean {
  return (
    !!a &&
    !!b &&
    normNavPath(a.path) === normNavPath(b.path) &&
    a.line === b.line &&
    !!a.diff === !!b.diff &&
    (a.side ?? 'b') === (b.side ?? 'b') &&
    (a.comparePath ?? '') === (b.comparePath ?? '') &&
    (a.rev ?? '') === (b.rev ?? '')
  );
}

/** Record a navigation jump from `from` to `to`, truncating forward history and capping length. */
export function recordNavJumpState(
  state: PanelNavHistoryState,
  from: PanelNavPoint | null,
  to: PanelNavPoint,
  limit = PANEL_NAV_HISTORY_LIMIT,
): PanelNavHistoryState {
  if (!isNavTrackablePath(to.path)) return state;
  let entries = state.entries.slice(0, state.index + 1);
  if (from && isNavTrackablePath(from.path) && !sameNavPoint(entries[entries.length - 1], from)) {
    entries.push(from);
  }
  if (!sameNavPoint(entries[entries.length - 1], to)) {
    entries.push(to);
  }
  if (entries.length > limit) entries = entries.slice(entries.length - limit);
  return { entries, index: entries.length - 1 };
}

/** Remove entries failing `keep(path)`, deduplicate adjacent points, and adjust the active index. */
export function pruneNavHistoryState(
  state: PanelNavHistoryState,
  keep: (path: string) => boolean,
): PanelNavHistoryState {
  const nextEntries: PanelNavPoint[] = [];
  let newIndex = -1;
  for (let i = 0; i < state.entries.length; i++) {
    const entry = state.entries[i];
    if (!keep(entry.path)) continue;
    if (!sameNavPoint(nextEntries[nextEntries.length - 1], entry)) {
      nextEntries.push(entry);
    }
    if (i <= state.index) {
      newIndex = nextEntries.length - 1;
    }
  }
  if (nextEntries.length === 0) return { entries: [], index: -1 };
  if (newIndex < 0) newIndex = 0;
  return { entries: nextEntries, index: newIndex };
}
