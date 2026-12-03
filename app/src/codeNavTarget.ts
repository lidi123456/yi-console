/**
 * Pure resolution logic for code-navigation jumps (Ctrl+Click, F12, Definition Picker, Peek References)
 * across normal file tabs, independent `diff:<absPath>` tabs, commit diff tabs (`git:...`), and compare diffs.
 * Leaf module with zero React/DOM dependencies so Node tests can exercise all jump transitions directly.
 */

import { diffTabPath, isCommitTabKey, isDiffTab, stripDiffTabPrefix } from './fileTabPredicates.ts';
import { normNavPath, type PanelNavPoint } from './panelNavHistory.ts';

export interface CodeNavJumpInput {
  /** Origin point recorded where the user triggered navigation. */
  origin: PanelNavPoint;
  /** Disk path passed to `nav.definition` / `nav.references` for the side where navigation was triggered. */
  originNavPath: string;
  /** Resolved target disk path returned by the navigation provider. */
  targetAbsPath: string;
  /** Target line (1-based). */
  line: number;
  /** Target column (0-based UTF-16). */
  col: number;
  /** Highlight length (UTF-16). */
  len?: number;
  /** Whether `targetAbsPath` currently has git/session changes in the active diff scope. */
  targetHasChange: boolean;
  /** Whether `targetAbsPath` is currently a deleted file in the active diff scope. */
  targetIsDeleted?: boolean;
}

export interface ResolvedCodeNavJump {
  /** Tab key or disk path to pass to `openFileInternal`. */
  openPath: string;
  /** Whether to request diff mode. */
  diff: boolean;
  /** Goto coordinates and diff side to reveal in the target editor. */
  at: { line: number; col: number; len: number; side?: 'a' | 'b' | 'del-file' };
  /** Preserved compare target when staying inside a Compare view. */
  comparePath?: string;
  /** Destination history point for Back/Forward navigation. */
  destPoint: PanelNavPoint;
}

/**
 * Decide which tab (`diff:<path>`, `<path>`, `git:...`, or Compare) and which editor side a code-nav jump should open:
 * - From a Compare view: hitting either compared file stays in Compare on that side.
 * - From a Commit diff tab: hitting the same file stays inside that commit tab on the origin side.
 * - From a Diff tab (`diff:<path>`): hitting the same file (or renamed oldPath on side `a`) stays inside that diff tab
 *   preserving `side`; hitting another file opens its `diff:` tab when that file also has changes, or its normal file tab otherwise.
 * - From a normal file tab: always opens a normal file tab.
 */
export function resolveCodeNavJump(input: CodeNavJumpInput): ResolvedCodeNavJump {
  const { origin, originNavPath, targetAbsPath, line, col, len = 0, targetHasChange, targetIsDeleted = false } = input;
  const cleanTarget = stripDiffTabPrefix(targetAbsPath);
  const normTarget = normNavPath(cleanTarget);
  const normOriginNav = normNavPath(stripDiffTabPrefix(originNavPath));

  // 1. Compare view (two arbitrary files): keep compare mode when jumping to either side.
  if (origin.comparePath) {
    const originDiskA = stripDiffTabPrefix(origin.path);
    const originDiskB = stripDiffTabPrefix(origin.comparePath);
    const matchesA = normTarget === normNavPath(originDiskA);
    const matchesB = normTarget === normNavPath(originDiskB);
    if (matchesA || matchesB) {
      const side: 'a' | 'b' = matchesA && matchesB ? (origin.side === 'b' ? 'b' : 'a') : matchesA ? 'a' : 'b';
      return {
        openPath: origin.path,
        diff: false,
        at: { line, col, len, side },
        comparePath: origin.comparePath,
        destPoint: { path: origin.path, line, col, diff: true, side, comparePath: origin.comparePath },
      };
    }
  }

  // 2. Commit / commit-range diff tab: keep the commit tab when jumping within the same file.
  if (isCommitTabKey(origin.path) && normTarget === normOriginNav) {
    const side = origin.side ?? 'b';
    return {
      openPath: origin.path,
      diff: true,
      at: { line, col, len, side },
      destPoint: { path: origin.path, line, col, diff: true, side, rev: origin.rev },
    };
  }

  // 3. Working-tree / branch / turn diff tab: keep the diff tab when jumping within the same file.
  if (origin.diff && isDiffTab(origin.path)) {
    const originDisk = stripDiffTabPrefix(origin.path);
    const normOriginDisk = normNavPath(originDisk);
    if (normTarget === normOriginNav || normTarget === normOriginDisk) {
      const side: 'a' | 'b' | 'del-file' = normTarget === normOriginNav ? (origin.side ?? 'b') : 'b';
      return {
        openPath: origin.path,
        diff: true,
        at: { line, col, len, side },
        destPoint: { path: origin.path, line, col, diff: true, side, rev: origin.rev },
      };
    }
  }

  // 4. Cross-file jump from a git diff, commit diff, or file-compare view: open the target in its own diff tab
  // when it also has changes. Search-replace preview (`origin.path` is a normal path without `comparePath`) stays normal.
  const fromGitOrCompareDiff = isDiffTab(origin.path) || isCommitTabKey(origin.path) || !!origin.comparePath;
  if (origin.diff && fromGitOrCompareDiff && (targetHasChange || targetIsDeleted)) {
    const openPath = diffTabPath(cleanTarget);
    const side: 'b' | 'del-file' = targetIsDeleted ? 'del-file' : 'b';
    return {
      openPath,
      diff: true,
      at: { line, col, len, side },
      destPoint: { path: openPath, line, col, diff: true, side },
    };
  }

  // 5. Normal file jump (or cross-file jump from diff to an unchanged file).
  return {
    openPath: cleanTarget,
    diff: false,
    at: { line, col, len },
    destPoint: { path: cleanTarget, line, col, diff: false, side: 'b' },
  };
}
