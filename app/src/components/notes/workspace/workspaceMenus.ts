import type { MouseEvent as ReactMouseEvent } from 'react';
import { writeClipboard } from '../../../clipboard';
import { getT } from '../../../i18n';
import {
  buildNoteDeepLink,
  notesCall,
  setNotesSource,
  type NoteDetail,
  type NoteMeta,
  type NotesListResult,
  type VaultConfig,
} from '../../../notes';
import { toast } from '../../../store';
import { openMenu, type MenuItem } from '../../Overlay';
import { MOD } from '../../Palette';
import { isDraftNotePath } from '../noteDrafts';
import type { NoteTreeFolder } from '../noteNav';
import { BUILTIN_TEMPLATES, type NoteTemplateDef } from '../noteTemplates';
import type { NotePaneId, NoteTab } from '../noteWorkspace';
import type { ScopeFilter } from './workspaceState';

const t = getT('notes');

export function openNewItemMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    onInstantCreate: () => void;
    onCreateNotebook: () => void;
    onCreateHtml: () => void;
    onCreateCanvas?: () => void;
    onCreateFolder?: () => void;
    anchorBottom?: boolean;
  },
) {
  const pos = opts.anchorBottom
    ? (() => {
        const r = e.currentTarget.getBoundingClientRect();
        return { clientX: r.left, clientY: r.bottom + 4, preventDefault: () => e.preventDefault() };
      })()
    : e;
  openMenu(pos, [
    { label: t('newMarkdownNote'), icon: 'note', run: opts.onInstantCreate },
    { label: t('newNotebook'), icon: 'code', run: opts.onCreateNotebook },
    { label: t('newHtml'), icon: 'globe', run: opts.onCreateHtml },
    ...(opts.onCreateCanvas ? [{ label: t('newCanvas'), icon: 'layers', run: opts.onCreateCanvas }] : []),
    ...(opts.onCreateFolder ? ['-' as const, { label: t('newFolder'), icon: 'new-folder', run: opts.onCreateFolder }] : []),
  ]);
}

export function openTemplatesContextMenu(
  e: ReactMouseEvent,
  opts: {
    vaultTemplates: NoteTemplateDef[];
    onCreateFromTemplate: (tpl: NoteTemplateDef) => void;
  },
) {
  const items: (MenuItem | '-')[] = [];
  if (opts.vaultTemplates.length > 0) {
    for (const vt of opts.vaultTemplates) {
      items.push({
        label: vt.customLabel ?? vt.id,
        icon: 'template',
        run: () => opts.onCreateFromTemplate(vt),
      });
    }
    items.push('-');
  }
  const builtinLabel = (id: string) => {
    switch (id) {
      case 'blank':
        return t('tplBlank');
      case 'prd':
        return t('tplPrd');
      case 'daily':
        return t('tplDaily');
      case 'meeting':
        return t('tplMeeting');
      case 'adr':
        return t('tplAdr');
      default:
        return id;
    }
  };
  const builtinDesc = (id: string) => {
    switch (id) {
      case 'blank':
        return t('tplBlankDesc');
      case 'prd':
        return t('tplPrdDesc');
      case 'daily':
        return t('tplDailyDesc');
      case 'meeting':
        return t('tplMeetingDesc');
      case 'adr':
        return t('tplAdrDesc');
      default:
        return undefined;
    }
  };
  for (const bt of BUILTIN_TEMPLATES) {
    items.push({
      label: builtinLabel(bt.id),
      hint: builtinDesc(bt.id),
      icon: bt.icon,
      run: () => opts.onCreateFromTemplate(bt),
    });
  }
  openMenu(e, items);
}

