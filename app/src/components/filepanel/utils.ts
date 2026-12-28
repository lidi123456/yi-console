import { isCommitTabKey, isDiffTab } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import { isNoteTab, parseNoteTab } from '../../noteTabPath';
import type { PanelNavPoint } from '../../panelNavHistory';
import { isSubagentTab } from '../../subagentTab';
import type { DirEntry } from '../../types';
import { parseCommitTab } from '../GitHistory';
import { noteAssetIcon, sideSessionIcon, type IconName } from '../Icon';

const tx = getT('filePanel');

/** Per-file size limit for uploads dropped onto the file tree (same as yi-agentd) */
export const UPLOAD_MAX = 50 * 1024 * 1024;
export const TREE_DEFAULT = 300;
export const TREE_MIN = 200;
export const TREE_MAX = 600;
export const MAIN_MIN = 220;
/** Lists longer than this render only the rows in view (plus OVERSCAN above and below), like VS Code's list view */
export const VIRTUAL_MIN = 150;
export const OVERSCAN = 20;
export const SEARCH_LIMIT = 200;

export const FILE_CACHE_MAX_ENTRIES = 12;
export const FILE_CACHE_MAX_BYTES = 6 * 1024 * 1024;
export const GIT_POLL_COOLDOWN_MS = 2000;
export const WT_POLL_COOLDOWN_MS = 30_000;
export const STALE_REOPEN_MS = 10_000;

export const UNTITLED = 'untitled:';
export const isUntitled = (t: string) => t.startsWith(UNTITLED);

/** Untitled text per panel (keyed by per-session tabsKey), so it survives remounts without leaking across sessions */
export const untitledCache = new Map<string, Map<string, string>>();
export const untitledStore = (key: string) => {
  let m = untitledCache.get(key);
  if (!m) untitledCache.set(key, (m = new Map()));
  return m;
};

export function clearUntitledForSession(sessionKey: string, hostId: string, sessionId: string) {
  const prefix = `wp-open-${sessionKey}::`;
  const legacyKey = `wp-open-s-${hostId}/${sessionId}`;
  for (const k of [...untitledCache.keys()]) {
    if (k.startsWith(prefix) || k === legacyKey) untitledCache.delete(k);
  }
}

export function clearUntitledForHost(hostId: string) {
  const prefix = `wp-open-${hostId}::`;
  const legacyPrefix = `wp-open-s-${hostId}/`;
  for (const k of [...untitledCache.keys()]) {
    if (k.startsWith(prefix) || k.startsWith(legacyPrefix)) untitledCache.delete(k);
  }
}

export function pruneUntitledForHost(hostId: string, liveSessionIds: Iterable<string>) {
  const live = new Set(liveSessionIds);
  const prefix = `wp-open-${hostId}::`;
  const legacyPrefix = `wp-open-s-${hostId}/`;
  for (const k of [...untitledCache.keys()]) {
    if (k.startsWith(prefix)) {
      const rest = k.slice(prefix.length);
      const sep = rest.indexOf('::');
      const sid = sep > 0 ? rest.slice(0, sep) : null;
      if (sid !== null && !live.has(sid)) untitledCache.delete(k);
    } else if (k.startsWith(legacyPrefix)) {
      const sid = k.slice(legacyPrefix.length);
      if (!live.has(sid)) untitledCache.delete(k);
    }
  }
}

/** VS Code's label for an untitled file: its first line (whitespace collapsed, at most 40 characters, needs a letter or digit), else Untitled-N */
export const untitledLabel = (t: string, text: string) => {
  const first = text.split(/\r?\n/, 1)[0].slice(0, 400).trim().replace(/\s+/g, ' ');
  return /[\p{L}\p{N}]/u.test(first) ? [...first].slice(0, 40).join('') : t.slice(UNTITLED.length);
};

export const isAbsPath = (p: string) => /^([a-zA-Z]:)?[\\/]/.test(p);

