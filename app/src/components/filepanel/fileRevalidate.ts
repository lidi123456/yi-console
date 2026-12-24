import type { KeyboardEvent as ReactKeyboardEvent, MutableRefObject, RefObject } from 'react';
import { toB64 } from '../../composerBridge';
import {
  diffTabPath,
  hasTextBuffer,
  isDiffTab,
  openFileFromFsRead,
  stripDiffTabPrefix,
  type FsReadResult,
  type OpenDiskFile,
  type OpenFile,
  type OpenImageFile,
  type OpenPdfFile,
  type OpenUntitledFile,
} from '../../fileTabPredicates';
import { replaceTabPath } from '../../fileTabState';
import { getT } from '../../i18n';
import { isPrimaryMod } from '../../keyboard';
import { isStreamingImageSrc } from '../../previewSupport';
import { isAlreadyExists, isUnknownMethod } from '../../rpcError';
import { errorToast, toast } from '../../store';
import { isTauri, rpc } from '../../transport';
import { previewFileUrl, supportsImagePdfStreamPreview } from '../Browser';
import { IS_MAC } from '../EditorCodeNav';
import { askConfirm, askText } from '../Overlay';
import {
  baseName,
  extOf,
  IMAGE_MIME,
  isAbsPath,
  join,
  norm,
  parentOf,
  sepOf,
  UNTITLED,
  untitledLabel,
  unverbatim,
  UPLOAD_MAX,
  type SaveState,
  type TreeRow,
} from './utils';

const tx = getT('filePanel');

export interface NbMetaEntry {
  etag: string;
  hasDetached: boolean;
}

export const isIpynbPath = (p: string) => extOf(p) === 'ipynb';