export function openMoveNoteContextMenu(
  pos: { clientX: number; clientY: number },
  n: NoteMeta,
  opts: {
    flatFolders: { path: string; label: string; count: number }[];
    onMoveNote: (fromPath: string, targetFolder: string) => Promise<void>;
    onCreateFolder: (parentFolder: string) => Promise<string | null>;
  },
) {
  const curFolder = n.folder || '';
  const items: (MenuItem | '-')[] = [
    {
      label: t('vaultRoot'),
      icon: 'home',
      active: curFolder === '',
      disabled: curFolder === '',
      run: () => void opts.onMoveNote(n.path, ''),
    },
    ...(opts.flatFolders.length > 0 ? (['-'] as const) : []),
    ...opts.flatFolders.map((f) => ({
      label: f.label,
      icon: 'folder',
      active: curFolder === f.path,
      disabled: curFolder === f.path,
      run: () => void opts.onMoveNote(n.path, f.path),
    })),
    '-',
    {
      label: t('moveToNewFolder'),
      icon: 'new-folder',
      run: () => {
        void (async () => {
          const created = await opts.onCreateFolder('');
          if (created) await opts.onMoveNote(n.path, created);
        })();
      },
    },
  ];
  openMenu(pos, items);
}

export function openNoteItemContextMenu(
  e: ReactMouseEvent,
  n: NoteMeta,
  opts: {
    narrow: boolean;
    vaultId: string;
    src: string;
    flatFolders: { path: string; label: string; count: number }[];
    onOpenNote: (path: string, openOpts?: { newTab?: boolean; pane?: NotePaneId; inSplit?: boolean }) => void;
    onRestore: (meta: NoteMeta) => void;
    onDelete: (meta: NoteMeta, permanent: boolean) => void;
    onRenameNote: (meta: NoteMeta) => void;
    onDuplicateNote: (meta: NoteMeta) => void;
    onMoveNote: (fromPath: string, targetFolder: string) => Promise<void>;
    onCreateFolder: (parentFolder: string) => Promise<string | null>;
    onDispatchNote: (meta: NoteMeta) => void;
    isBookmarked?: boolean;
    onToggleBookmark?: (meta: NoteMeta) => void;
  },
) {
  const pos = { clientX: e.clientX, clientY: e.clientY };
  if (n.inTrash) {
    openMenu(e, [
      { label: t('restoreNote'), icon: 'undo', run: () => opts.onRestore(n) },
      { label: t('deletePermanent'), icon: 'trash', danger: true, run: () => opts.onDelete(n, true) },
    ]);
    return;
  }
  openMenu(e, [
    { label: t('openInNewTab'), icon: 'external', run: () => opts.onOpenNote(n.path, { newTab: true, pane: 'primary' }) },
    ...(!opts.narrow ? [{ label: t('openInSplit'), icon: 'columns', run: () => opts.onOpenNote(n.path, { inSplit: true }) }] : []),
    '-',
    {
      label: n.pinned ? t('unpinNote') : t('pinNote'),
      icon: 'pin',
      run: () =>
        void notesCall(
          'notes.save',
          { vaultId: opts.vaultId, path: n.path, properties: { pinned: n.pinned ? null : true } },
          opts.src,
        ),
    },
    ...(opts.onToggleBookmark
      ? [
          {
            label: opts.isBookmarked ? t('bookmarkRemove') : t('bookmarkAdd'),
            icon: 'star',
            run: () => opts.onToggleBookmark?.(n),
          },
        ]
      : []),
    { label: t('renameNote'), icon: 'edit', run: () => opts.onRenameNote(n) },
    { label: t('duplicateNote'), icon: 'copy', run: () => opts.onDuplicateNote(n) },
    {
      label: t('moveToFolder'),
      icon: 'folder',
      run: () =>
        openMoveNoteContextMenu(pos, n, {
          flatFolders: opts.flatFolders,
          onMoveNote: opts.onMoveNote,
          onCreateFolder: opts.onCreateFolder,
        }),
    },
    {
      label: t('copyWikilink'),
      icon: 'link',
      run: () => void writeClipboard(`[[${n.title}]]`).then(() => toast(t('copiedText'))),
    },
    {
      label: t('copyEmbedLink'),
      icon: 'file',
      run: () => void writeClipboard(`![[${n.title}]]`).then(() => toast(t('copiedText'))),
    },
    {
      label: t('copyNoteUrl'),
      icon: 'globe',
      run: () => void writeClipboard(buildNoteDeepLink(opts.vaultId, n.path)).then(() => toast(t('copiedText'))),
    },
    {
      label: t('copyPath'),
      icon: 'copy',
      run: () => void writeClipboard(n.path).then(() => toast(t('copiedText'))),
    },
    { label: t('dispatchNewSession'), icon: 'send', run: () => opts.onDispatchNote(n) },
    '-',
    { label: t('deleteNote'), icon: 'trash', danger: true, run: () => opts.onDelete(n, false) },
  ]);
}