/** Pointer-capture horizontal resize helper for right-docked split panes (dragging left widens, right narrows). */
export function beginWidthDrag(
  e: React.PointerEvent<HTMLDivElement>,
  {
    initialWidth,
    min,
    max,
    onMove,
    onEnd,
    cleanupRef,
  }: {
    initialWidth: number;
    min: number;
    max: number;
    onMove: (width: number) => void;
    onEnd: (width: number) => void;
    cleanupRef: React.MutableRefObject<(() => void) | null>;
  },
) {
  if (e.button !== 0) return;
  e.preventDefault();
  cleanupRef.current?.();

  const handle = e.currentTarget;
  const pointerId = e.pointerId;
  const x0 = e.clientX;
  const w0 = initialWidth;
  let w = Math.round(Math.max(min, Math.min(max, w0)));
  let captured = false;
  try {
    handle.setPointerCapture(pointerId);
    captured = typeof handle.hasPointerCapture === 'function' ? handle.hasPointerCapture(pointerId) : true;
  } catch {
    captured = false;
  }

  const target: EventTarget = captured ? handle : window;
  let done = false;

  const move = (ev: Event) => {
    const pe = ev as PointerEvent;
    w = Math.round(Math.max(min, Math.min(max, w0 - (pe.clientX - x0))));
    onMove(w);
  };

  const finish = () => {
    if (done) return;
    done = true;
    target.removeEventListener('pointermove', move);
    target.removeEventListener('pointerup', finish);
    target.removeEventListener('pointercancel', finish);
    if (captured) {
      handle.removeEventListener('lostpointercapture', finish);
      try {
        if (handle.hasPointerCapture(pointerId)) handle.releasePointerCapture(pointerId);
      } catch {
        /* ignore */
      }
    }
    handle.classList.remove('dragging');
    document.body.classList.remove('resizing');
    if (cleanupRef.current === finish) cleanupRef.current = null;
    onEnd(w);
  };

  cleanupRef.current = finish;
  handle.classList.add('dragging');
  document.body.classList.add('resizing');
  target.addEventListener('pointermove', move);
  target.addEventListener('pointerup', finish);
  target.addEventListener('pointercancel', finish);
  if (captured) handle.addEventListener('lostpointercapture', finish);
}

/** A file's content at a revision (git.blob) */
export type GitBlob = { exists: boolean; text?: string; binary: boolean; tooLarge: boolean; notUtf8: boolean };
export const blobKey = (rev: string, rel: string) => `${rev}\n${rel}`;

export type GitFile = {
  status: string;
  diff: string;
  path: string;
  rel: string;
  oldPath?: string;
  added?: number | null;
  deleted?: number | null;
};

export interface GitInfo {
  repo: string;
  branch: string;
  /** Current HEAD commit (older yi-agentd doesn't send it) */
  head?: string | null;
  ahead?: number | null;
  behind?: number | null;
  /** True when git.changes included current-branch ahead/behind (false on older daemons) */
  hasTrack?: boolean;
  /** Keyed by norm(absolute path); rel is the path relative to the repo root (used for git operations) */
  files: Map<string, GitFile>;
  /** Directories containing changes */
  dirs: Set<string>;
  /** Ignored file paths (norm(absolute path)) from git status --ignored=matching */
  ignoredFiles: Set<string>;
  /** Ignored directory paths (norm(absolute path)), plus `<repo>/.git` */
  ignoredDirs: Set<string>;
  /** Total changed files when yi-agentd returned only the first 10000 */
  total?: number | null;
}

export interface BranchDiffInfo {
  repo: string;
  branch: string;
  base: string | null;
  mergeBase: string | null;
  total?: number | null;
  files: Map<string, GitFile>;
}

export type SaveState = 'saving' | 'conflict' | 'error' | null;

export interface TreeRow {
  key: string;
  /** Absolute path */
  path: string;
  name: string;
  depth: number;
  isDir: boolean;
  expanded?: boolean;
  loading?: boolean;
}

export type NavPoint = PanelNavPoint;

