import { useCallback, useRef, useState, type MutableRefObject, type RefObject } from 'react';
import { getT } from '../../../i18n';
import {
  notesCall,
  pickLocalFolder,
  refreshNotesBootstrap,
  type AssetStreamInfo,
  type BacklinkHit,
  type NoteDetail,
  type NoteHistoryEntry,
  type NoteMeta,
  type NotesListResult,
  type OutgoingUnlinkedHit,
  type VaultConfig,
} from '../../../notes';
import { errorToast, toast } from '../../../store';
import { askConfirm, askText } from '../../Overlay';
import type { NoteDocumentPaneHandle } from '../NoteDocumentPane';
import { listDraftsForVault, updateDraft } from '../noteDrafts';
import {
  formatWikilinkForTerm,
  parseWikilinkTarget,
  replacePlainTermInLine,
  resolveNoteMetaByTarget,
} from '../noteLinks';
import { computeMovedNotePath, type NotesNavMode, type NoteTreeFolder } from '../noteNav';
import {
  isTrashNotePath,
  makePdfTabPath,
  pruneClosedTabsOnDelete,
  pruneHistoryOnDelete,
  prunePersistedVaultTrash,
  pruneTabsOnDelete,
  type NoteHistoryStack,
  type NotePaneId,
  type NoteTab,
} from '../noteWorkspace';
import { parsePdfFragment } from '../pdf/pdfFragment';
import { writeWorkspaceState, type ScopeFilter } from './workspaceState';

const t = getT('notes');

