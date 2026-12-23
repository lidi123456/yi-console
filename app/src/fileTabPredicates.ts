/**
 * Discriminated `OpenFile` union and structural predicates over FilePanel tab state
 * so virtual tabs (`web`, `commit`, `review`, `side`, `untitled`, `deleted`),
 * independent diff tabs (`diff:<absPath>`), and disk file variants (`text`, `binary`,
 * `image`, `pdf`) are handled consistently.
 */

export const DIFF_PREFIX = 'diff:';

const COMMIT_TAB_RE = /^git:[0-9a-f]{4,64}(?:\.\.[0-9a-f]{4,64})?:/;
const stripVerbatim = (p: string): string => (/^\\\\\?\\[a-z]:/i.test(p) ? p.slice(4) : p);

/** Whether a tab key represents a working-tree / branch / turn diff tab (`diff:<absPath>`). */
export function isDiffTab(t: string | null | undefined): boolean {
  return !!t && t.startsWith(DIFF_PREFIX) && t.length > DIFF_PREFIX.length;
}

/** Build the diff tab key (`diff:<absPath>`) for an absolute workspace disk path. */
export function diffTabPath(absPath: string): string {
  const clean = stripVerbatim(absPath);
  if (clean.startsWith(DIFF_PREFIX)) return `${DIFF_PREFIX}${stripVerbatim(clean.slice(DIFF_PREFIX.length))}`;
  return `${DIFF_PREFIX}${clean}`;
}

/** Unwrap a `diff:` tab key to its underlying disk path; strips Windows `\\?\` verbatim prefixes too. */
export function stripDiffTabPrefix(t: string): string {
  return isDiffTab(t) ? stripVerbatim(t.slice(DIFF_PREFIX.length)) : stripVerbatim(t);
}

/** Whether a tab key represents a commit or commit-range diff tab (`git:<hash>:<rel>`). */
export function isCommitTabKey(t: string | null | undefined): boolean {
  return !!t && COMMIT_TAB_RE.test(t);
}

/** Whether a tab key is backed by a workspace disk file (either normal `<absPath>` or `diff:<absPath>`). */
export function isDiskBackedTabKey(t: string | null | undefined): boolean {
  if (!t) return false;
  if (
    t.startsWith('side:') ||
    t.startsWith('subagent:') ||
    t.startsWith('review:') ||
    t.startsWith('web:') ||
    t.startsWith('aiweb:') ||
    t.startsWith('note:') ||
    t.startsWith('untitled:') ||
    COMMIT_TAB_RE.test(t)
  ) {
    return false;
  }
  return !t.startsWith(DIFF_PREFIX) || t.length > DIFF_PREFIX.length;
}

export interface CommitFileMeta {
  hash: string;
  baseHash?: string;
  rel: string;
  subject: string;
  message: string;
  author: string;
  time: number;
  status: string;
  diff: string;
}

export interface FsReadResult {
  path: string;
  content: string;
  binary: boolean;
  truncated: boolean;
  notUtf8?: boolean;
  size: number;
  modified: number;
}

export interface OpenTextFile {
  kind: 'text';
  path: string;
  content: string;
  /** Content being edited */
  draft: string;
  truncated: boolean;
  /** Not valid UTF-8 (GBK and the like): shown lossily, so read-only to keep saving from corrupting it */
  notUtf8?: boolean;
  size: number;
  modified: number;
  /** Incremented on every read from disk; the editor rebuilds when it changes */
  rev: number;
}

export interface OpenBinaryFile {
  kind: 'binary';
  path: string;
  size: number;
  modified: number;
  rev: number;
}

export interface OpenImageFile {
  kind: 'image';
  path: string;
  /** Image: data or streaming URL */
  image: string;
  size: number;
  modified: number;
  rev: number;
}

export interface OpenPdfFile {
  kind: 'pdf';
  path: string;
  /** PDF: base64 (remote fallback) */
  pdf?: string;
  /** PDF: streaming URL on ahfs / /fsv/ */
  pdfSrc?: string;
  size: number;
  modified: number;
  rev: number;
}

export interface OpenMediaFile {
  kind: 'video' | 'audio';
  path: string;
  /** Streaming Range URL on ahfs / /fsv/ */
  mediaSrc: string;
  size: number;
  modified: number;
  rev: number;
}

