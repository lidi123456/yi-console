// Pure multi-tab, navigation history, dual split-pane, and document stats helpers for Notes.
// Kept DOM-free so tab lifecycle, history stacks, path propagation on rename/delete, and word counting
// are thoroughly unit-tested in Node.

export interface NoteTab {
  path: string;
  pinned?: boolean;
}

export interface NoteHistoryStack {
  back: string[];
  forward: string[];
}

export type NotePaneId = 'primary' | 'secondary';
export type NoteDockTab = 'ai' | 'links' | 'outline' | 'graph';

export interface NoteDocStats {
  words: number;
  chars: number;
  readMins: number;
}

export interface TabStripOverflowState {
  overflow: boolean;
  moreLeft: boolean;
  moreRight: boolean;
}

/** Measure horizontal overflow and left/right edge fade state for a scrollable tab strip. */
export function measureTabStripOverflow(
  scrollLeft: number,
  clientWidth: number,
  scrollWidth: number,
): TabStripOverflowState {
  const overflow = clientWidth > 0 && scrollWidth > clientWidth + 1;
  return {
    overflow,
    moreLeft: overflow && scrollLeft > 1,
    moreRight: overflow && scrollLeft + clientWidth < scrollWidth - 1,
  };
}

/** Compute the minimal `scrollLeft` update that brings an active tab fully into view (respecting edge fade padding). */
export function computeActiveTabScrollLeft({
  scrollLeft,
  clientWidth,
  scrollWidth,
  tabLeft,
  tabWidth,
  fadePad = 16,
}: {
  scrollLeft: number;
  clientWidth: number;
  scrollWidth: number;
  tabLeft: number;
  tabWidth: number;
  fadePad?: number;
}): number {
  const maxScroll = Math.max(0, scrollWidth - clientWidth);
  if (maxScroll <= 0 || clientWidth <= 0) return 0;
  const cur = Math.max(0, Math.min(maxScroll, scrollLeft));
  // When a single tab is wider than the visible strip, pin its leading edge idempotently instead of oscillating
  if (tabWidth >= clientWidth) {
    return Math.max(0, Math.min(maxScroll, tabLeft));
  }
  const pad = tabWidth + fadePad * 2 <= clientWidth ? fadePad : 0;
  const tabRight = tabLeft + tabWidth;
  const needLeftPad = tabLeft > 1 ? pad : 0;
  const needRightPad = tabRight < scrollWidth - 1 ? pad : 0;
  if (tabLeft < cur + (cur > 1 ? needLeftPad : 0)) {
    return Math.max(0, Math.min(maxScroll, tabLeft - needLeftPad));
  }
  if (tabRight > cur + clientWidth - needRightPad) {
    return Math.max(0, Math.min(maxScroll, tabRight - clientWidth + needRightPad));
  }
  return cur;
}

const MAX_TABS = 24;
const MAX_HISTORY = 50;
const MAX_CLOSED = 20;
const DRAFT_PREFIX = '__draft__:';

/** Virtual workspace tab path for the full-pane Global Relation Graph (never hits disk or `notes.get`). */
export const GRAPH_TAB_PATH = '__graph__';

/** Virtual workspace tab prefix for full interactive PDF viewer tabs (`__pdf__:<relPath>`). */
export const PDF_TAB_PREFIX = '__pdf__:';

export function makePdfTabPath(relPath: string): string {
  const clean = relPath.trim().replace(/^\/+/, '');
  return `${PDF_TAB_PREFIX}${clean}`;
}

export function parsePdfTabPath(path: string | null | undefined): string | null {
  if (!path || !path.startsWith(PDF_TAB_PREFIX)) return null;
  const rel = path.slice(PDF_TAB_PREFIX.length).trim();
  return rel || null;
}

export function isPdfVirtualTab(path: string | null | undefined): boolean {
  return parsePdfTabPath(path) !== null;
}

export function isVirtualNoteTab(path: string | null | undefined): boolean {
  return path === GRAPH_TAB_PATH || isPdfVirtualTab(path);
}

export function emptyHistory(): NoteHistoryStack {
  return { back: [], forward: [] };
}

