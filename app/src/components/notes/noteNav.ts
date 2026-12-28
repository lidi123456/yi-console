// Pure navigation tree and chronological grouping helpers for the Notes left sidebar.
// Kept DOM-free so all tree building, folder pruning, move-path math, and time bucketing are unit-tested in Node.

import type { FolderNode, NoteMeta } from '../../notes';

export type NotesNavMode = 'tree' | 'timeline' | 'bookmarks';
export type TimelineDensity = 'card' | 'compact';
export type NoteSortKey = 'updated' | 'created' | 'title';
export type TimeGroupKey = 'pinned' | 'today' | 'last7d' | 'last30d' | 'older' | 'all';

export interface NoteTreeFolder {
  path: string;
  name: string;
  depth: number;
  totalCount: number;
  subfolders: NoteTreeFolder[];
  notes: NoteMeta[];
}

export interface NoteTreeModel {
  pinned: NoteMeta[];
  folders: NoteTreeFolder[];
  rootNotes: NoteMeta[];
}

export interface TimeNoteGroup {
  key: TimeGroupKey;
  notes: NoteMeta[];
}

function compareNotes(a: NoteMeta, b: NoteMeta, sort: NoteSortKey): number {
  if (sort === 'title') {
    return a.title.toLowerCase().localeCompare(b.title.toLowerCase()) || a.path.localeCompare(b.path);
  }
  if (sort === 'created') {
    return b.createdAt - a.createdAt || a.path.localeCompare(b.path);
  }
  return b.updatedAt - a.updatedAt || a.path.localeCompare(b.path);
}

/** Return all ancestor folder paths for a note or subfolder path (e.g. `"A/B/doc.md"` -> `["A", "A/B"]`). */
export function ancestorFolders(relPath: string): string[] {
  const clean = relPath.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
  const parts = clean.split('/').filter(Boolean);
  if (parts.length <= 1) return [];
  const out: string[] = [];
  let acc = '';
  for (let i = 0; i < parts.length - 1; i++) {
    acc = acc ? `${acc}/${parts[i]}` : parts[i];
    out.push(acc);
  }
  return out;
}

/** Return every folder path present in a recursive `NoteTreeFolder[]` list. */
export function collectTreeFolderPaths(folders: readonly NoteTreeFolder[]): string[] {
  const out: string[] = [];
  const walk = (nodes: readonly NoteTreeFolder[]) => {
    for (const n of nodes) {
      out.push(n.path);
      if (n.subfolders.length) walk(n.subfolders);
    }
  };
  walk(folders);
  return out;
}

/**
 * Build a hierarchical folder + notes tree combining backend `FolderNode[]` (including empty folders)
 * with the currently visible `NoteMeta[]`.
 */