export function useNoteActions(opts: {
  src: string;
  vaultId: string;
  activeVault: VaultConfig | undefined;
  scope: ScopeFilter;
  tabs: NoteTab[];
  primaryPath: string | null;
  secondaryPath: string | null;
  primaryDetail: NoteDetail | null;
  secondaryDetail: NoteDetail | null;
  activeDetail: NoteDetail | null;
  vaultAllNotes: NoteMeta[];
  vaultIndex: { notes: NoteMeta[]; src: string; vaultId: string; gen: number } | null;
  trashCount: number;
  srcRef: MutableRefObject<string>;
  vaultIdRef: MutableRefObject<string>;
  tabsRef: MutableRefObject<NoteTab[]>;
  primaryPathRef: MutableRefObject<string | null>;
  secondaryPathRef: MutableRefObject<string | null>;
  suppressAutoSelectRef: MutableRefObject<boolean>;
  primaryPaneRef: RefObject<NoteDocumentPaneHandle | null>;
  secondaryPaneRef: RefObject<NoteDocumentPaneHandle | null>;
  loadList: (refresh?: boolean) => Promise<void>;
  registerLocalNote: (meta: NoteMeta) => void;
  openNote: (
    path: string,
    openOpts?: {
      newTab?: boolean;
      pane?: NotePaneId;
      skipHistory?: boolean;
      inSplit?: boolean;
      jumpLine?: number;
      jumpHeading?: string;
      jumpBlockId?: string;
      pdfFragment?: string;
    },
  ) => void;
  expandFolderPath: (folderPath: string) => void;
  propagatePathRename: (fromPath: string, toPath: string, isFolder: boolean, nextMeta?: NoteMeta) => void;
  hydrateVaultState: (nextVid: string, explicitPath?: string) => void;
  setScope: (s: ScopeFilter) => void;
  setNavMode: (m: NotesNavMode) => void;
  setTabs: (t: NoteTab[]) => void;
  setClosedTabs: (updater: (prev: string[]) => string[]) => void;
  setPrimaryPath: (p: string | null) => void;
  setSecondaryPath: (p: string | null) => void;
  setSplitOpen: (v: boolean) => void;
  setActivePane: (p: NotePaneId) => void;
  setMobileDetailOpen: (v: boolean) => void;
  setPrimaryHistory: (updater: (prev: NoteHistoryStack) => NoteHistoryStack) => void;
  setSecondaryHistory: (updater: (prev: NoteHistoryStack) => NoteHistoryStack) => void;
}) {
  const [historyOpen, setHistoryOpen] = useState(false);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [historyEntries, setHistoryEntries] = useState<NoteHistoryEntry[]>([]);
  const [restoringId, setRestoringId] = useState<string | null>(null);
  const [emptyingTrashKeys, setEmptyingTrashKeys] = useState<string[]>([]);
  const emptyingTrashKeysRef = useRef<Set<string>>(new Set());
  const loadListRef = useRef(opts.loadList);
  loadListRef.current = opts.loadList;

  const activeVaultKey = `${opts.src}::${opts.vaultId}`;
  const emptyingTrash = emptyingTrashKeys.includes(activeVaultKey);

  const handleCreateFolder = async (parentFolder = ''): Promise<string | null> => {
    const raw = (
      await askText({
        title: parentFolder ? t('newSubfolderTitle', { folder: parentFolder }) : t('newFolder'),
        placeholder: t('newFolderPrompt'),
      })
    )?.trim();
    if (!raw) return null;
    const cleanChild = raw.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
    if (!cleanChild) return null;
    const targetPath = parentFolder ? `${parentFolder}/${cleanChild}` : cleanChild;
    try {
      const res = await notesCall<{ folder: string; created: boolean }>(
        'notes.folder.create',
        { vaultId: opts.vaultId, path: targetPath },
        opts.src,
      );
      opts.expandFolderPath(res.folder);
      if (opts.scope.kind === 'trash') opts.setScope({ kind: 'all' });
      opts.setNavMode('tree');
      await opts.loadList(false);
      toast(t('folderCreated', { folder: res.folder }));
      return res.folder;
    } catch (e) {
      errorToast(e);
      return null;
    }
  };

  const handleRenameFolder = async (folder: NoteTreeFolder) => {
    const next = (
      await askText({
        title: t('renameFolder'),
        value: folder.path,
        placeholder: t('renameFolderPrompt'),
      })
    )?.trim();
    if (!next || next === folder.path) return;
    await opts.primaryPaneRef.current?.flushPendingSaveAsync();
    await opts.secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ fromFolder: string; toFolder: string; movedNotes: number; updatedLinks: number }>(
        'notes.folder.rename',
        { vaultId: opts.vaultId, fromPath: folder.path, toPath: next, updateLinks: true },
        opts.src,
      );
      opts.propagatePathRename(res.fromFolder, res.toFolder, true);
      opts.expandFolderPath(res.toFolder);
      if (opts.scope.kind === 'folder' && opts.scope.folder === res.fromFolder) {
        opts.setScope({ kind: 'folder', folder: res.toFolder });
      }
      await opts.loadList(false);
      toast(
        res.updatedLinks > 0
          ? t('folderRenamedWithLinks', { folder: res.toFolder, count: res.updatedLinks })
          : t('folderRenamed', { folder: res.toFolder }),
      );
    } catch (e) {
      errorToast(e);
    }
  };

  const handleDeleteFolder = async (folder: NoteTreeFolder) => {
    if (!(await askConfirm({ title: t('deleteFolderConfirm', { folder: folder.path }), danger: true }))) return;
    await opts.primaryPaneRef.current?.flushPendingSaveAsync();
    await opts.secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      await notesCall('notes.folder.delete', { vaultId: opts.vaultId, path: folder.path, permanent: false }, opts.src);
      const pruned = pruneTabsOnDelete(opts.tabs, opts.primaryPath, folder.path, true);
      if (!pruned.activePath) {
        opts.suppressAutoSelectRef.current = true;
        opts.setMobileDetailOpen(false);
      }
      opts.setTabs(pruned.tabs);
      opts.setPrimaryPath(pruned.activePath);
      if (opts.secondaryPath && opts.secondaryPath.startsWith(`${folder.path}/`)) {
        opts.setSecondaryPath(null);
        opts.setSplitOpen(false);
        opts.setActivePane('primary');
      }
      if (opts.scope.kind === 'folder' && (opts.scope.folder === folder.path || opts.scope.folder.startsWith(`${folder.path}/`))) {
        opts.setScope({ kind: 'all' });
      }
      for (const d of listDraftsForVault(opts.src, opts.vaultId)) {
        if (d.folder === folder.path || d.folder.startsWith(`${folder.path}/`)) {
          updateDraft(d.id, (cur) => ({ ...cur, folder: '' }));
        }
      }
      await opts.loadList(false);
      toast(t('folderDeleted', { folder: folder.path }));
    } catch (e) {
      errorToast(e);
    }
  };

  const handleMoveNote = async (fromPath: string, targetFolder: string) => {
    const toPath = computeMovedNotePath(fromPath, targetFolder);
    if (!toPath) return;
    await opts.primaryPaneRef.current?.flushPendingSaveAsync();
    await opts.secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        { vaultId: opts.vaultId, fromPath, toPath, updateLinks: true },
        opts.src,
      );
      opts.propagatePathRename(fromPath, res.note.meta.path, false, res.note.meta);
      if (targetFolder) opts.expandFolderPath(targetFolder);
      const destLabel = targetFolder || t('vaultRoot');
      toast(
        res.updatedLinks > 0
          ? t('movedNoteWithLinks', { folder: destLabel, count: res.updatedLinks })
          : t('movedNote', { folder: destLabel }),
      );
    } catch (e) {
      errorToast(e);
    }
  };

  const handleRenameNotePrompt = async (meta: NoteMeta) => {
    const next = (await askText({ title: t('renameNote'), value: meta.path, placeholder: t('renamePrompt') }))?.trim();
    if (!next || next === meta.path) return;
    await opts.primaryPaneRef.current?.flushPendingSaveAsync();
    await opts.secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        { vaultId: meta.vaultId, fromPath: meta.path, toPath: next, updateLinks: true },
        opts.src,
      );
      opts.propagatePathRename(meta.path, res.note.meta.path, false, res.note.meta);
      toast(t('renamedNote', { count: res.updatedLinks }));
    } catch (e) {
      errorToast(e);
    }
  };

  const handleDuplicateNote = async (meta: NoteMeta) => {
    await opts.primaryPaneRef.current?.flushPendingSaveAsync();
    await opts.secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ note: NoteDetail }>('notes.duplicate', { vaultId: meta.vaultId, path: meta.path }, opts.src);
      opts.registerLocalNote(res.note.meta);
      toast(t('duplicatedNote', { title: res.note.meta.title }));
      opts.openNote(res.note.meta.path, { newTab: true, pane: 'primary' });
    } catch (e) {
      errorToast(e);
    }
  };

  const handleDelete = async (meta: NoteMeta, permanent = false) => {
    if (permanent && !(await askConfirm({ title: t('deletePermanentConfirm', { title: meta.title }), danger: true }))) {
      return;
    }
    opts.primaryPaneRef.current?.cancelPendingSave(meta.path);
    opts.secondaryPaneRef.current?.cancelPendingSave(meta.path);
    try {
      const res = await notesCall<{ undoId?: string }>(
        'notes.delete',
        { vaultId: meta.vaultId, path: meta.path, permanent },
        opts.src,
      );
      const pruned = pruneTabsOnDelete(opts.tabs, opts.primaryPath, meta.path, false);
      if (!pruned.activePath) opts.suppressAutoSelectRef.current = true;
      opts.setTabs(pruned.tabs);
      opts.setPrimaryPath(pruned.activePath);
      if (opts.secondaryPath === meta.path) {
        opts.setSecondaryPath(null);
        opts.setSplitOpen(false);
        opts.setActivePane('primary');
      }
      if (!pruned.activePath) opts.setMobileDetailOpen(false);
      if (!permanent && res.undoId) {
        const uid = res.undoId;
        toast(t('movedToTrash', { title: meta.title }), 'info', {
          label: t('undo'),
          run: () => {
            void notesCall('notes.undo', { undoId: uid }, opts.src).then(() => toast(t('undone')), errorToast);
          },
        });
      }
    } catch (e) {
      errorToast(e);
    }
  };

  const handleRestore = async (meta: NoteMeta) => {
    try {
      await notesCall('notes.restore', { vaultId: opts.vaultId, path: meta.path }, opts.src);
      toast(t('restoredNote', { title: meta.title }));
    } catch (e) {
      errorToast(e);
    }
  };

  const handleEmptyTrash = async () => {
    const targetVaultId = opts.vaultId;
    const targetSrc = opts.src;
    const targetVaultKey = `${targetSrc}::${targetVaultId}`;
    if (emptyingTrashKeysRef.current.has(targetVaultKey) || opts.trashCount <= 0) return;
    const vaultName = opts.activeVault?.name ?? t('defaultVault');
    const ok = await askConfirm({
      title: t('emptyTrashConfirmTitle'),
      message: t('emptyTrashConfirmMessage', { vault: vaultName, count: opts.trashCount }),
      okText: t('emptyTrash'),
      danger: true,
    });
    if (!ok || emptyingTrashKeysRef.current.has(targetVaultKey)) return;
    emptyingTrashKeysRef.current.add(targetVaultKey);
    setEmptyingTrashKeys(Array.from(emptyingTrashKeysRef.current));
    try {
      opts.primaryPaneRef.current?.discardPendingSave(isTrashNotePath, { vaultId: targetVaultId, src: targetSrc });
      opts.secondaryPaneRef.current?.discardPendingSave(isTrashNotePath, { vaultId: targetVaultId, src: targetSrc });
      const res = await notesCall<{ emptied: boolean; deletedNotes: number }>(
        'notes.trash.empty',
        { vaultId: targetVaultId },
        targetSrc,
      );
      const stillOnTargetVault = opts.srcRef.current === targetSrc && opts.vaultIdRef.current === targetVaultId;
      if (stillOnTargetVault) {
        const pruned = pruneTabsOnDelete(opts.tabsRef.current, opts.primaryPathRef.current, '.trash', true);
        if (!pruned.activePath) {
          opts.suppressAutoSelectRef.current = true;
          opts.setMobileDetailOpen(false);
        }
        opts.setTabs(pruned.tabs);
        opts.setPrimaryPath(pruned.activePath);
        if (isTrashNotePath(opts.secondaryPathRef.current)) {
          opts.setSecondaryPath(null);
          opts.setSplitOpen(false);
          opts.setActivePane('primary');
        }
        opts.setClosedTabs((prev) => pruneClosedTabsOnDelete(prev, '.trash', true));
        opts.setPrimaryHistory((prev) => pruneHistoryOnDelete(prev, '.trash', true));
        opts.setSecondaryHistory((prev) => pruneHistoryOnDelete(prev, '.trash', true));
        await loadListRef.current(false);
      } else {
        writeWorkspaceState((cur) => prunePersistedVaultTrash(cur, targetVaultKey));
      }
      toast(t('trashEmptied', { count: res.deletedNotes }));
    } catch (e) {
      errorToast(e);
    } finally {
      emptyingTrashKeysRef.current.delete(targetVaultKey);
      setEmptyingTrashKeys(Array.from(emptyingTrashKeysRef.current));
    }
  };

  const handleOpenDaily = async () => {
    try {
      const res = await notesCall<{ note: NoteDetail }>('notes.daily', { vaultId: opts.vaultId }, opts.src);
      opts.registerLocalNote(res.note.meta);
      opts.setScope({ kind: 'all' });
      opts.openNote(res.note.meta.path, { newTab: true, pane: 'primary' });
    } catch (e) {
      errorToast(e);
    }
  };

  const handleOpenWikilink = async (target: string, linkOpts?: { newTab?: boolean }, pane?: NotePaneId) => {
    const parsed = parseWikilinkTarget(target);
    const targetPaneRef = pane === 'secondary' ? opts.secondaryPaneRef : opts.primaryPaneRef;

    // Same-page anchor (`[[#Heading]]` or `[[#^block-id]]`)
    if (!parsed.pageTarget) {
      if (parsed.heading || parsed.blockId) {
        targetPaneRef.current?.jumpTo({ heading: parsed.heading, blockId: parsed.blockId });
      }
      return;
    }

    const paneDetail =
      pane === 'secondary' ? opts.secondaryDetail : pane === 'primary' ? opts.primaryDetail : opts.activeDetail;

    // PDF wikilink (`[[papers/arch.pdf#page=3&selection=...]]`): open directly in isolated PDF.js tab
    if (/\.pdf$/i.test(parsed.pageTarget)) {
      const hashIdx = target.indexOf('#');
      const rawFrag = hashIdx >= 0 ? target.slice(hashIdx + 1).trim() : '';
      const parsedPdf = parsePdfFragment(rawFrag);
      let canonicalRel = parsed.pageTarget.replace(/\\/g, '/').replace(/^\/+/, '');
      try {
        const info = await notesCall<AssetStreamInfo>(
          'notes.assetStream',
          {
            vaultId: opts.vaultId,
            relPath: parsed.pageTarget,
            notePath: paneDetail?.meta.path,
            httpStream: false,
          },
          opts.src,
        );
        if (info?.relPath) canonicalRel = info.relPath;
      } catch {
        // Fall back to normalized target path; PdfSandboxView will surface error if missing
      }
      opts.openNote(makePdfTabPath(canonicalRel), {
        newTab: true,
        pane,
        jumpLine: parsedPdf.page,
        pdfFragment: rawFrag || undefined,
      });
      return;
    }

    let pool = opts.vaultAllNotes;
    let hit = resolveNoteMetaByTarget(parsed.pageTarget, pool, paneDetail?.outlinks);
    if (!hit && (!opts.vaultIndex || opts.vaultIndex.src !== opts.src || opts.vaultIndex.vaultId !== opts.vaultId)) {
      try {
        const fresh = await notesCall<NotesListResult>('notes.list', { vaultId: opts.vaultId, sort: 'updated' }, opts.src);
        pool = fresh.notes;
        hit = resolveNoteMetaByTarget(parsed.pageTarget, pool, paneDetail?.outlinks);
      } catch {
        // Proceed to creation only if lookup failed
      }
    }
    if (hit) {
      opts.openNote(hit.path, {
        newTab: linkOpts?.newTab,
        pane,
        jumpHeading: parsed.heading,
        jumpBlockId: parsed.blockId,
      });
      return;
    }

    // Fallback to backend-resolved outlink path even if list index is momentarily stale
    const resolvedOutlink = paneDetail?.outlinks.find((o) => {
      if (!o.resolvedPath) return false;
      const ot = parseWikilinkTarget(o.target).pageTarget.toLowerCase();
      const pt = parsed.pageTarget.toLowerCase();
      return ot === pt || ot.replace(/\.md$/i, '') === pt.replace(/\.md$/i, '');
    });
    if (resolvedOutlink?.resolvedPath) {
      opts.openNote(resolvedOutlink.resolvedPath, {
        newTab: linkOpts?.newTab,
        pane,
        jumpHeading: parsed.heading,
        jumpBlockId: parsed.blockId,
      });
      return;
    }

    try {
      const normalized = parsed.pageTarget.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '').replace(/\.md$/i, '');
      const slashIdx = normalized.lastIndexOf('/');
      const folder = slashIdx > 0 ? normalized.slice(0, slashIdx) : undefined;
      const title = slashIdx >= 0 ? normalized.slice(slashIdx + 1).trim() : normalized;
      if (!title) return;
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId: opts.vaultId, ...(folder ? { folder } : {}), title, openIfExists: true },
        opts.src,
      );
      opts.registerLocalNote(res.note.meta);
      opts.openNote(res.note.meta.path, {
        newTab: linkOpts?.newTab,
        pane,
        jumpHeading: parsed.heading,
        jumpBlockId: parsed.blockId,
      });
    } catch (e) {
      errorToast(e);
    }
  };

  const handleLinkUnlinkedMention = async (hit: BacklinkHit) => {
    if (!opts.activeDetail) return;
    if (!/\.md$/i.test(hit.sourcePath)) return;
    const title = opts.activeDetail.meta.title;
    const term = hit.matchedTerm?.trim() || title;
    const replacement = formatWikilinkForTerm(title, term);
    try {
      await Promise.all([
        opts.primaryPaneRef.current?.flushPendingSaveAsync(),
        opts.secondaryPaneRef.current?.flushPendingSaveAsync(),
      ]);
      const srcNote = await notesCall<NoteDetail>(
        'notes.get',
        { vaultId: opts.vaultId, path: hit.sourcePath, includeUnlinkedMentions: false },
        opts.src,
      );
      const lines = srcNote.raw.split('\n');
      const idx = Math.max(0, Math.min(lines.length - 1, hit.line - 1));
      const replaced = replacePlainTermInLine(lines[idx], term, replacement);
      if (replaced === null) {
        toast(t('noUnlinkedMentions'));
        return;
      }
      lines[idx] = replaced;
      await notesCall(
        'notes.save',
        { vaultId: opts.vaultId, path: hit.sourcePath, raw: lines.join('\n'), expectedEtag: srcNote.meta.etag },
        opts.src,
      );
      toast(t('linkedMentionDone', { title: hit.sourceTitle }));
      opts.primaryPaneRef.current?.reload(false);
      opts.secondaryPaneRef.current?.reload(false);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleLinkOutgoingMention = async (hit: OutgoingUnlinkedHit) => {
    const cur = opts.activeDetail;
    if (!cur) return;
    const term = hit.matchedTerm.trim() || hit.targetTitle;
    const replacement = formatWikilinkForTerm(hit.targetTitle, term);
    try {
      await Promise.all([
        opts.primaryPaneRef.current?.flushPendingSaveAsync(),
        opts.secondaryPaneRef.current?.flushPendingSaveAsync(),
      ]);
      const latest = await notesCall<NoteDetail>(
        'notes.get',
        { vaultId: cur.meta.vaultId, path: cur.meta.path, includeUnlinkedMentions: false },
        opts.src,
      );
      const lines = latest.raw.split('\n');
      const idx = Math.max(0, Math.min(lines.length - 1, hit.line - 1));
      const replaced = replacePlainTermInLine(lines[idx], term, replacement);
      if (replaced === null) {
        toast(t('noOutgoingUnlinkedMentions'));
        return;
      }
      lines[idx] = replaced;
      await notesCall(
        'notes.save',
        { vaultId: latest.meta.vaultId, path: latest.meta.path, raw: lines.join('\n'), expectedEtag: latest.meta.etag },
        opts.src,
      );
      toast(t('linkedOutgoingMentionDone', { title: hit.targetTitle }));
      opts.primaryPaneRef.current?.reload(false);
      opts.secondaryPaneRef.current?.reload(false);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleMountVault = async () => {
    let dir = !opts.src ? await pickLocalFolder() : null;
    if (!dir) dir = await askText({ title: t('mountVault'), placeholder: t('mountVaultPrompt') });
    if (!dir?.trim()) return;
    const name = await askText({ title: t('mountVaultName'), placeholder: dir.split(/[/\\]/).filter(Boolean).pop() ?? 'Vault' });
    if (name === null) return;
    try {
      const v = await notesCall<{ id: string; name: string }>('notes.vaults.add', { rootPath: dir.trim(), name: name.trim() }, opts.src);
      await notesCall('notes.settings.set', { activeVaultId: v.id }, opts.src).catch(() => {});
      await refreshNotesBootstrap(opts.src || undefined);
      toast(t('vaultMounted', { name: v.name }));
      opts.hydrateVaultState(v.id);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleUnmountVault = async (v: { id: string; name: string }) => {
    if (!(await askConfirm({ title: t('unmountConfirm', { name: v.name }), danger: true }))) return;
    try {
      await notesCall('notes.vaults.remove', { vaultId: v.id }, opts.src);
      toast(t('vaultUnmounted', { name: v.name }));
      opts.hydrateVaultState('default');
      void refreshNotesBootstrap(opts.src || undefined);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleExtractSelection = async (selectedText: string, replaceWith: (rep: string) => void, baseFolder?: string) => {
    const firstLine = selectedText.split('\n')[0].replace(/^#+\s*/, '').trim().slice(0, 48);
    const title = (await askText({ title: t('extractToNote'), value: firstLine || 'Extracted Note' }))?.trim();
    if (!title) return;
    try {
      const folder = baseFolder ?? opts.activeDetail?.meta.folder ?? '';
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId: opts.vaultId, folder, title, body: `${selectedText}\n` },
        opts.src,
      );
      opts.registerLocalNote(res.note.meta);
      replaceWith(`[[${res.note.meta.title}]]`);
      toast(t('extractedNote', { title: res.note.meta.title }));
    } catch (e) {
      errorToast(e);
    }
  };

  const openHistoryModal = async (target: NoteDetail) => {
    await opts.primaryPaneRef.current?.flushPendingSaveAsync();
    await opts.secondaryPaneRef.current?.flushPendingSaveAsync();
    setHistoryOpen(true);
    setHistoryLoading(true);
    try {
      const res = await notesCall<{ entries: NoteHistoryEntry[] }>(
        'notes.history.list',
        { vaultId: target.meta.vaultId, path: target.meta.path, limit: 30 },
        opts.src,
      );
      setHistoryEntries(res.entries ?? []);
    } catch (e) {
      setHistoryEntries([]);
      errorToast(e);
    } finally {
      setHistoryLoading(false);
    }
  };

  const handleRestoreSnapshot = useCallback(
    async (undoId: string) => {
      if (!opts.activeDetail || restoringId) return;
      setRestoringId(undoId);
      try {
        await notesCall<{ note: NoteDetail; undoId: string }>('notes.history.restore', { undoId }, opts.src);
        setHistoryOpen(false);
        opts.primaryPaneRef.current?.reload(true);
        opts.secondaryPaneRef.current?.reload(true);
        toast(t('historyRestored'));
      } catch (e) {
        errorToast(e);
      } finally {
        setRestoringId(null);
      }
    },
    [opts.activeDetail, opts.src, opts.primaryPaneRef, opts.secondaryPaneRef, restoringId],
  );

  return {
    historyOpen,
    setHistoryOpen,
    historyLoading,
    historyEntries,
    restoringId,
    emptyingTrash,
    handleCreateFolder,
    handleRenameFolder,
    handleDeleteFolder,
    handleMoveNote,
    handleRenameNotePrompt,
    handleDuplicateNote,
    handleDelete,
    handleRestore,
    handleEmptyTrash,
    handleOpenDaily,
    handleOpenWikilink,
    handleLinkUnlinkedMention,
    handleLinkOutgoingMention,
    handleMountVault,
    handleUnmountVault,
    handleExtractSelection,
    openHistoryModal,
    handleRestoreSnapshot,
  };
}