/** Open or focus `path` in `tabs`. Preserves pinned ordering (pinned tabs always stay at the left). */
export function openNoteTab(
  tabs: readonly NoteTab[],
  path: string,
  opts?: { currentPath?: string | null; inNewTab?: boolean },
): NoteTab[] {
  const clean = path.trim();
  if (!clean) return [...tabs];
  if (tabs.some((t) => t.path === clean)) return [...tabs];

  const next = [...tabs];
  if (
    opts?.inNewTab === false &&
    opts?.currentPath &&
    !opts.currentPath.startsWith(DRAFT_PREFIX) &&
    !isVirtualNoteTab(opts.currentPath)
  ) {
    const idx = next.findIndex((t) => t.path === opts.currentPath && !t.pinned);
    if (idx >= 0) {
      next[idx] = { path: clean };
      return next;
    }
  }
  next.push({ path: clean });
  // Trim oldest unpinned non-draft/non-virtual tab if exceeding MAX_TABS
  if (next.length > MAX_TABS) {
    const dropIdx = next.findIndex(
      (t) => !t.pinned && !t.path.startsWith(DRAFT_PREFIX) && !isVirtualNoteTab(t.path) && t.path !== clean,
    );
    if (dropIdx >= 0) next.splice(dropIdx, 1);
  }
  return next;
}

export function togglePinNoteTab(tabs: readonly NoteTab[], path: string): NoteTab[] {
  const target = tabs.find((t) => t.path === path);
  if (!target) return [...tabs];
  const nextPinned = !target.pinned;
  const updated = tabs.map((t) => (t.path === path ? { ...t, pinned: nextPinned } : t));
  const pinned = updated.filter((t) => t.pinned);
  const regular = updated.filter((t) => !t.pinned);
  return [...pinned, ...regular];
}

export function closeNoteTab(
  tabs: readonly NoteTab[],
  activePath: string | null,
  targetPath: string,
  closedStack: readonly string[] = [],
): { tabs: NoteTab[]; activePath: string | null; closedStack: string[] } {
  const idx = tabs.findIndex((t) => t.path === targetPath);
  if (idx < 0) return { tabs: [...tabs], activePath, closedStack: [...closedStack] };
  const nextTabs = tabs.filter((_, i) => i !== idx);
  let nextActive = activePath;
  if (activePath === targetPath) {
    if (nextTabs.length === 0) nextActive = null;
    else nextActive = nextTabs[Math.min(idx, nextTabs.length - 1)].path;
  }
  const nextClosed =
    targetPath.startsWith(DRAFT_PREFIX) || isVirtualNoteTab(targetPath)
      ? [...closedStack]
      : [targetPath, ...closedStack.filter((p) => p !== targetPath)].slice(0, MAX_CLOSED);
  return { tabs: nextTabs, activePath: nextActive, closedStack: nextClosed };
}

export function closeOtherNoteTabs(
  tabs: readonly NoteTab[],
  keepPath: string,
): { tabs: NoteTab[]; activePath: string | null } {
  const kept = tabs.filter((t) => t.path === keepPath || t.pinned);
  return {
    tabs: kept,
    activePath: kept.some((t) => t.path === keepPath) ? keepPath : kept[0]?.path ?? null,
  };
}

export function closeRightNoteTabs(
  tabs: readonly NoteTab[],
  anchorPath: string,
  activePath: string | null,
): { tabs: NoteTab[]; activePath: string | null } {
  const idx = tabs.findIndex((t) => t.path === anchorPath);
  if (idx < 0) return { tabs: [...tabs], activePath };
  const kept = tabs.filter((t, i) => i <= idx || t.pinned);
  const nextActive = activePath && kept.some((t) => t.path === activePath) ? activePath : anchorPath;
  return { tabs: kept, activePath: nextActive };
}

export function pushHistory(
  stack: NoteHistoryStack,
  fromPath: string | null,
  toPath: string,
): NoteHistoryStack {
  if (!fromPath || fromPath === toPath) return stack;
  const back = [...stack.back];
  if (back[back.length - 1] !== fromPath) back.push(fromPath);
  if (back.length > MAX_HISTORY) back.splice(0, back.length - MAX_HISTORY);
  return { back, forward: [] };
}

export function stepHistoryBack(
  stack: NoteHistoryStack,
  currentPath: string | null,
): { target: string | null; stack: NoteHistoryStack } {
  if (stack.back.length === 0) return { target: null, stack };
  const back = [...stack.back];
  const target = back.pop()!;
  const forward = currentPath && currentPath !== target ? [currentPath, ...stack.forward].slice(0, MAX_HISTORY) : [...stack.forward];
  return { target, stack: { back, forward } };
}