export function openFolderItemContextMenu(
  e: ReactMouseEvent,
  folder: NoteTreeFolder,
  opts: {
    isExpanded: boolean;
    onInstantCreate: (folderPath: string) => void;
    onCreateNotebook: (folderPath: string) => void;
    onCreateHtml: (folderPath: string) => void;
    onCreateCanvas?: (folderPath: string) => void;
    onCreateFolder: (parentFolder: string) => void;
    onRenameFolder: (folder: NoteTreeFolder) => void;
    onToggleExpanded: (folderPath: string) => void;
    onFilterFolderTimeline: (folderPath: string) => void;
    onDeleteFolder: (folder: NoteTreeFolder) => void;
  },
) {
  openMenu(e, [
    { label: t('newNoteInFolder'), icon: 'plus', run: () => opts.onInstantCreate(folder.path) },
    { label: t('newNotebook'), icon: 'code', run: () => opts.onCreateNotebook(folder.path) },
    { label: t('newHtml'), icon: 'globe', run: () => opts.onCreateHtml(folder.path) },
    ...(opts.onCreateCanvas ? [{ label: t('newCanvas'), icon: 'layers', run: () => opts.onCreateCanvas?.(folder.path) }] : []),
    { label: t('newSubfolder'), icon: 'new-folder', run: () => opts.onCreateFolder(folder.path) },
    '-',
    { label: t('renameFolder'), icon: 'edit', run: () => opts.onRenameFolder(folder) },
    {
      label: t('copyPath'),
      icon: 'copy',
      run: () => void writeClipboard(folder.path).then(() => toast(t('copiedText'))),
    },
    {
      label: opts.isExpanded ? t('collapseFolder') : t('expandFolder'),
      icon: opts.isExpanded ? 'fold-all' : 'unfold-all',
      run: () => opts.onToggleExpanded(folder.path),
    },
    {
      label: t('filterFolderTimeline'),
      icon: 'clock',
      run: () => opts.onFilterFolderTimeline(folder.path),
    },
    '-',
    { label: t('deleteFolder'), icon: 'trash', danger: true, run: () => opts.onDeleteFolder(folder) },
  ]);
}

export function openTabItemContextMenu(
  e: ReactMouseEvent,
  tab: NoteTab,
  opts: {
    narrow: boolean;
    tabsCount: number;
    closedTabsCount: number;
    onTogglePin: (path: string) => void;
    onOpenInSplit: (path: string) => void;
    onCloseTab: (path: string) => void;
    onBulkCloseTabs: (mode: 'others' | 'right', anchorPath: string) => void;
    onReopenClosedTab: () => void;
  },
) {
  openMenu(e, [
    {
      label: tab.pinned ? t('tabUnpin') : t('tabPin'),
      icon: 'pin',
      run: () => opts.onTogglePin(tab.path),
    },
    ...(!opts.narrow
      ? [{ label: t('openInSplit'), icon: 'columns', run: () => opts.onOpenInSplit(tab.path) }]
      : []),
    '-',
    { label: t('tabClose'), icon: 'x', run: () => opts.onCloseTab(tab.path) },
    {
      label: t('tabCloseOthers'),
      icon: 'x',
      disabled: opts.tabsCount <= 1,
      run: () => opts.onBulkCloseTabs('others', tab.path),
    },
    {
      label: t('tabCloseRight'),
      icon: 'x',
      run: () => opts.onBulkCloseTabs('right', tab.path),
    },
    ...(opts.closedTabsCount > 0
      ? ['-' as const, { label: t('reopenTab'), icon: 'undo', run: opts.onReopenClosedTab }]
      : []),
  ]);
}