export function buildNoteTree(
  folders: readonly FolderNode[],
  notes: readonly NoteMeta[],
  sort: NoteSortKey,
  includeEmptyFolders = true,
): NoteTreeModel {
  const notesByFolder = new Map<string, NoteMeta[]>();
  const pinned: NoteMeta[] = [];

  for (const n of notes) {
    if (n.pinned && !n.inTrash) pinned.push(n);
    const f = (n.folder || '').replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
    const bucket = notesByFolder.get(f);
    if (bucket) bucket.push(n);
    else notesByFolder.set(f, [n]);
  }

  pinned.sort((a, b) => compareNotes(a, b, sort));
  for (const list of notesByFolder.values()) {
    list.sort((a, b) => compareNotes(a, b, sort));
  }

  // Merge folder paths from both backend folder tree and visible notes so nothing is ever orphaned
  const folderSet = new Set<string>();
  const addWithAncestors = (p: string) => {
    const clean = p.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
    if (!clean) return;
    let acc = '';
    for (const seg of clean.split('/')) {
      if (!seg) continue;
      acc = acc ? `${acc}/${seg}` : seg;
      folderSet.add(acc);
    }
  };
  const walkFolders = (nodes: readonly FolderNode[]) => {
    for (const n of nodes) {
      addWithAncestors(n.path);
      if (n.children.length) walkFolders(n.children);
    }
  };
  walkFolders(folders);
  for (const f of notesByFolder.keys()) {
    if (f) addWithAncestors(f);
  }

  const allPaths = Array.from(folderSet).sort((a, b) => a.localeCompare(b));

  const buildChildren = (parent: string, depth: number): NoteTreeFolder[] => {
    const out: NoteTreeFolder[] = [];
    const prefix = parent ? `${parent}/` : '';
    for (const path of allPaths) {
      let isDirect = false;
      if (!parent) {
        isDirect = !path.includes('/');
      } else if (path.startsWith(prefix)) {
        const rest = path.slice(prefix.length);
        isDirect = rest.length > 0 && !rest.includes('/');
      }
      if (!isDirect) continue;
      const name = path.includes('/') ? path.slice(path.lastIndexOf('/') + 1) : path;
      const directNotes = notesByFolder.get(path) ?? [];
      const subfolders = buildChildren(path, depth + 1);
      const totalCount = directNotes.length + subfolders.reduce((acc, c) => acc + c.totalCount, 0);
      if (!includeEmptyFolders && totalCount === 0) continue;
      out.push({
        path,
        name,
        depth,
        totalCount,
        subfolders,
        notes: directNotes,
      });
    }
    return out;
  };

  return {
    pinned,
    folders: buildChildren('', 0),
    rootNotes: notesByFolder.get('') ?? [],
  };
}

/**
 * Group notes into chronological sections (`pinned`, `today`, `last7d`, `last30d`, `older`)
 * when sorted by `updated` or `created`, or `pinned` + `all` when sorted alphabetically by `title`.
 */
export function groupNotesByTime(
  notes: readonly NoteMeta[],
  sort: NoteSortKey,
  nowMs = Date.now(),
): TimeNoteGroup[] {
  if (notes.length === 0) return [];

  const pinned: NoteMeta[] = [];
  const rest: NoteMeta[] = [];
  for (const n of notes) {
    if (n.pinned && !n.inTrash) pinned.push(n);
    else rest.push(n);
  }

  if (sort === 'title') {
    const groups: TimeNoteGroup[] = [];
    if (pinned.length > 0) groups.push({ key: 'pinned', notes: pinned });
    if (rest.length > 0) groups.push({ key: 'all', notes: rest });
    return groups;
  }

  const now = new Date(nowMs);
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const startOfLast7d = startOfToday - 6 * 86_400_000;
  const startOfLast30d = startOfToday - 29 * 86_400_000;

  const today: NoteMeta[] = [];
  const last7d: NoteMeta[] = [];
  const last30d: NoteMeta[] = [];
  const older: NoteMeta[] = [];

  for (const n of rest) {
    const ts = sort === 'created' ? n.createdAt : n.updatedAt;
    if (ts >= startOfToday) today.push(n);
    else if (ts >= startOfLast7d) last7d.push(n);
    else if (ts >= startOfLast30d) last30d.push(n);
    else older.push(n);
  }

  const groups: TimeNoteGroup[] = [];
  if (pinned.length > 0) groups.push({ key: 'pinned', notes: pinned });
  if (today.length > 0) groups.push({ key: 'today', notes: today });
  if (last7d.length > 0) groups.push({ key: 'last7d', notes: last7d });
  if (last30d.length > 0) groups.push({ key: 'last30d', notes: last30d });
  if (older.length > 0) groups.push({ key: 'older', notes: older });
  return groups;
}

/**
 * Compute destination vault-relative `.md` path when moving a note into `targetFolder` (empty string = vault root).
 * Returns `null` if the note is already located directly in `targetFolder`.
 */
export function computeMovedNotePath(fromPath: string, targetFolder: string): string | null {
  const cleanFrom = fromPath.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
  if (!cleanFrom) return null;
  const fileName = cleanFrom.includes('/') ? cleanFrom.slice(cleanFrom.lastIndexOf('/') + 1) : cleanFrom;
  const cleanFolder = targetFolder.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
  const toPath = cleanFolder ? `${cleanFolder}/${fileName}` : fileName;
  return toPath === cleanFrom ? null : toPath;
}