export function stepHistoryForward(
  stack: NoteHistoryStack,
  currentPath: string | null,
): { target: string | null; stack: NoteHistoryStack } {
  if (stack.forward.length === 0) return { target: null, stack };
  const forward = [...stack.forward];
  const target = forward.shift()!;
  const back = currentPath && currentPath !== target ? [...stack.back, currentPath].slice(-MAX_HISTORY) : [...stack.back];
  return { target, stack: { back, forward } };
}

/** Rewrite a single note/PDF path or every note/PDF under a renamed folder across tabs and history. */
export function mapPathOnRename(path: string, fromPath: string, toPath: string, isFolder = false): string {
  const pdfRel = parsePdfTabPath(path);
  const inner = pdfRel ?? path;
  let mapped: string;
  if (!isFolder) {
    mapped = inner === fromPath ? toPath : inner;
  } else {
    const fromPrefix = `${fromPath.replace(/^\/+|\/+$/g, '')}/`;
    const toPrefix = `${toPath.replace(/^\/+|\/+$/g, '')}/`;
    mapped = inner.startsWith(fromPrefix) ? `${toPrefix}${inner.slice(fromPrefix.length)}` : inner;
  }
  return pdfRel !== null ? makePdfTabPath(mapped) : mapped;
}

export function rewriteTabsOnRename(
  tabs: readonly NoteTab[],
  fromPath: string,
  toPath: string,
  isFolder = false,
): NoteTab[] {
  const seen = new Set<string>();
  const out: NoteTab[] = [];
  for (const t of tabs) {
    const mapped = mapPathOnRename(t.path, fromPath, toPath, isFolder);
    if (seen.has(mapped)) continue;
    seen.add(mapped);
    out.push({ ...t, path: mapped });
  }
  return out;
}

export function rewriteHistoryOnRename(
  stack: NoteHistoryStack,
  fromPath: string,
  toPath: string,
  isFolder = false,
): NoteHistoryStack {
  return {
    back: stack.back.map((p) => mapPathOnRename(p, fromPath, toPath, isFolder)),
    forward: stack.forward.map((p) => mapPathOnRename(p, fromPath, toPath, isFolder)),
  };
}

export function isTrashNotePath(path: string | null | undefined): boolean {
  return Boolean(path && (path === '.trash' || path.startsWith('.trash/')));
}

function matchesDeletedPath(path: string, deletedPath: string, isFolder = false): boolean {
  const inner = parsePdfTabPath(path) ?? path;
  return isFolder ? inner.startsWith(`${deletedPath.replace(/^\/+|\/+$/g, '')}/`) : inner === deletedPath;
}

export function pruneTabsOnDelete(
  tabs: readonly NoteTab[],
  activePath: string | null,
  deletedPath: string,
  isFolder = false,
): { tabs: NoteTab[]; activePath: string | null } {
  const matches = (p: string) => matchesDeletedPath(p, deletedPath, isFolder);
  const nextTabs = tabs.filter((t) => !matches(t.path));
  const nextActive = activePath && matches(activePath) ? nextTabs[0]?.path ?? null : activePath;
  return { tabs: nextTabs, activePath: nextActive };
}

export function pruneHistoryOnDelete(
  stack: NoteHistoryStack,
  deletedPath: string,
  isFolder = false,
): NoteHistoryStack {
  const matches = (p: string) => matchesDeletedPath(p, deletedPath, isFolder);
  const dedup = (items: readonly string[]) => {
    const out: string[] = [];
    for (const p of items) {
      if (matches(p)) continue;
      if (out[out.length - 1] !== p) out.push(p);
    }
    return out;
  };
  return {
    back: dedup(stack.back),
    forward: dedup(stack.forward),
  };
}

export function pruneClosedTabsOnDelete(
  closedTabs: readonly string[],
  deletedPath: string,
  isFolder = false,
): string[] {
  return closedTabs.filter((p) => !matchesDeletedPath(p, deletedPath, isFolder));
}

export interface PersistedVaultTabMaps {
  tabsByVault?: Record<string, NoteTab[]>;
  lastPathByVault?: Record<string, string>;
  secondaryPathByVault?: Record<string, string>;
}