export interface OpenDeletedFile {
  kind: 'deleted';
  path: string;
  rev: number;
}

export interface OpenUntitledFile {
  kind: 'untitled';
  path: string;
  content: '';
  draft: string;
  rev: number;
}

export interface OpenCommitFile {
  kind: 'commit';
  path: string;
  commit: CommitFileMeta;
  rev: number;
}

export interface OpenWebTab {
  kind: 'web';
  path: string;
  rev: number;
}

export interface OpenReviewTab {
  kind: 'review';
  path: string;
  rev: number;
}

export interface OpenSideTab {
  kind: 'side';
  path: string;
  rev: number;
}

export interface OpenSubagentTab {
  kind: 'subagent';
  path: string;
  rev: number;
}

export interface OpenNoteTab {
  kind: 'note';
  path: string;
  rev: number;
}

export type OpenFile =
  | OpenTextFile
  | OpenBinaryFile
  | OpenImageFile
  | OpenPdfFile
  | OpenMediaFile
  | OpenDeletedFile
  | OpenUntitledFile
  | OpenCommitFile
  | OpenWebTab
  | OpenReviewTab
  | OpenSideTab
  | OpenSubagentTab
  | OpenNoteTab;

export type OpenEditableFile = OpenTextFile | OpenUntitledFile;
export type OpenDiskFile = OpenTextFile | OpenBinaryFile | OpenImageFile | OpenPdfFile | OpenMediaFile;

export interface OpenFileFlags {
  kind?: OpenFile['kind'];
  web?: boolean;
  commit?: unknown;
  review?: boolean;
  side?: boolean;
  note?: boolean;
  untitled?: boolean;
  deleted?: boolean;
  image?: string;
  pdf?: string;
  pdfSrc?: string;
  binary?: boolean;
  truncated?: boolean;
  notUtf8?: boolean;
  content?: string;
  draft?: string;
}

/** Construct a typed text or binary `OpenFile` from a daemon `fs.read` response. */
export function openFileFromFsRead(r: FsReadResult, rev: number): OpenTextFile | OpenBinaryFile {
  const path = /^\\\\\?\\[a-z]:/i.test(r.path) ? r.path.slice(4) : r.path;
  if (r.binary) {
    return {
      kind: 'binary',
      path,
      size: r.size,
      modified: r.modified,
      rev,
    };
  }
  return {
    kind: 'text',
    path,
    content: r.content,
    draft: r.content,
    truncated: r.truncated,
    ...(r.notUtf8 ? { notUtf8: true } : {}),
    size: r.size,
    modified: r.modified,
    rev,
  };
}

/** Narrowing guard for variants that hold an editable `content` / `draft` text buffer (`'text' | 'untitled'`). */
export function hasTextBuffer(f: OpenFile | null | undefined): f is OpenEditableFile {
  return !!f && (f.kind === 'text' || f.kind === 'untitled');
}

/** True when an open tab has unsaved local edits relative to its baseline `content`. */
export function isDirtyOpenFile(f: OpenFile | null | undefined): boolean {
  return hasTextBuffer(f) && f.draft !== f.content;
}

/** Disk-backed files eligible for in-memory LRU caching (excludes untitled/deleted/virtual tabs and truncated text). */
export function isCacheableDiskFile(f: OpenFile | null | undefined): f is OpenDiskFile {
  if (!f) return false;
  return (
    f.kind === 'binary' ||
    f.kind === 'image' ||
    f.kind === 'pdf' ||
    f.kind === 'video' ||
    f.kind === 'audio' ||
    (f.kind === 'text' && !f.truncated)
  );
}

/** Full UTF-8 on-disk text files eligible for unsaved draft persistence in `dirtyDraftCache`. */
export function isDraftRestorableFile(f: OpenFile | null | undefined): f is OpenTextFile {
  return !!f && f.kind === 'text' && !f.truncated && !f.notUtf8;
}