/** Whether `absPath` (file or directory) is ignored by git or sits inside an ignored directory */
export function isGitIgnored(git: GitInfo | null | undefined, absPath: string): boolean {
  if (!git || !absPath) return false;
  const k = norm(absPath);
  if (git.files.has(k)) return false;
  if (git.ignoredFiles.has(k) || git.ignoredDirs.has(k)) return true;
  let i = k.lastIndexOf('/');
  while (i > 0) {
    const d = k.slice(0, i);
    if (git.ignoredDirs.has(d)) return true;
    i = d.lastIndexOf('/');
  }
  return false;
}

/** Older yi-agentd on Windows returned child paths with a \\?\ prefix (and they got stored in tab records); strip it everywhere */
const stripWinVerbatim = (p: string) => (/^\\\\\?\\[a-z]:/i.test(p) ? p.slice(4) : p);
export const unverbatim = (p: string) => (p.startsWith('diff:') ? `diff:${stripWinVerbatim(p.slice(5))}` : stripWinVerbatim(p));

/** For comparing paths: use / everywhere; Windows drive paths are case-insensitive (preserving `diff:` prefixes) */
export const norm = (p: string): string => {
  if (p.startsWith('diff:')) return `diff:${norm(p.slice(5))}`;
  const s = p.replace(/\\/g, '/').replace(/\/+$/, '');
  return /^[a-z]:/i.test(s) ? s.toLowerCase() : s;
};

export function saveStateText(state: string): string {
  if (state === 'dirty') return tx('modified');
  if (state === 'saving') return tx('saving');
  if (state === 'conflict') return tx('changedOnDisk');
  if (state === 'error') return tx('saveFailed');
  return state;
}

export const sepOf = (p: string) => (p.includes('\\') && !p.includes('/') ? '\\' : '/');
export const join = (dir: string, name: string) => {
  const sep = sepOf(dir);
  return dir.endsWith(sep) ? dir + name : dir + sep + name;
};
export const parentOf = (p: string) => {
  const i = Math.max(p.lastIndexOf('/'), p.lastIndexOf('\\'));
  return i > 0 ? p.slice(0, i) : p;
};
export const baseName = (p: string) => p.slice(Math.max(p.lastIndexOf('/'), p.lastIndexOf('\\')) + 1);
export const extOf = (name: string) => (name.includes('.') ? name.slice(name.lastIndexOf('.') + 1).toLowerCase() : '');

export const isCsv = (p: string) => ['csv', 'tsv'].includes(extOf(p));
export const isHtml = (p: string) => ['html', 'htm'].includes(extOf(p));
export const isMarkdown = (p: string) => ['md', 'markdown', 'mdx'].includes(extOf(p));

/** Title of a commit or commit-range file tab: "name @abc1234" or "name @abc1234..def5678"; null if t isn't one */
export const commitTabLabel = (t: string) => {
  const c = parseCommitTab(t);
  if (!c) return null;
  return c.baseHash ? `${baseName(c.rel)} @${c.baseHash.slice(0, 7)}..${c.hash.slice(0, 7)}` : `${baseName(c.rel)} @${c.hash.slice(0, 7)}`;
};

export const IMAGE_MIME: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
  bmp: 'image/bmp',
  ico: 'image/x-icon',
  svg: 'image/svg+xml',
  avif: 'image/avif',
};

/** Flatten into rows following kids */
export function flatten(dir: string, depth: number, kids: Record<string, DirEntry[]>, expanded: Set<string>, out: TreeRow[] = []) {
  for (const e of kids[dir] ?? []) {
    const open = e.isDir && expanded.has(e.path);
    out.push({ key: e.path, path: e.path, name: e.name, depth, isDir: e.isDir, expanded: open });
    if (open) {
      if (kids[e.path]) flatten(e.path, depth + 1, kids, expanded, out);
      else out.push({ key: e.path + '/…', path: '', name: tx('loading'), depth: depth + 1, isDir: false, loading: true });
    }
  }
  return out;
}