export async function revalidateDiskFile(opts: {
  hostId: string;
  isLocal: boolean;
  cached: OpenDiskFile;
  reqPath?: string;
  nbMetaMap: Map<string, NbMetaEntry>;
  nextFileRev: () => number;
  putCachedFile: (f: OpenDiskFile) => void;
}): Promise<OpenDiskFile | 'unchanged'> {
  const { hostId, isLocal, cached, reqPath, nbMetaMap, nextFileRev, putCachedFile } = opts;
  const wantsDiff = isDiffTab(cached.path);
  const targetPath = stripDiffTabPrefix(reqPath ?? cached.path);
  const wrapTab = (f: OpenDiskFile): OpenDiskFile => (wantsDiff ? { ...f, path: diffTabPath(f.path) } : f);
  if (cached.kind === 'video' || cached.kind === 'audio') {
    const r = await previewFileUrl(hostId, targetPath, cached.kind);
    if (r.modified === cached.modified && r.size === cached.size && r.url === cached.mediaSrc) return 'unchanged';
    const fresh: OpenDiskFile = {
      kind: cached.kind,
      path: unverbatim(r.path || targetPath),
      size: r.size ?? 0,
      modified: r.modified ?? 0,
      mediaSrc: r.url,
      rev: nextFileRev(),
    };
    putCachedFile(fresh);
    return wrapTab(fresh);
  }
  const canStreamCached =
    isLocal &&
    ((cached.kind === 'image' && isStreamingImageSrc(cached.image)) || (cached.kind === 'pdf' && !!cached.pdfSrc)) &&
    (await supportsImagePdfStreamPreview());
  if (canStreamCached) {
    const mode = cached.kind === 'image' ? 'image' : 'pdf';
    const prevUrl = cached.kind === 'image' ? cached.image : cached.pdfSrc;
    const r = await previewFileUrl(hostId, targetPath, mode);
    if (r.modified === cached.modified && r.size === cached.size && r.url === prevUrl) return 'unchanged';
    const fresh: OpenDiskFile =
      mode === 'image'
        ? {
            kind: 'image',
            path: unverbatim(r.path || targetPath),
            size: r.size ?? 0,
            modified: r.modified ?? 0,
            image: r.url,
            rev: nextFileRev(),
          }
        : {
            kind: 'pdf',
            path: unverbatim(r.path || targetPath),
            size: r.size ?? 0,
            modified: r.modified ?? 0,
            pdfSrc: r.url,
            rev: nextFileRev(),
          };
    putCachedFile(fresh);
    return wrapTab(fresh);
  }
  const mime = cached.kind === 'image' ? IMAGE_MIME[extOf(targetPath)] : undefined;
  if (cached.kind === 'image' && mime) {
    const r = await rpc<{ unchanged?: boolean; path: string; size: number; modified: number; base64?: string }>(hostId, 'fs.read', {
      path: targetPath,
      image: true,
      ifModified: cached.modified,
      ifSize: cached.size,
    });
    if (r.unchanged) return 'unchanged';
    const dataUrl = `data:${mime};base64,${r.base64 ?? ''}`;
    if (r.modified === cached.modified && r.size === cached.size && dataUrl === cached.image) return 'unchanged';
    const fresh: OpenImageFile = {
      kind: 'image',
      path: unverbatim(r.path || targetPath),
      size: r.size,
      modified: r.modified,
      image: dataUrl,
      rev: nextFileRev(),
    };
    putCachedFile(fresh);
    return wrapTab(fresh);
  }
  if (cached.kind === 'pdf' && cached.pdf) {
    const r = await rpc<{ unchanged?: boolean; path: string; size: number; modified: number; base64?: string }>(hostId, 'fs.read', {
      path: targetPath,
      raw: true,
      ifModified: cached.modified,
      ifSize: cached.size,
    });
    if (r.unchanged) return 'unchanged';
    const b64 = r.base64 ?? '';
    if (r.modified === cached.modified && r.size === cached.size && b64 === cached.pdf) return 'unchanged';
    const fresh: OpenPdfFile = {
      kind: 'pdf',
      path: unverbatim(r.path || targetPath),
      size: r.size,
      modified: r.modified,
      pdf: b64,
      rev: nextFileRev(),
    };
    putCachedFile(fresh);
    return wrapTab(fresh);
  }
  if (isIpynbPath(targetPath)) {
    try {
      const r = await rpc<{ path: string; content: string; size: number; modified: number; etag: string; detachedCount?: number; hasDetached?: boolean }>(
        hostId,
        'fs.readNotebook',
        { path: targetPath },
      );
      const cleanPath = unverbatim(r.path || targetPath);
      const prevMeta = nbMetaMap.get(norm(cleanPath));
      nbMetaMap.set(norm(cleanPath), {
        etag: r.etag,
        hasDetached: Boolean((r.detachedCount ?? 0) > 0 || r.hasDetached),
      });
      if (
        cached.kind === 'text' &&
        r.modified === cached.modified &&
        r.size === cached.size &&
        r.content === cached.content &&
        prevMeta?.etag === r.etag
      ) {
        return 'unchanged';
      }
      const fresh: OpenDiskFile = {
        kind: 'text',
        path: cleanPath,
        content: r.content,
        draft: r.content,
        truncated: false,
        size: r.size,
        modified: r.modified,
        rev: nextFileRev(),
      };
      putCachedFile(fresh);
      return wrapTab(fresh);
    } catch (err) {
      if (!isUnknownMethod(err)) throw err;
    }
  }
  const r = await rpc<{ unchanged?: boolean } & FsReadResult>(hostId, 'fs.read', {
    path: targetPath,
    ifModified: cached.modified,
    ifSize: cached.size,
  });
  if (r.unchanged) return 'unchanged';
  if (
    r.modified === cached.modified &&
    r.size === cached.size &&
    (cached.kind === 'text'
      ? !r.binary && r.content === cached.content && r.truncated === cached.truncated && !!r.notUtf8 === !!cached.notUtf8
      : cached.kind === 'binary' && r.binary)
  ) {
    return 'unchanged';
  }
  const fresh = openFileFromFsRead(r, nextFileRev());
  putCachedFile(fresh);
  return wrapTab(fresh);
}