/** Remove `.trash/` entries for a specific vaultKey from persisted workspace tab/path maps. */
export function prunePersistedVaultTrash<T extends PersistedVaultTabMaps>(cur: T, vaultKey: string): T {
  const nextTabs = cur.tabsByVault ? { ...cur.tabsByVault } : undefined;
  const nextLast = cur.lastPathByVault ? { ...cur.lastPathByVault } : undefined;
  const nextSec = cur.secondaryPathByVault ? { ...cur.secondaryPathByVault } : undefined;

  let remainingTabs: NoteTab[] | undefined;
  if (nextTabs && Array.isArray(nextTabs[vaultKey])) {
    remainingTabs = nextTabs[vaultKey].filter((tb) => !isTrashNotePath(tb.path));
    nextTabs[vaultKey] = remainingTabs;
  }
  if (nextLast && isTrashNotePath(nextLast[vaultKey])) {
    const fallback = remainingTabs?.[0]?.path;
    if (fallback) nextLast[vaultKey] = fallback;
    else delete nextLast[vaultKey];
  }
  if (nextSec && isTrashNotePath(nextSec[vaultKey])) {
    delete nextSec[vaultKey];
  }

  return {
    ...cur,
    ...(nextTabs ? { tabsByVault: nextTabs } : {}),
    ...(nextLast ? { lastPathByVault: nextLast } : {}),
    ...(nextSec ? { secondaryPathByVault: nextSec } : {}),
  };
}