export function openVaultPickerMenu(
  e: ReactMouseEvent,
  opts: {
    vaults: VaultConfig[];
    vaultId: string;
    activeVault: VaultConfig | undefined;
    src: string;
    remotes: { key: string; name: string }[];
    localAvailable: boolean;
    onSelectVault: (id: string) => void;
    onMountVault: () => void;
    onUnmountVault: (v: { id: string; name: string }) => void;
    onOpenSettings: () => void;
  },
) {
  openMenu(e, [
    ...opts.vaults.map((v) => ({
      label: `${v.name}${v.isObsidian ? ` (${t('obsidianVault')})` : ''}`,
      icon: 'book',
      active: v.id === opts.vaultId,
      run: () => {
        opts.onSelectVault(v.id);
        void notesCall('notes.settings.set', { activeVaultId: v.id }, opts.src).catch(() => {});
      },
    })),
    '-',
    { label: t('mountVault'), icon: 'plus', run: opts.onMountVault },
    ...(opts.activeVault && !opts.activeVault.isDefault
      ? [{ label: t('unmountVault'), icon: 'trash', danger: true, run: () => opts.onUnmountVault(opts.activeVault!) }]
      : []),
    '-',
    { label: t('settingsTitle'), icon: 'settings', run: opts.onOpenSettings },
    ...(opts.remotes.length > 1 || (!opts.localAvailable && opts.remotes.length > 0)
      ? [
          '-' as const,
          ...opts.remotes.map((r) => ({
            label: `${t('sourceLabel')}: ${r.name}`,
            icon: 'laptop',
            run: () => setNotesSource(r.key),
          })),
        ]
      : []),
  ]);
}

export function openSortFilterMenu(
  e: ReactMouseEvent,
  opts: {
    sort: 'updated' | 'created' | 'title';
    scope: ScopeFilter;
    displayMode: 'notes' | 'kanban';
    listData: NotesListResult | null;
    onSetSort: (s: 'updated' | 'created' | 'title') => void;
    onSetScope: (scope: ScopeFilter) => void;
  },
) {
  openMenu(e, [
    { label: t('sortUpdated'), icon: 'clock', active: opts.sort === 'updated', run: () => opts.onSetSort('updated') },
    { label: t('sortCreated'), icon: 'calendar', active: opts.sort === 'created', run: () => opts.onSetSort('created') },
    { label: t('sortTitle'), icon: 'list', active: opts.sort === 'title', run: () => opts.onSetSort('title') },
    '-',
    {
      label: `${t('inbox')} (${opts.listData?.counts.inbox ?? 0})`,
      icon: 'inbox',
      active: opts.scope.kind === 'inbox',
      run: () => opts.onSetScope({ kind: 'inbox' }),
    },
    ...(opts.displayMode !== 'kanban'
      ? [
          {
            label: `${t('trash')} (${opts.listData?.counts.trash ?? 0})`,
            icon: 'trash',
            active: opts.scope.kind === 'trash',
            run: () => opts.onSetScope({ kind: 'trash' }),
          },
        ]
      : []),
    ...((opts.listData?.projects.length ?? 0) > 0
      ? [
          '-' as const,
          ...(opts.listData?.projects ?? []).map((p) => ({
            label: `${p.project} (${p.count})`,
            icon: 'folder',
            active: opts.scope.kind === 'project' && opts.scope.project === p.project,
            run: () => opts.onSetScope({ kind: 'project', project: p.project }),
          })),
        ]
      : []),
  ]);
}