export async function fallbackStreamingImageFile(opts: {
  hostId: string;
  target: OpenImageFile;
  imageFallbackTriedRef: MutableRefObject<Set<string>>;
  treeGenRef: MutableRefObject<number>;
  fileRef: MutableRefObject<OpenFile | null>;
  openTabsRef: MutableRefObject<string[]>;
  nextFileRev: () => number;
  dropCachedFile: (path: string) => void;
  putCachedFile: (f: OpenDiskFile) => void;
  setFile: (f: OpenFile | null) => void;
}): Promise<boolean> {
  const { hostId, target, imageFallbackTriedRef, treeGenRef, fileRef, openTabsRef, nextFileRev, dropCachedFile, putCachedFile, setFile } = opts;
  if (!isStreamingImageSrc(target.image)) return false;
  const diskPath = stripDiffTabPrefix(target.path);
  const mime = IMAGE_MIME[extOf(diskPath)];
  if (!mime) return false;
  const attemptKey = `${hostId}\n${target.path}#${target.rev}`;
  if (imageFallbackTriedRef.current.has(attemptKey)) return false;
  imageFallbackTriedRef.current.add(attemptKey);
  const gen = treeGenRef.current;
  try {
    const r = await rpc<{ path: string; size: number; modified: number; base64: string }>(hostId, 'fs.read', {
      path: diskPath,
      image: true,
    });
    if (
      treeGenRef.current !== gen ||
      fileRef.current?.kind !== 'image' ||
      fileRef.current.path !== target.path ||
      fileRef.current.rev !== target.rev ||
      !openTabsRef.current.includes(target.path)
    ) {
      return false;
    }
    const freshDisk: OpenImageFile = {
      kind: 'image',
      path: diskPath,
      size: r.size,
      modified: r.modified,
      image: `data:${mime};base64,${r.base64}`,
      rev: nextFileRev(),
    };
    dropCachedFile(diskPath);
    putCachedFile(freshDisk);
    const fresh: OpenImageFile = { ...freshDisk, path: target.path };
    fileRef.current = fresh;
    setFile(fresh);
    return true;
  } catch {
    if (treeGenRef.current === gen) {
      dropCachedFile(diskPath);
    }
    return false;
  }
}

export async function downloadDiskFile(hostId: string, path: string) {
  try {
    const r = await rpc<{ base64: string }>(hostId, 'fs.read', { path, raw: true });
    const name = baseName(path);
    if (isTauri) {
      const { invoke } = await import('@tauri-apps/api/core');
      try {
        if (await invoke<boolean>('save_file', { name, data: r.base64 })) toast(tx('saved2', { name }));
        return;
      } catch {
        // No save dialog on mobile, fall back to a browser download
      }
    }
    const a = document.createElement('a');
    a.href = `data:application/octet-stream;base64,${r.base64}`;
    a.download = name;
    document.body.appendChild(a);
    a.click();
    a.remove();
  } catch (e) {
    errorToast(e);
  }
}

export async function uploadDroppedFiles(opts: {
  hostId: string;
  root: string | null;
  dir: string;
  list: FileList;
  rel: (p: string) => string;
  setUploading: (updater: (n: number) => number) => void;
  expandDir: (dir: string) => void;
  loadDir: (dir: string) => Promise<string | null>;
  loadGit: () => void;
}) {
  const files = [...opts.list];
  if (!files.length) return;
  opts.setUploading((n) => n + files.length);
  let ok = 0;
  for (const f of files) {
    try {
      if (f.size > UPLOAD_MAX) throw new Error(tx('exceeds50mb', { name: f.name }));
      const data = toB64(await f.arrayBuffer());
      const path = join(opts.dir, f.name);
      try {
        await rpc(opts.hostId, 'fs.upload', { path, data });
      } catch (e) {
        if (!isAlreadyExists(e)) throw e;
        const yes = await askConfirm({
          title: tx('overwrite', { name: f.name }),
          message: tx('alreadyHasAFileWith', { dir: opts.dir }),
          okText: tx('overwrite2'),
          danger: true,
        });
        if (!yes) continue;
        await rpc(opts.hostId, 'fs.upload', { path, data, overwrite: true });
      }
      ok++;
    } catch (e) {
      errorToast(e);
    } finally {
      opts.setUploading((n) => n - 1);
    }
  }
  if (opts.dir !== opts.root) opts.expandDir(opts.dir);
  await opts.loadDir(opts.dir);
  opts.loadGit();
  if (ok) toast(tx('uploadedFilesTo', { ok, v: opts.rel(opts.dir) }));
}