/** Compute CJK-aware word count, character count, and estimated reading minutes from Markdown body text. */
export function computeNoteStats(body: string): NoteDocStats {
  if (!body) return { words: 0, chars: 0, readMins: 0 };
  // Strip fenced code markers and Markdown punctuation lightly so word counts stay realistic
  const stripped = body
    .replace(/```[\s\S]*?```/g, (m) => m.replace(/^```[^\n]*\n?|\n?```$/g, ''))
    .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/\[\[([^\]|]+)\|([^\]]+)\]\]/g, '$2')
    .replace(/\[\[([^\]]+)\]\]/g, '$1')
    .replace(/[#>*_`~=-]/g, ' ');
  const cjkMatches = stripped.match(/[\u3400-\u4dbf\u4e00-\u9fff\u3040-\u30ff\uac00-\ud7af]/g);
  const cjkCount = cjkMatches ? cjkMatches.length : 0;
  const nonCjk = stripped.replace(/[\u3400-\u4dbf\u4e00-\u9fff\u3040-\u30ff\uac00-\ud7af]/g, ' ');
  const latinMatches = nonCjk.match(/[A-Za-z0-9]+(?:['’-][A-Za-z0-9]+)*/g);
  const latinCount = latinMatches ? latinMatches.length : 0;
  const words = cjkCount + latinCount;
  const chars = body.replace(/\s+/g, '').length;
  const readMins = words === 0 ? 0 : Math.max(1, Math.round(words / 260));
  return { words, chars, readMins };
}

const ASCII_WORD_RE = /[A-Za-z0-9_]/;

/**
 * Safely convert the first unmasked plain-text occurrence of `targetTitle` in `line` into `[[targetTitle]]`.
 * Skips inline code spans (`` `...` ``), existing `[[...]]` wikilinks, and Markdown `[text](url)` / `![alt](url)` links,
 * and enforces ASCII word boundaries on ASCII-alphanumeric edges so substrings like `AlphaSpec` are never corrupted.
 * Returns `null` when no safe plain mention exists on `line`.
 */
export function replacePlainMentionInLine(line: string, targetTitle: string): string | null {
  const clean = targetTitle.trim();
  if (!clean || line.length < clean.length) return null;

  const n = line.length;
  const masked = new Uint8Array(n);
  let i = 0;
  while (i < n) {
    // 1. Inline code spans (`...` or ``...``)
    if (line[i] === '`') {
      let ticks = 1;
      while (i + ticks < n && line[i + ticks] === '`') ticks++;
      const closeIdx = line.indexOf('`'.repeat(ticks), i + ticks);
      const end = closeIdx >= 0 ? closeIdx + ticks : n;
      masked.fill(1, i, end);
      i = end;
      continue;
    }
    // 2. Existing wikilinks `[[...]]` or embeds `![[...]]`
    if (
      (line[i] === '[' && line[i + 1] === '[') ||
      (line[i] === '!' && line[i + 1] === '[' && line[i + 2] === '[')
    ) {
      const start = i;
      const openLen = line[i] === '!' ? 3 : 2;
      const closeIdx = line.indexOf(']]', start + openLen);
      if (closeIdx >= 0) {
        const end = closeIdx + 2;
        masked.fill(1, start, end);
        i = end;
        continue;
      }
    }
    // 3. Markdown links `[label](url)` or images `![alt](url)`
    if (line[i] === '[' || (line[i] === '!' && line[i + 1] === '[')) {
      const start = i;
      const openBracket = line[i] === '!' ? i + 1 : i;
      const closeBracket = line.indexOf(']', openBracket + 1);
      if (closeBracket > openBracket && line[closeBracket + 1] === '(') {
        const closeParen = line.indexOf(')', closeBracket + 2);
        if (closeParen > closeBracket + 1) {
          const end = closeParen + 1;
          masked.fill(1, start, end);
          i = end;
          continue;
        }
      }
    }
    i++;
  }

  const needle = clean.toLowerCase();
  const len = clean.length;
  const checkLeft = ASCII_WORD_RE.test(clean[0]);
  const checkRight = ASCII_WORD_RE.test(clean[len - 1]);

  for (let pos = 0; pos <= n - len; pos++) {
    if (masked[pos]) continue;
    if (line.slice(pos, pos + len).toLowerCase() !== needle) continue;
    let blocked = false;
    for (let k = pos; k < pos + len; k++) {
      if (masked[k]) {
        blocked = true;
        break;
      }
    }
    if (blocked) continue;
    if (checkLeft && pos > 0 && ASCII_WORD_RE.test(line[pos - 1])) continue;
    if (checkRight && pos + len < n && ASCII_WORD_RE.test(line[pos + len])) continue;
    return `${line.slice(0, pos)}[[${clean}]]${line.slice(pos + len)}`;
  }

  return null;
}

export type InlineRenamePlan =
  | { kind: 'noop' }
  | { kind: 'patchPropertyTitle'; title: string }
  | { kind: 'rename'; toPath: string; syncTitle?: string };

/**
 * Compute how an inline title / breadcrumb edit should persist for a saved note:
 * - Markdown notes with an explicit YAML frontmatter `title` patch `properties.title`.
 * - Markdown notes without frontmatter `title`, HTML artifacts, and Jupyter notebooks rename the file;
 *   HTML and Notebook also pass `syncTitle` so the backend synchronizes `<title>` / `metadata.yi_console.title`
 *   even when the target filename already matches `curPath`.
 */
export function planInlineNoteRename(params: {
  rawInput: string;
  curPath: string;
  curFolder: string;
  curTitle: string;
  docKind: 'markdown' | 'notebook' | 'html' | 'canvas';
  hasMarkdownFrontmatterTitle: boolean;
}): InlineRenamePlan {
  const { rawInput, curPath, curFolder, curTitle, docKind, hasMarkdownFrontmatterTitle } = params;
  const clean = rawInput.replace(/\r?\n/g, ' ').trim();
  if (!clean || clean === curTitle) return { kind: 'noop' };

  if (docKind === 'markdown' && hasMarkdownFrontmatterTitle) {
    return { kind: 'patchPropertyTitle', title: clean };
  }

  const stripped =
    docKind === 'notebook'
      ? clean.replace(/\.ipynb$/i, '').trim()
      : docKind === 'html'
        ? clean.replace(/\.html?$/i, '').trim()
        : docKind === 'canvas'
          ? clean.replace(/\.canvas$/i, '').trim()
          : clean.replace(/\.md$/i, '').trim();
  if (!stripped) return { kind: 'noop' };

  const safeStem = stripped
    .replace(/[\u0000-\u001f\\/:*?"<>|]+/g, '-')
    .trim()
    .slice(0, 120)
    .replace(/^\.+|\.+$/g, '')
    .trim();
  if (!safeStem) return { kind: 'noop' };

  const ext =
    docKind === 'notebook'
      ? '.ipynb'
      : docKind === 'html'
        ? /\.htm$/i.test(curPath)
          ? '.htm'
          : '.html'
        : docKind === 'canvas'
          ? '.canvas'
          : '.md';
  const toPath = curFolder ? `${curFolder}/${safeStem}${ext}` : `${safeStem}${ext}`;

  if (toPath === curPath && (docKind === 'markdown' || docKind === 'canvas' || stripped === curTitle)) {
    return { kind: 'noop' };
  }

  return {
    kind: 'rename',
    toPath,
    ...(docKind === 'html' || docKind === 'notebook' ? { syncTitle: stripped } : {}),
  };
}