export function openDocumentOverflowMenu(
  e: ReactMouseEvent,
  det: NoteDetail,
  opts: {
    vaultId: string;
    src: string;
    wideCanvas: boolean;
    dispatchItems: (MenuItem | '-')[];
    onSaveDraft: (draftId: string) => void;
    onTriggerWhiteboard: () => void;
    onToggleWideCanvas: () => void;
    onOpenSettings: () => void;
    onCloseTab: (path: string) => void;
    onOpenHistory: (det: NoteDetail) => void;
    onDuplicateNote: (meta: NoteMeta) => void;
    onRenameNote: (meta: NoteMeta) => void;
    onDeleteNote: (meta: NoteMeta) => void;
    isBookmarked?: boolean;
    onToggleBookmark?: (meta: NoteMeta) => void;
  },
) {
  const isMarkdownDoc =
    det.meta.docKind !== 'notebook' &&
    det.meta.docKind !== 'html' &&
    det.meta.docKind !== 'canvas' &&
    !/\.(?:ipynb|html?|canvas)$/i.test(det.meta.path);
  if (isDraftNotePath(det.meta.path)) {
    openMenu(e, [
      {
        label: `${t('draftSaveBtn')} (${MOD}+S)`,
        icon: 'check',
        run: () => opts.onSaveDraft(det.meta.path),
      },
      ...(isMarkdownDoc
        ? [
            {
              label: t('insertWhiteboard'),
              icon: 'edit',
              run: opts.onTriggerWhiteboard,
            },
            {
              label: t('wideCanvas'),
              icon: 'maximize',
              active: opts.wideCanvas,
              run: opts.onToggleWideCanvas,
            },
          ]
        : []),
      '-',
      { label: t('settingsTitle'), icon: 'settings', run: opts.onOpenSettings },
      '-',
      {
        label: t('draftDiscard'),
        icon: 'trash',
        danger: true,
        run: () => opts.onCloseTab(det.meta.path),
      },
    ]);
    return;
  }
  openMenu(e, [
    ...opts.dispatchItems,
    ...(isMarkdownDoc
      ? [
          '-' as const,
          {
            label: t('insertWhiteboard'),
            icon: 'edit',
            run: opts.onTriggerWhiteboard,
          },
          {
            label: t('wideCanvas'),
            icon: 'maximize',
            active: opts.wideCanvas,
            run: opts.onToggleWideCanvas,
          },
        ]
      : []),
    '-',
    { label: t('historyTitle'), icon: 'clock', run: () => opts.onOpenHistory(det) },
    { label: t('duplicateNote'), icon: 'copy', run: () => opts.onDuplicateNote(det.meta) },
    { label: t('renameNote'), icon: 'edit', run: () => opts.onRenameNote(det.meta) },
    {
      label: t('copyWikilink'),
      icon: 'link',
      run: () => void writeClipboard(`[[${det.meta.title}]]`).then(() => toast(t('copiedText'))),
    },
    {
      label: t('copyEmbedLink'),
      icon: 'file',
      run: () => void writeClipboard(`![[${det.meta.title}]]`).then(() => toast(t('copiedText'))),
    },
    {
      label: t('copyNoteUrl'),
      icon: 'globe',
      run: () =>
        void writeClipboard(buildNoteDeepLink(opts.vaultId, det.meta.path)).then(() => toast(t('copiedText'))),
    },
    {
      label: t('copyPath'),
      icon: 'copy',
      run: () => void writeClipboard(det.meta.path).then(() => toast(t('copiedText'))),
    },
    ...(opts.onToggleBookmark
      ? [
          {
            label: opts.isBookmarked ? t('bookmarkRemove') : t('bookmarkAdd'),
            icon: 'star',
            run: () => opts.onToggleBookmark?.(det.meta),
          },
        ]
      : []),
    {
      label: det.meta.pinned ? t('unpinNote') : t('pinNote'),
      icon: 'pin',
      run: () =>
        void notesCall(
          'notes.save',
          { vaultId: opts.vaultId, path: det.meta.path, properties: { pinned: det.meta.pinned ? null : true } },
          opts.src,
        ),
    },
    { label: t('settingsTitle'), icon: 'settings', run: opts.onOpenSettings },
    '-',
    { label: t('deleteNote'), icon: 'trash', danger: true, run: () => opts.onDeleteNote(det.meta) },
  ]);
}