export async function saveUntitledDiskFile(opts: {
  hostId: string;
  root: string | null;
  f: OpenUntitledFile;
  untitled: Map<string, string>;
  openTabsRef: MutableRefObject<string[]>;
  fileRef: MutableRefObject<OpenFile | null>;
  rel: (p: string) => string;
  readFile: (path: string, quiet?: boolean, force?: boolean) => Promise<OpenFile | null>;
  flushActiveEditor: () => string | undefined;
  commitTabs: (next: string[] | ((prev: string[]) => string[])) => string[];
  nextFileRev: () => number;
  setFile: (updater: OpenFile | null | ((cur: OpenFile | null) => OpenFile | null)) => void;
  setSaveState: (state: SaveState) => void;
  refreshTree: () => void;
}) {
  const { hostId, root, f, untitled, openTabsRef, fileRef } = opts;
  if (!root) return;
  const label = untitledLabel(f.path, f.draft).replace(/[\\/:*?"<>|]+/g, ' ').trim() || f.path.slice(UNTITLED.length);
  const name = (
    await askText({
      title: tx('saveAs'),
      label: tx('pathRelativeToOrAbsolute', { v: root }),
      value: /\.[^.\s]+$/.test(label) ? label : `${label}.txt`,
      okText: tx('save'),
    })
  )?.trim();
  if (!name) return;
  const path = isAbsPath(name) ? name : join(root, name.split(/[\\/]/).join(sepOf(root)));
  const write = (overwrite: boolean) =>
    rpc<{ path?: string; size?: number; modified?: number }>(hostId, 'fs.write', {
      path,
      content: f.draft,
      createOnly: !overwrite,
    });
  opts.setSaveState('saving');
  try {
    const dir = parentOf(path);
    if (norm(dir) !== norm(root)) await rpc(hostId, 'fs.mkdir', { path: dir }).catch(() => {});
    let wr: { path?: string; size?: number; modified?: number } | undefined;
    try {
      wr = await write(false);
    } catch (e) {
      if (!isAlreadyExists(e)) throw e;
      const ok = await askConfirm({
        title: tx('overwrite', { name: baseName(path) }),
        message: tx('alreadyHasAFileWith', { dir: opts.rel(dir) }),
        okText: tx('overwrite2'),
        danger: true,
      });
      if (!ok) {
        if (openTabsRef.current.includes(f.path) && fileRef.current?.path === f.path && fileRef.current.rev === f.rev) {
          opts.setSaveState(null);
        }
        return;
      }
      wr = await write(true);
    }
    const writtenPath = unverbatim(wr?.path || path);
    const nf = await opts.readFile(writtenPath, false, true);
    const stillOpen = openTabsRef.current.includes(f.path);
    const sameOpen = stillOpen && fileRef.current?.path === f.path && fileRef.current.rev === f.rev;
    const flushedDraft = sameOpen ? opts.flushActiveEditor() : undefined;
    const latestDraft = sameOpen
      ? flushedDraft ?? (fileRef.current && hasTextBuffer(fileRef.current) ? fileRef.current.draft : f.draft)
      : undefined;
    const finalPath = nf ? unverbatim(nf.path) : writtenPath;
    untitled.delete(f.path);
    if (stillOpen) {
      opts.commitTabs((t) => replaceTabPath(t, f.path, finalPath));
    }
    const savedFile: OpenFile = nf
      ? nf.path === finalPath
        ? nf
        : ({ ...nf, path: finalPath } as OpenFile)
      : {
          kind: 'text',
          path: finalPath,
          content: f.draft,
          draft: f.draft,
          truncated: false,
          size: typeof wr?.size === 'number' ? wr.size : new TextEncoder().encode(f.draft).length,
          modified: typeof wr?.modified === 'number' ? wr.modified : 0,
          rev: opts.nextFileRev(),
        };
    const curNow = fileRef.current;
    const isActiveAndOpen =
      stillOpen && openTabsRef.current.includes(finalPath) && curNow?.path === f.path && curNow.rev === f.rev;
    if (isActiveAndOpen) {
      const preservedDraft = hasTextBuffer(curNow)
        ? latestDraft !== undefined && latestDraft !== f.draft
          ? latestDraft
          : curNow.draft
        : undefined;
      const nextF =
        preservedDraft !== undefined && preservedDraft !== f.draft && hasTextBuffer(savedFile)
          ? { ...savedFile, draft: preservedDraft }
          : savedFile;
      fileRef.current = nextF;
      opts.setFile((cur) => {
        if (!cur || cur.path !== f.path || cur.rev !== f.rev) return cur;
        const curDraft = hasTextBuffer(cur) ? cur.draft : f.draft;
        const d = curDraft !== f.draft ? curDraft : preservedDraft;
        return d !== undefined && d !== f.draft && hasTextBuffer(savedFile) ? { ...savedFile, draft: d } : savedFile;
      });
      opts.setSaveState(null);
    }
    opts.refreshTree();
    toast(tx('saved', { v: baseName(finalPath) }));
  } catch (e) {
    if (openTabsRef.current.includes(f.path) && fileRef.current?.path === f.path && fileRef.current.rev === f.rev) {
      opts.setSaveState(null);
    }
    errorToast(e);
  }
}

export function handleTreeKeyboardEvent(
  e: ReactKeyboardEvent,
  opts: {
    lastRowRef: MutableRefObject<{ path: string; isDir: boolean } | null>;
    treeBoxRef: RefObject<HTMLDivElement | null>;
    view: 'all' | 'changes' | 'search';
    q: string;
    rows: TreeRow[];
    sRows: TreeRow[];
    cRows: TreeRow[];
    focusKey: string | null;
    activePath: string | undefined;
    setFocusKey: (k: string | null) => void;
    onCopyRef: (path: string, isDir: boolean) => void;
    onToggle: (path: string) => void;
    onToggleCollapsed: (r: TreeRow) => void;
    onOpenFile: (path: string, diff?: boolean) => void;
    onRename: (path: string) => void;
    onRemove: (path: string, isDir: boolean) => void;
  },
) {
  const moveFocus = (r: TreeRow | undefined) => {
    if (!r) return;
    opts.setFocusKey(r.key);
    opts.lastRowRef.current = { path: r.path, isDir: r.isDir };
    requestAnimationFrame(() =>
      opts.treeBoxRef.current?.querySelector(`[data-key="${CSS.escape(r.key)}"]`)?.scrollIntoView({ block: 'nearest' }),
    );
  };

  if (isPrimaryMod(e, IS_MAC) && e.key.toLowerCase() === 'c' && opts.lastRowRef.current && !window.getSelection()?.toString()) {
    e.preventDefault();
    opts.onCopyRef(opts.lastRowRef.current.path, opts.lastRowRef.current.isDir);
    return;
  }
  const list = opts.view === 'all' && opts.q ? opts.sRows : opts.view === 'changes' ? opts.cRows : opts.view === 'all' ? opts.rows : [];
  if (
    IS_MAC &&
    e.target === e.currentTarget &&
    isPrimaryMod(e, true) &&
    !e.altKey &&
    !e.shiftKey &&
    e.key === 'Backspace' &&
    list.length > 0
  ) {
    let idx = list.findIndex((r) => r.key === opts.focusKey);
    if (idx < 0) idx = Math.max(0, list.findIndex((r) => r.path === opts.activePath));
    const row = list[idx];
    if (row && !opts.q && opts.view === 'all') {
      e.preventDefault();
      opts.setFocusKey(row.key);
      opts.onRemove(row.path, row.isDir);
    }
    return;
  }
  if (e.target !== e.currentTarget || e.ctrlKey || e.metaKey || e.altKey) return;
  if (!list.length) return;
  let i = list.findIndex((r) => r.key === opts.focusKey);
  if (i < 0) i = Math.max(0, list.findIndex((r) => r.path === opts.activePath));
  const r = list[i];
  const flip = (x: TreeRow) => (opts.view === 'all' && !opts.q ? opts.onToggle(x.path) : opts.onToggleCollapsed(x));
  const page = Math.max(1, Math.floor((opts.treeBoxRef.current?.clientHeight ?? 300) / 28) - 1);
  const go: Record<string, () => void> = {
    ArrowDown: () => moveFocus(list[opts.focusKey == null ? i : Math.min(list.length - 1, i + 1)]),
    ArrowUp: () => moveFocus(list[Math.max(0, i - 1)]),
    PageDown: () => moveFocus(list[Math.min(list.length - 1, i + page)]),
    PageUp: () => moveFocus(list[Math.max(0, i - page)]),
    Home: () => moveFocus(list[0]),
    End: () => moveFocus(list[list.length - 1]),
    ArrowRight: () => (r.isDir ? (r.expanded ? list[i + 1]?.depth > r.depth && moveFocus(list[i + 1]) : flip(r)) : undefined),
    ArrowLeft: () => {
      if (r.isDir && r.expanded) return flip(r);
      for (let j = i - 1; j >= 0; j--) if (list[j].depth < r.depth) return moveFocus(list[j]);
    },
    Enter: () => (r.isDir ? flip(r) : opts.onOpenFile(r.path, opts.view === 'changes')),
    ' ': () => (r.isDir ? flip(r) : opts.onOpenFile(r.path, opts.view === 'changes')),
    F2: () => !opts.q && opts.view === 'all' && opts.onRename(r.path),
    Delete: () => !opts.q && opts.view === 'all' && opts.onRemove(r.path, r.isDir),
  };
  const f = go[e.key];
  if (!f) return;
  e.preventDefault();
  opts.setFocusKey(r.key);
  f();
}