/** A workspace or deleted file tab backed by a real repo/disk path (excludes web/commit/review/side virtual tabs). */
export function isWorkspaceFileTab(
  f: OpenFile | null | undefined,
): f is OpenTextFile | OpenBinaryFile | OpenImageFile | OpenPdfFile | OpenMediaFile | OpenDeletedFile | OpenUntitledFile;
export function isWorkspaceFileTab<T extends OpenFileFlags>(f: T | null | undefined): f is T;
export function isWorkspaceFileTab<T extends OpenFileFlags>(f: T | null | undefined): f is T {
  if (!f) return false;
  if (f.kind !== undefined) {
    return (
      f.kind === 'text' ||
      f.kind === 'binary' ||
      f.kind === 'image' ||
      f.kind === 'pdf' ||
      f.kind === 'video' ||
      f.kind === 'audio' ||
      f.kind === 'deleted' ||
      f.kind === 'untitled'
    );
  }
  return !f.web && !f.commit && !f.review && !f.side && !f.note;
}

/** An existing on-disk workspace file (excludes virtual tabs, untitled buffers, and git-deleted stubs). */
export function isDiskFileTab(f: OpenFile | null | undefined): f is OpenDiskFile;
export function isDiskFileTab<T extends OpenFileFlags>(f: T | null | undefined): f is T;
export function isDiskFileTab<T extends OpenFileFlags>(f: T | null | undefined): f is T {
  if (!f) return false;
  if (f.kind !== undefined) {
    return (
      f.kind === 'text' ||
      f.kind === 'binary' ||
      f.kind === 'image' ||
      f.kind === 'pdf' ||
      f.kind === 'video' ||
      f.kind === 'audio'
    );
  }
  return isWorkspaceFileTab(f) && !f.untitled && !f.deleted;
}

/** A plain-text (or raw non-media disk) file safe to revalidate/reload automatically without overwriting virtual or media tabs. */
export function isReloadableTextDiskTab(f: OpenFile | null | undefined): f is OpenTextFile | OpenBinaryFile;
export function isReloadableTextDiskTab<T extends OpenFileFlags>(f: T | null | undefined): f is T;
export function isReloadableTextDiskTab<T extends OpenFileFlags>(f: T | null | undefined): f is T {
  if (!f) return false;
  if (f.kind !== undefined) {
    return f.kind === 'text' || f.kind === 'binary';
  }
  return isDiskFileTab(f) && !f.image && !f.pdf && !f.pdfSrc;
}

/** Any tab representing a browsable file location (real file or commit file, excluding web/review/side/subagent/note tabs). */
export function isNavigableFileTab(f: OpenFile | null | undefined): f is Exclude<OpenFile, OpenWebTab | OpenReviewTab | OpenSideTab | OpenSubagentTab | OpenNoteTab>;
export function isNavigableFileTab<T extends OpenFileFlags>(f: T | null | undefined): f is T;
export function isNavigableFileTab<T extends OpenFileFlags>(f: T | null | undefined): f is T {
  if (!f) return false;
  if (f.kind !== undefined) {
    return f.kind !== 'web' && f.kind !== 'review' && f.kind !== 'side' && f.kind !== 'subagent' && f.kind !== 'note';
  }
  return !f.web && !f.review && !f.side && !f.note;
}

/** Any tab that participates in FilePanel Back/Forward controls, shortcuts, and mouse side buttons (everything except web tabs). */
export function isPanelNavTab(f: OpenFile | null | undefined): f is Exclude<OpenFile, OpenWebTab>;
export function isPanelNavTab<T extends OpenFileFlags>(f: T | null | undefined): f is T;
export function isPanelNavTab<T extends OpenFileFlags>(f: T | null | undefined): f is T {
  if (!f) return false;
  if (f.kind !== undefined) {
    return f.kind !== 'web';
  }
  return !f.web;
}

/** Plain UTF-8 text content that can be edited in CodeEditor / MergeDiff (excludes deleted/truncated/non-UTF-8/binary). */
export function isEditableTextContent(f: OpenFile | null | undefined): f is OpenEditableFile;
export function isEditableTextContent<T extends OpenFileFlags>(f: T | null | undefined): f is T;
export function isEditableTextContent<T extends OpenFileFlags>(f: T | null | undefined): f is T {
  if (!f) return false;
  if (f.kind !== undefined) {
    return f.kind === 'untitled' || (f.kind === 'text' && !f.truncated && !f.notUtf8);
  }
  return !f.deleted && !f.truncated && !f.notUtf8 && !f.binary;
}