interface SearchNode {
  dirs: Map<string, SearchNode>;
  files: string[];
}

/** Arrange search results (relative paths) into a tree: directories with a single subdirectory are merged into a/b/c */
export function searchRows(root: string, paths: string[], collapsed: Set<string>): TreeRow[] {
  const top: SearchNode = { dirs: new Map(), files: [] };
  for (const p of paths) {
    const parts = p.split('/');
    let n = top;
    for (const d of parts.slice(0, -1)) {
      if (!n.dirs.has(d)) n.dirs.set(d, { dirs: new Map(), files: [] });
      n = n.dirs.get(d)!;
    }
    n.files.push(parts[parts.length - 1]);
  }
  const out: TreeRow[] = [];
  const walk = (n: SearchNode, rel: string, depth: number) => {
    for (const [name0, child0] of [...n.dirs.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
      let name = name0;
      let child = child0;
      while (child.files.length === 0 && child.dirs.size === 1) {
        const [k, v] = [...child.dirs.entries()][0];
        name += '/' + k;
        child = v;
      }
      const r = rel ? `${rel}/${name}` : name;
      const open = !collapsed.has(r);
      out.push({ key: 'd:' + r, path: join(root, r), name, depth, isDir: true, expanded: open });
      if (open) walk(child, r, depth + 1);
    }
    for (const f of [...n.files].sort()) {
      const r = rel ? `${rel}/${f}` : f;
      out.push({ key: 'f:' + r, path: join(root, r), name: f, depth, isDir: false });
    }
  };
  walk(top, '', 0);
  return out;
}

/** Last git status per host + directory (like VS Code's Source Control view). In memory only. */
export const gitCache = new Map<string, { git: GitInfo | null; sig: string; ignSig: string; trackSig?: string }>();
export const gitKey = (hostId: string, cwd: string) => `${hostId}\n${cwd}`;

/** Root path and top-level listing per host + directory + hidden-files setting. In memory only. */
export const rootCache = new Map<string, { path: string; entries: DirEntry[] }>();
export const rootKey = (hostId: string, cwd: string, hidden: boolean) => `${hostId}\n${cwd}\n${hidden ? 1 : 0}`;

/** Known worktree paths per (hostId + mainRepo) across panel remounts, so only newly created worktrees trigger the switch banner. */
export const knownWorktreesByRepo = new Map<string, Set<string>>();

export function visibleExpandedDirs(root: string, expanded: Set<string>): string[] {
  const rootN = norm(root);
  const normExp = new Set([...expanded].map(norm));
  const out: string[] = [];
  for (const dir of expanded) {
    const dn = norm(dir);
    if (!dn.startsWith(rootN + '/')) continue;
    let ok = true;
    let cur = dn;
    while (cur.length > rootN.length) {
      const slash = cur.lastIndexOf('/');
      if (slash <= rootN.length) break;
      const parent = cur.slice(0, slash);
      if (!normExp.has(parent)) {
        ok = false;
        break;
      }
      cur = parent;
    }
    if (ok) out.push(dir);
  }
  return out;
}

export const hasFileExt = (p: string) => {
  const n = baseName(p);
  const dot = n.lastIndexOf('.');
  return dot > 0 && dot < n.length - 1 && /^[a-z0-9_-]{1,12}$/i.test(n.slice(dot + 1));
};

/** Shared icon resolver for FilePanel tabs (used by TabBar and the overflow tab menu). */
export function fileTabIcon(t: string, opts: { isReviewSide?: boolean } = {}): IconName {
  if (t.startsWith('side:')) return sideSessionIcon(!!opts.isReviewSide);
  if (isSubagentTab(t)) return 'chat';
  if (t.startsWith('review:')) return 'aiReview';
  if (isNoteTab(t)) return noteAssetIcon(parseNoteTab(t)?.path);
  if (t.startsWith('web:') || t.startsWith('aiweb:')) return 'globe';
  if (isCommitTabKey(t) || isDiffTab(t)) return 'diff';
  return 'file';
}
