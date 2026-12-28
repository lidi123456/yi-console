import { useRef, useState, type CSSProperties, type DragEvent, type MouseEvent, type ReactNode, type RefObject } from 'react';
import { writeClipboard } from '../../../clipboard';
import { getT } from '../../../i18n';
import {
  openQuickSwitcher,
  type NoteBookmark,
  type NoteMeta,
  type NotesListResult,
  type SearchHit,
  type VaultConfig,
} from '../../../notes';
import { errorToast, toast } from '../../../store';
import { timeAgo } from '../../../util';
import { Icon } from '../../Icon';
import { openMenu } from '../../Overlay';
import { MOD } from '../../Palette';
import { NoteBookmarksPane } from '../NoteBookmarksPane';
import { statusLabel } from '../PropertiesPanel';
import { isDraftNotePath } from '../noteDrafts';
import type { NotesNavMode, NoteTreeFolder, NoteTreeModel, TimelineDensity, TimeNoteGroup } from '../noteNav';
import { highlightSearchMatches } from '../noteSearch';
import { isVirtualNoteTab, makePdfTabPath, type NotePaneId } from '../noteWorkspace';
import { formatSearchLineBadge, renderUtf16Highlight } from '../rich/queryBlockView';
import { NOTE_DRAG_MIME, STATUS_DOT, timeGroupLabel, type ScopeFilter } from './workspaceState';
import { openNewItemMenu } from './workspaceMenus';

const t = getT('notes');

const CASE_BADGE = 'Aa';
const REGEX_BADGE = '.*';
const SEARCH_OPERATORS = [
  'tag:#',
  'path:',
  'file:',
  'line:()',
  'block:()',
  'section:()',
  'task-todo:',
  '[status:]',
  'OR',
  '-',
] as const;

function renderHighlightedText(text: string, query: string) {
  const parts = highlightSearchMatches(text, query);
  return parts.map((p, idx) =>
    p.hit ? (
      <mark key={idx} className="nl-search-hit">
        {p.text}
      </mark>
    ) : (
      <span key={idx}>{p.text}</span>
    ),
  );
}

export interface NoteSidebarPaneProps {
  narrow: boolean;
  listWidth: number;
  scrollRef: RefObject<HTMLDivElement | null>;
  activeVault: VaultConfig | undefined;
  activePath: string | null;
  query: string;
  scope: ScopeFilter;
  activeScopeChip: string | null;
  navMode: NotesNavMode;
  timelineDensity: TimelineDensity;
  pinnedOpen: boolean;
  tagsOpen: boolean;
  expandedSet: Set<string>;
  allTreeFolderPaths: string[];
  anyFolderExpanded: boolean;
  noteTree: NoteTreeModel;
  timeGroups: TimeNoteGroup[];
  visibleNotes: NoteMeta[];
  searchHits: SearchHit[] | null;
  searchTotalNotes: number;
  searchTotalMatches: number;
  searchError: string | null;
  searchCaseSensitive: boolean;
  searchRegexMode: boolean;
  listData: NotesListResult | null;
  trashCount: number;
  emptyingTrash: boolean;
  onOpenVaultMenu: (e: MouseEvent) => void;
  onInstantCreate: (folderOverride?: string) => void;
  onCreateNotebook: (folderOverride?: string) => void;
  onCreateHtml: (folderOverride?: string) => void;
  onCreateCanvas: (folderOverride?: string) => void;
  onCreateFolder: (parentFolder: string) => void;
  onRevealActiveNote: () => void;
  onOpenGlobalGraph: () => void;
  onQueryChange: (q: string) => void;
  onToggleSearchCase: () => void;
  onToggleSearchRegex: () => void;
  onBookmarkSearch: (q: string) => void;
  onOpenDaily: () => void;
  onSetScope: (scope: ScopeFilter) => void;
  onOpenKanban: () => void;
  onOpenTemplatesMenu: (e: MouseEvent) => void;
  onSetNavMode: (mode: NotesNavMode) => void;
  onToggleTimelineDensity: () => void;
  onOpenFilterMenu: (e: MouseEvent) => void;
  onEmptyTrash: () => void;
  onTogglePinnedOpen: () => void;
  onToggleTagsOpen: () => void;
  onSetExpandedFolders: (folders: string[]) => void;
  onToggleFolderExpanded: (folderPath: string) => void;
  onOpenNote: (path: string, opts?: { newTab?: boolean; pane?: NotePaneId; jumpLine?: number }) => void;
  onOpenNoteContextMenu: (e: MouseEvent, n: NoteMeta) => void;
  onOpenFolderContextMenu: (e: MouseEvent, folder: NoteTreeFolder) => void;
  onMoveNote: (fromPath: string, targetFolder: string) => void;
  bookmarks: NoteBookmark[];
  onOpenBookmark: (bm: NoteBookmark, opts?: { newTab?: boolean }) => void;
  onAddBookmarkGroup: () => void;
  onBookmarkActiveNote: () => void;
  onRenameBookmark: (bm: NoteBookmark) => void;
  onRemoveBookmark: (bm: NoteBookmark) => void;
  onMoveBookmark: (bm: NoteBookmark, delta: -1 | 1) => void;
  onReimportObsidianBookmarks?: () => void;
}

export function NoteSidebarPane({
  narrow,
  listWidth,
  scrollRef,
  activeVault,
  activePath,
  query,
  scope,
  activeScopeChip,
  navMode,
  timelineDensity,
  pinnedOpen,
  tagsOpen,
  expandedSet,
  allTreeFolderPaths,
  anyFolderExpanded,
  noteTree,
  timeGroups,
  visibleNotes,
  searchHits,
  searchTotalNotes,
  searchTotalMatches,
  searchError,
  searchCaseSensitive,
  searchRegexMode,
  listData,
  trashCount,
  emptyingTrash,
  onOpenVaultMenu,
  onInstantCreate,
  onCreateNotebook,
  onCreateHtml,
  onCreateCanvas,
  onCreateFolder,
  onRevealActiveNote,
  onOpenGlobalGraph,
  onQueryChange,
  onToggleSearchCase,
  onToggleSearchRegex,
  onBookmarkSearch,
  onOpenDaily,
  onSetScope,
  onOpenKanban,
  onOpenTemplatesMenu,
  onSetNavMode,
  onToggleTimelineDensity,
  onOpenFilterMenu,
  onEmptyTrash,
  onTogglePinnedOpen,
  onToggleTagsOpen,
  onSetExpandedFolders,
  onToggleFolderExpanded,
  onOpenNote,
  onOpenNoteContextMenu,
  onOpenFolderContextMenu,
  onMoveNote,
  bookmarks,
  onOpenBookmark,
  onAddBookmarkGroup,
  onBookmarkActiveNote,
  onRenameBookmark,
  onRemoveBookmark,
  onMoveBookmark,
  onReimportObsidianBookmarks,
}: NoteSidebarPaneProps) {
  const [draggedNotePath, setDraggedNotePath] = useState<string | null>(null);
  const [dropTargetFolder, setDropTargetFolder] = useState<string | null>(null);
  const [searchFocused, setSearchFocused] = useState(false);
  const [collapsedSearchPaths, setCollapsedSearchPaths] = useState<Record<string, boolean>>({});
  const searchInputRef = useRef<HTMLInputElement>(null);

  const insertSearchOperator = (op: string) => {
    const input = searchInputRef.current;
    const base = query;
    const sep = base.length > 0 && !base.endsWith(' ') ? ' ' : '';
    const next = `${base}${sep}${op}`;
    onQueryChange(next);
    window.requestAnimationFrame(() => {
      if (!input) return;
      input.focus();
      const caretOffset = op.endsWith('()') || op.endsWith(']') ? next.length - 1 : next.length;
      input.setSelectionRange(caretOffset, caretOffset);
    });
  };

  const isSearchBookmarked = Boolean(
    query.trim() && bookmarks.some((b) => b.kind === 'search' && b.query?.trim() === query.trim()),
  );

  const openSearchExportMenu = (e: MouseEvent) => {
    const hits = searchHits ?? [];
    if (hits.length === 0) return;
    openMenu(e, [
      {
        label: t('searchExportLinks'),
        icon: 'link',
        run: () => {
          const text = hits.map((h) => `- [[${h.meta.title}]]`).join('\n');
          void writeClipboard(text).then(() => toast(t('searchExportCopied')), errorToast);
        },
      },
      {
        label: t('searchExportPaths'),
        icon: 'file',
        run: () => {
          const text = hits.map((h) => h.meta.path).join('\n');
          void writeClipboard(text).then(() => toast(t('searchExportCopied')), errorToast);
        },
      },
      {
        label: t('searchExportExcerpts'),
        icon: 'copy',
        run: () => {
          const blocks = hits.map((h) => {
            const lines = (h.matches ?? []).map((m) => `  - ${formatSearchLineBadge(m)}: ${m.text}`);
            return lines.length > 0 ? `- [[${h.meta.title}]]\n${lines.join('\n')}` : `- [[${h.meta.title}]]`;
          });
          void writeClipboard(blocks.join('\n')).then(() => toast(t('searchExportCopied')), errorToast);
        },
      },
    ]);
  };

  const allSearchCollapsed =
    (searchHits?.length ?? 0) > 0 && (searchHits ?? []).every((h) => Boolean(collapsedSearchPaths[h.meta.path]));

  const toggleAllSearchCollapsed = () => {
    const hits = searchHits ?? [];
    if (allSearchCollapsed) {
      setCollapsedSearchPaths({});
    } else {
      const next: Record<string, boolean> = {};
      for (const h of hits) next[h.meta.path] = true;
      setCollapsedSearchPaths(next);
    }
  };

  const onNoteDragStart = (e: DragEvent, n: NoteMeta) => {
    if (n.inTrash) return;
    e.dataTransfer.setData(NOTE_DRAG_MIME, n.path);
    e.dataTransfer.setData('text/plain', `[[${n.title}]]`);
    e.dataTransfer.effectAllowed = 'copyMove';
    setDraggedNotePath(n.path);
  };

  const onNoteDragEnd = () => {
    setDraggedNotePath(null);
    setDropTargetFolder(null);
  };

  const extractDraggedNotePath = (e: DragEvent): string =>
    e.dataTransfer.getData(NOTE_DRAG_MIME) || draggedNotePath || '';

  const onFolderDragOver = (e: DragEvent, targetFolder: string) => {
    const hasNote = Boolean(draggedNotePath) || e.dataTransfer.types.includes(NOTE_DRAG_MIME);
    if (!hasNote) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'move';
    if (dropTargetFolder !== targetFolder) setDropTargetFolder(targetFolder);
  };

  const onFolderDragLeave = (e: DragEvent, targetFolder: string) => {
    if (!e.currentTarget.contains(e.relatedTarget as Node | null) && dropTargetFolder === targetFolder) {
      setDropTargetFolder(null);
    }
  };

  const onFolderDrop = (e: DragEvent, targetFolder: string) => {
    e.preventDefault();
    const from = extractDraggedNotePath(e);
    setDraggedNotePath(null);
    setDropTargetFolder(null);
    if (from) onMoveNote(from, targetFolder);
  };

  const renderTreeNoteRow = (n: NoteMeta, depth: number, keyPrefix: string, isPinnedRow = false) => {
    const active = activePath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    return (
      <div
        key={`${keyPrefix}-${n.path}`}
        className={`nl-tree-note ${active ? 'active' : ''}${draggedNotePath === n.path ? ' dragging' : ''}`}
        style={{ paddingLeft: 10 + depth * 14 }}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={(e) => {
          if (n.inTrash) {
            onOpenNoteContextMenu(e, n);
            return;
          }
          onOpenNote(n.path, { newTab: e.metaKey || e.ctrlKey });
        }}
        onAuxClick={(e) => {
          if (e.button === 1 && !n.inTrash) {
            e.preventDefault();
            onOpenNote(n.path, { newTab: true });
          }
        }}
        onContextMenu={(e) => onOpenNoteContextMenu(e, n)}
        title={n.folder ? `${n.folder}/${n.title}` : n.title}
      >
        {isPinnedRow ? (
          <span className="nl-tree-pin-ic">
            <Icon name="pin" size={11} />
          </span>
        ) : dotCls ? (
          <span className="nl-tree-file-ic">
            <span className={`note-dot ${dotCls}`} />
          </span>
        ) : (
          <span className="nl-tree-file-ic">
            <Icon
              name={
                n.docKind === 'notebook' || n.path.toLowerCase().endsWith('.ipynb')
                  ? 'code'
                  : n.docKind === 'html' || /\.html?$/i.test(n.path)
                    ? 'globe'
                    : n.docKind === 'canvas' || /\.canvas$/i.test(n.path)
                      ? 'layers'
                      : 'note'
              }
              size={12}
            />
          </span>
        )}
        <span className="nl-tree-title truncate">{n.title}</span>
        {n.checksTotal > 0 && <span className="nl-tree-checks">{`${n.checksDone}/${n.checksTotal}`}</span>}
      </div>
    );
  };

  const renderTreeFolderNode = (folder: NoteTreeFolder): ReactNode => {
    const isExpanded = expandedSet.has(folder.path);
    const isDropTarget = dropTargetFolder === folder.path;
    return (
      <div key={`dir-${folder.path}`} className="nl-tree-branch">
        <div
          className={`nl-tree-folder ${isExpanded ? 'expanded' : ''}${isDropTarget ? ' drag-over' : ''}`}
          style={{ paddingLeft: 6 + folder.depth * 14 }}
          data-folder-path={folder.path}
          onClick={() => onToggleFolderExpanded(folder.path)}
          onContextMenu={(e) => onOpenFolderContextMenu(e, folder)}
          onDragOver={(e) => onFolderDragOver(e, folder.path)}
          onDragLeave={(e) => onFolderDragLeave(e, folder.path)}
          onDrop={(e) => onFolderDrop(e, folder.path)}
        >
          <span className="nl-tree-chev">
            <Icon name={isExpanded ? 'down' : 'chevron'} size={11} />
          </span>
          <span className="nl-tree-dir-ic">
            <Icon name="folder" size={13} />
          </span>
          <span className="nl-tree-dir-name truncate">{folder.name}</span>
          <span className="nl-tree-cnt">{folder.totalCount}</span>
          <button
            type="button"
            className="nl-tree-add"
            title={t('newNoteInFolder')}
            aria-label={t('newNoteInFolder')}
            onClick={(e) => {
              e.stopPropagation();
              onInstantCreate(folder.path);
            }}
            onContextMenu={(e) => {
              e.stopPropagation();
              openNewItemMenu(e, {
                onInstantCreate: () => onInstantCreate(folder.path),
                onCreateNotebook: () => onCreateNotebook(folder.path),
                onCreateHtml: () => onCreateHtml(folder.path),
                onCreateCanvas: () => onCreateCanvas(folder.path),
              });
            }}
          >
            <Icon name="plus" size={12} />
          </button>
        </div>
        {isExpanded && (
          <div className="nl-tree-children" style={{ '--tree-guide-x': `${13 + folder.depth * 14}px` } as CSSProperties}>
            {folder.subfolders.map((sub) => renderTreeFolderNode(sub))}
            {folder.notes.map((n) => renderTreeNoteRow(n, folder.depth + 1, 'node'))}
            {folder.subfolders.length === 0 && folder.notes.length === 0 && (
              <div className="nl-tree-empty-dir" style={{ paddingLeft: 26 + folder.depth * 14 }}>
                {t('emptyFolder')}
              </div>
            )}
          </div>
        )}
      </div>
    );
  };

  const renderNoteCard = (n: NoteMeta, showFolderBadge = false, searchSnippet?: string) => {
    const active = activePath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    const metaParts: string[] = [];
    if (showFolderBadge && n.folder) metaParts.push(n.folder);
    if (n.status) metaParts.push(statusLabel(n.status));
    else if (n.tags.length > 0) metaParts.push(`#${n.tags[0]}`);
    if (n.checksTotal > 0) metaParts.push(`${n.checksDone}/${n.checksTotal}`);
    metaParts.push(timeAgo(n.updatedAt));
    const q = query.trim();
    const snippetText = searchSnippet ?? n.excerpt;

    return (
      <div
        key={n.path}
        className={`nl-card ${active ? 'active' : ''}`}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={(e) => {
          if (n.inTrash) {
            onOpenNoteContextMenu(e, n);
            return;
          }
          onOpenNote(n.path, { newTab: e.metaKey || e.ctrlKey });
        }}
        onAuxClick={(e) => {
          if (e.button === 1 && !n.inTrash) {
            e.preventDefault();
            onOpenNote(n.path, { newTab: true });
          }
        }}
        onContextMenu={(e) => onOpenNoteContextMenu(e, n)}
      >
        <div className="nl-card-top">
          <span className="nl-card-title truncate">{q ? renderHighlightedText(n.title, q) : n.title}</span>
          {n.pinned && <Icon name="pin" size={11} />}
        </div>
        {snippetText && (
          <div className={`nl-card-excerpt ${q ? 'is-search-snip' : 'truncate'}`}>
            {q ? renderHighlightedText(snippetText, q) : snippetText}
          </div>
        )}
        <div className="nl-card-meta">
          {dotCls && <span className={`note-dot ${dotCls}`} />}
          <span className="truncate">{metaParts.join(' · ')}</span>
        </div>
      </div>
    );
  };

  const renderCompactRow = (n: NoteMeta) => {
    const active = activePath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    return (
      <div
        key={n.path}
        className={`nl-compact-row ${active ? 'active' : ''}`}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={(e) => {
          if (n.inTrash) {
            onOpenNoteContextMenu(e, n);
            return;
          }
          onOpenNote(n.path, { newTab: e.metaKey || e.ctrlKey });
        }}
        onAuxClick={(e) => {
          if (e.button === 1 && !n.inTrash) {
            e.preventDefault();
            onOpenNote(n.path, { newTab: true });
          }
        }}
        onContextMenu={(e) => onOpenNoteContextMenu(e, n)}
        title={n.folder ? `${n.folder}/${n.title}` : n.title}
      >
        {dotCls ? (
          <span className="nl-tree-file-ic">
            <span className={`note-dot ${dotCls}`} />
          </span>
        ) : (
          <span className="nl-tree-file-ic">
            <Icon
              name={
                n.docKind === 'notebook' || n.path.toLowerCase().endsWith('.ipynb')
                  ? 'code'
                  : n.docKind === 'html' || /\.html?$/i.test(n.path)
                    ? 'globe'
                    : n.docKind === 'canvas' || /\.canvas$/i.test(n.path)
                      ? 'layers'
                      : 'note'
              }
              size={12}
            />
          </span>
        )}
        <span className="nl-compact-title truncate">{n.title}</span>
        {n.folder && <span className="nl-compact-folder truncate">{n.folder.split('/').pop()}</span>}
        <span className="nl-compact-time">{timeAgo(n.updatedAt)}</span>
      </div>
    );
  };

  return (
    <div className="notes-list-col" style={narrow ? undefined : { width: listWidth }}>
      <div className="nl-top">
        <button type="button" className="nv-vault-inline grow min0" onClick={onOpenVaultMenu}>
          <span className="nv-vault-title truncate">{activeVault?.name ?? t('defaultVault')}</span>
          <Icon name="down" size={12} />
        </button>
        <button
          type="button"
          className="icon-btn nl-new-menu-btn"
          title={t('newItemMenu')}
          aria-label={t('newItemMenu')}
          aria-haspopup="menu"
          onClick={(e) =>
            openNewItemMenu(e, {
              onInstantCreate: () => onInstantCreate(),
              onCreateNotebook: () => onCreateNotebook(),
              onCreateHtml: () => onCreateHtml(),
              onCreateCanvas: () => onCreateCanvas(),
              anchorBottom: true,
            })
          }
        >
          <Icon name="plus" size={14} />
          <Icon name="down" size={10} />
        </button>
        <button
          type="button"
          className="icon-btn"
          title={t('newFolder')}
          aria-label={t('newFolder')}
          onClick={() => onCreateFolder('')}
        >
          <Icon name="new-folder" size={15} />
        </button>
        <button
          type="button"
          className="icon-btn"
          disabled={!activePath || isDraftNotePath(activePath) || isVirtualNoteTab(activePath)}
          title={t('locateActiveNote')}
          aria-label={t('locateActiveNote')}
          onClick={onRevealActiveNote}
        >
          <Icon name="locate" size={14} />
        </button>
        <button
          type="button"
          className="icon-btn"
          title={t('graphOpenGlobal')}
          aria-label={t('graphOpenGlobal')}
          onClick={onOpenGlobalGraph}
        >
          <Icon name="graph" size={14} />
        </button>
      </div>

      {activeVault?.isObsidian && (
        <div className="nl-vault-meta truncate">{`${t('obsidianVault')} · ${activeVault.rootPath}`}</div>
      )}

      <div className="nl-search-wrap">
        <div className="nl-search">
          <Icon name="search" size={13} />
          <input
            ref={searchInputRef}
            value={query}
            placeholder={t('searchPlaceholder')}
            onFocus={() => setSearchFocused(true)}
            onBlur={() => setSearchFocused(false)}
            onChange={(e) => onQueryChange(e.target.value)}
          />
          <button
            type="button"
            className={`nl-search-opt mono${searchCaseSensitive ? ' active' : ''}`}
            title={t('searchMatchCase')}
            aria-label={t('searchMatchCase')}
            aria-pressed={searchCaseSensitive}
            onMouseDown={(e) => e.preventDefault()}
            onClick={onToggleSearchCase}
          >
            {CASE_BADGE}
          </button>
          <button
            type="button"
            className={`nl-search-opt mono${searchRegexMode ? ' active' : ''}`}
            title={t('searchUseRegex')}
            aria-label={t('searchUseRegex')}
            aria-pressed={searchRegexMode}
            onMouseDown={(e) => e.preventDefault()}
            onClick={onToggleSearchRegex}
          >
            {REGEX_BADGE}
          </button>
          {query ? (
            <button
              type="button"
              className="icon-btn"
              style={{ width: 20, height: 20 }}
              onClick={() => onQueryChange('')}
              aria-label={t('close')}
            >
              <Icon name="x" size={11} />
            </button>
          ) : (
            <button type="button" className="nl-kbd-btn hide-mobile" onClick={openQuickSwitcher}>
              {MOD === '⌘' ? '⌘O' : 'Ctrl+O'}
            </button>
          )}
        </div>
        {(searchFocused || query.trim()) && (
          <div
            className="nl-search-ops"
            onMouseDown={(e) => {
              e.preventDefault();
            }}
          >
            {SEARCH_OPERATORS.map((op) => (
              <button
                key={op}
                type="button"
                className="nl-search-op-chip mono"
                onClick={() => insertSearchOperator(op)}
              >
                {op}
              </button>
            ))}
          </div>
        )}
      </div>

      {/* 2x2 Quick Access Strip (always available in both Tree and Timeline modes) */}
      {!query.trim() && (
        <div className="nl-quick-grid">
          <button type="button" className="nl-quick-btn" onClick={onOpenDaily}>
            <Icon name="calendar" size={13} />
            <span className="truncate">{t('today')}</span>
          </button>
          <button
            type="button"
            className={`nl-quick-btn ${scope.kind === 'todos' ? 'active' : ''}`}
            onClick={() => onSetScope(scope.kind === 'todos' ? { kind: 'all' } : { kind: 'todos' })}
          >
            <Icon name="check-sq" size={13} />
            <span className="truncate">{t('tabTodos')}</span>
            {(listData?.counts.todos ?? 0) > 0 && <span className="nl-quick-cnt">{listData?.counts.todos}</span>}
          </button>
          <button type="button" className="nl-quick-btn" onClick={onOpenKanban}>
            <Icon name="kanban" size={13} />
            <span className="truncate">{t('viewKanban')}</span>
          </button>
          <button type="button" className="nl-quick-btn" onClick={onOpenTemplatesMenu}>
            <Icon name="template" size={13} />
            <span className="truncate">{t('quickTemplates')}</span>
          </button>
        </div>
      )}

      {/* Dual-View Switcher + Sort/Filter Button */}
      {!query.trim() && (
        <div className="nl-mode-bar">
          <div className="nl-mode-seg" role="tablist" aria-label={t('navViewMode')}>
            <button
              type="button"
              role="tab"
              aria-selected={navMode === 'tree'}
              className={`nl-mode-btn ${navMode === 'tree' ? 'active' : ''}`}
              onClick={() => onSetNavMode('tree')}
            >
              <Icon name="fileTree" size={12} />
              <span>{t('navTree')}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={navMode === 'timeline'}
              className={`nl-mode-btn ${navMode === 'timeline' ? 'active' : ''}`}
              onClick={() => onSetNavMode('timeline')}
            >
              <Icon name="clock" size={12} />
              <span>{t('navTimeline')}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={navMode === 'bookmarks'}
              className={`nl-mode-btn ${navMode === 'bookmarks' ? 'active' : ''}`}
              onClick={() => onSetNavMode('bookmarks')}
              title={t('bookmarks')}
            >
              <Icon name="star" size={12} />
              {bookmarks.length > 0 && <span className="nl-mode-cnt">{bookmarks.length}</span>}
            </button>
          </div>
          {navMode === 'timeline' && (
            <button
              type="button"
              className={`icon-btn nl-density-btn ${timelineDensity === 'compact' ? 'active' : ''}`}
              title={timelineDensity === 'compact' ? t('densityCard') : t('densityCompact')}
              aria-label={timelineDensity === 'compact' ? t('densityCard') : t('densityCompact')}
              onClick={onToggleTimelineDensity}
            >
              <Icon name={timelineDensity === 'compact' ? 'rows' : 'list'} size={13} />
            </button>
          )}
          <button
            type="button"
            className={`icon-btn nl-filter-btn ${activeScopeChip ? 'active' : ''}`}
            title={t('sortLabel')}
            aria-label={t('sortLabel')}
            onClick={onOpenFilterMenu}
          >
            <Icon name="more" size={13} />
          </button>
        </div>
      )}

      {activeScopeChip && !query.trim() && (
        <div className={`nl-active-filter${scope.kind === 'trash' ? ' is-trash' : ''}`}>
          <span className="truncate">{activeScopeChip}</span>
          <div className="nl-active-filter-actions">
            {scope.kind === 'trash' && trashCount > 0 && (
              <button
                type="button"
                className="nl-trash-empty-btn"
                title={t('emptyTrash')}
                aria-label={t('emptyTrash')}
                disabled={emptyingTrash}
                onClick={onEmptyTrash}
              >
                <Icon name="trash" size={11} />
                <span>{emptyingTrash ? t('emptyingTrash') : t('emptyTrashShort')}</span>
              </button>
            )}
            <button
              type="button"
              className="icon-btn"
              style={{ width: 18, height: 18 }}
              onClick={() => onSetScope({ kind: 'all' })}
              aria-label={t('close')}
            >
              <Icon name="x" size={11} />
            </button>
          </div>
        </div>
      )}

      <div ref={scrollRef} className="nl-scroll">
        {query.trim() ? (
          <>
            <div className="nl-search-bar">
              <span className="nl-search-summary truncate">
                {searchTotalMatches > 0
                  ? t('searchSummaryMatches', { notes: searchTotalNotes, matches: searchTotalMatches })
                  : t('searchHitCount', { count: searchHits?.length ?? 0 })}
              </span>
              <div className="nl-search-bar-acts">
                {(searchHits?.length ?? 0) > 0 && (
                  <>
                    <button
                      type="button"
                      className="icon-btn nl-tree-sec-btn"
                      title={allSearchCollapsed ? t('expandAllFolders') : t('collapseAllFolders')}
                      aria-label={allSearchCollapsed ? t('expandAllFolders') : t('collapseAllFolders')}
                      onClick={toggleAllSearchCollapsed}
                    >
                      <Icon name={allSearchCollapsed ? 'chevron' : 'down'} size={12} />
                    </button>
                    <button
                      type="button"
                      className="icon-btn nl-tree-sec-btn"
                      title={t('searchExportResults')}
                      aria-label={t('searchExportResults')}
                      onClick={openSearchExportMenu}
                    >
                      <Icon name="copy" size={12} />
                    </button>
                  </>
                )}
                <button
                  type="button"
                  className={`icon-btn nl-tree-sec-btn${isSearchBookmarked ? ' active' : ''}`}
                  title={t('bookmarkSearch')}
                  aria-label={t('bookmarkSearch')}
                  onClick={() => onBookmarkSearch(query.trim())}
                >
                  <Icon name="star" size={12} />
                </button>
              </div>
            </div>
            {searchError && <div className="nl-search-err">{searchError}</div>}
            {(searchHits?.length ?? 0) === 0 ? (
              <div className="nl-empty">
                <p>{t('emptyList')}</p>
              </div>
            ) : (
              <div className="nl-search-tree">
                {(searchHits ?? []).map((h) => {
                  const isCol = Boolean(collapsedSearchPaths[h.meta.path]);
                  const lineMatches = h.matches ?? [];
                  const isPdf = h.meta.docKind === 'pdf';
                  const openTargetPath = isPdf ? makePdfTabPath(h.meta.path) : h.meta.path;
                  const isActive = activePath === openTargetPath;
                  return (
                    <div key={`${h.meta.vaultId}:${h.meta.path}`} className="nl-sh-group">
                      <div
                        className={`nl-sh-hd${isActive ? ' active' : ''}`}
                        onContextMenu={(e) => {
                          if (!isPdf) onOpenNoteContextMenu(e, h.meta);
                        }}
                      >
                        <button
                          type="button"
                          className="nl-sh-chev"
                          disabled={lineMatches.length === 0}
                          onClick={() =>
                            setCollapsedSearchPaths((cur) => ({ ...cur, [h.meta.path]: !cur[h.meta.path] }))
                          }
                          aria-expanded={!isCol}
                        >
                          <Icon name={lineMatches.length === 0 ? (isPdf ? 'file' : 'note') : isCol ? 'chevron' : 'down'} size={11} />
                        </button>
                        <button
                          type="button"
                          className="nl-sh-title-btn truncate"
                          onClick={(e) => {
                            onOpenNote(openTargetPath, {
                              newTab: isPdf || e.metaKey || e.ctrlKey,
                              jumpLine: lineMatches[0]?.line ?? (isPdf ? 1 : undefined),
                            });
                          }}
                          onAuxClick={(e) => {
                            if (e.button === 1) {
                              e.preventDefault();
                              onOpenNote(openTargetPath, {
                                newTab: true,
                                jumpLine: lineMatches[0]?.line ?? (isPdf ? 1 : undefined),
                              });
                            }
                          }}
                        >
                          <span className="nl-sh-title truncate">{renderHighlightedText(h.meta.title, query)}</span>
                          {h.meta.folder && <span className="nl-sh-folder truncate">{h.meta.folder}</span>}
                        </button>
                        {(h.matchCount ?? lineMatches.length) > 0 && (
                          <span className="nl-sh-cnt">{h.matchCount ?? lineMatches.length}</span>
                        )}
                      </div>
                      {!isCol && lineMatches.length > 0 && (
                        <div className="nl-sh-lines">
                          {lineMatches.map((m, idx) => (
                            <button
                              key={`${h.meta.path}:${m.line}:${idx}`}
                              type="button"
                              className="nl-sh-line"
                              onClick={(e) => {
                                onOpenNote(openTargetPath, {
                                  newTab: isPdf || e.metaKey || e.ctrlKey,
                                  jumpLine: m.line,
                                });
                              }}
                              onAuxClick={(e) => {
                                if (e.button === 1) {
                                  e.preventDefault();
                                  onOpenNote(openTargetPath, { newTab: true, jumpLine: m.line });
                                }
                              }}
                            >
                              <span className="nl-sh-ln mono">{formatSearchLineBadge(m)}</span>
                              <span className="nl-sh-txt">{renderUtf16Highlight(m.text, m.ranges)}</span>
                            </button>
                          ))}
                        </div>
                      )}
                      {!isCol && lineMatches.length === 0 && h.snippet && (
                        <button
                          type="button"
                          className="nl-sh-line nl-sh-snip"
                          onClick={(e) => {
                            onOpenNote(openTargetPath, { newTab: isPdf || e.metaKey || e.ctrlKey });
                          }}
                        >
                          <span className="nl-sh-txt">{renderHighlightedText(h.snippet, query)}</span>
                        </button>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </>
        ) : scope.kind === 'trash' ? (
          visibleNotes.length === 0 ? (
            <div className="nl-empty">
              <p>{t('trashEmpty')}</p>
            </div>
          ) : (
            visibleNotes.map((n) => renderNoteCard(n, true))
          )
        ) : navMode === 'bookmarks' ? (
          <NoteBookmarksPane
            bookmarks={bookmarks}
            activePath={activePath}
            isObsidianVault={activeVault?.isObsidian}
            onOpenBookmark={onOpenBookmark}
            onAddGroup={onAddBookmarkGroup}
            onBookmarkActiveNote={onBookmarkActiveNote}
            canBookmarkActiveNote={Boolean(activePath && !isDraftNotePath(activePath) && !isVirtualNoteTab(activePath))}
            onRenameBookmark={onRenameBookmark}
            onRemoveBookmark={onRemoveBookmark}
            onMoveBookmark={onMoveBookmark}
            onReimportObsidian={onReimportObsidianBookmarks}
          />
        ) : navMode === 'tree' ? (
          <div className="nl-tree-wrap">
            {noteTree.pinned.length > 0 && (
              <div className="nl-tree-sec">
                <button type="button" className="nl-tree-sec-head" onClick={onTogglePinnedOpen}>
                  <Icon name={pinnedOpen ? 'down' : 'chevron'} size={11} />
                  <span>{t('groupPinned')}</span>
                  <span className="nl-tree-sec-cnt">{noteTree.pinned.length}</span>
                </button>
                {pinnedOpen && (
                  <div className="nl-tree-sec-body">
                    {noteTree.pinned.map((n) => renderTreeNoteRow(n, 0, 'pin', true))}
                  </div>
                )}
              </div>
            )}

            <div className="nl-tree-sec">
              <div className="nl-tree-sec-bar">
                <span className="nl-tree-sec-label">{t('treeDirectory')}</span>
                <div className="nl-tree-sec-actions">
                  {allTreeFolderPaths.length > 0 && (
                    <button
                      type="button"
                      className="icon-btn nl-tree-sec-btn"
                      title={anyFolderExpanded ? t('collapseAllFolders') : t('expandAllFolders')}
                      aria-label={anyFolderExpanded ? t('collapseAllFolders') : t('expandAllFolders')}
                      onClick={() => onSetExpandedFolders(anyFolderExpanded ? [] : allTreeFolderPaths)}
                    >
                      <Icon name={anyFolderExpanded ? 'fold-all' : 'unfold-all'} size={12} />
                    </button>
                  )}
                </div>
              </div>

              {noteTree.folders.length === 0 && noteTree.rootNotes.length === 0 ? (
                <div className="nl-empty">
                  <p>{scope.kind === 'all' ? t('emptyVault') : t('emptyList')}</p>
                </div>
              ) : (
                <div className="nl-tree-body">
                  {noteTree.folders.map((folder) => renderTreeFolderNode(folder))}
                  {noteTree.rootNotes.map((n) => renderTreeNoteRow(n, 0, 'root'))}
                </div>
              )}

              {draggedNotePath && draggedNotePath.includes('/') && (
                <div
                  className={`nl-root-dropzone${dropTargetFolder === '' ? ' drag-over' : ''}`}
                  onDragOver={(e) => onFolderDragOver(e, '')}
                  onDragLeave={(e) => onFolderDragLeave(e, '')}
                  onDrop={(e) => onFolderDrop(e, '')}
                >
                  <Icon name="home" size={12} />
                  <span>{t('dropToRootHint')}</span>
                </div>
              )}
            </div>
          </div>
        ) : visibleNotes.length === 0 ? (
          <div className="nl-empty">
            <p>{t('emptyVault')}</p>
          </div>
        ) : (
          <div className="nl-time-groups">
            {timeGroups.map((group) => {
              const label = timeGroupLabel(group.key);
              return (
                <div key={group.key} className="nl-time-group">
                  {label && (
                    <div className="nl-time-head">
                      <span>{label}</span>
                      <span className="nl-time-cnt">{group.notes.length}</span>
                    </div>
                  )}
                  {group.notes.map((n) =>
                    timelineDensity === 'compact' ? renderCompactRow(n) : renderNoteCard(n, true),
                  )}
                </div>
              );
            })}
          </div>
        )}
      </div>

      {/* Collapsible #Tags Dock */}
      {(listData?.tags.length ?? 0) > 0 && !query.trim() && scope.kind !== 'trash' && (
        <div className={`nl-tags-dock ${tagsOpen ? 'open' : ''}`}>
          <button type="button" className="nl-tree-sec-head nl-tags-dock-head" onClick={onToggleTagsOpen}>
            <Icon name={tagsOpen ? 'down' : 'chevron'} size={11} />
            <span>{t('tags')}</span>
            <span className="nl-tree-sec-cnt">{listData?.tags.length ?? 0}</span>
          </button>
          {tagsOpen && (
            <div className="nl-tag-cloud">
              {(listData?.tags ?? []).map((tg) => {
                const isActive = scope.kind === 'tag' && scope.tag === tg.tag;
                return (
                  <button
                    key={tg.tag}
                    type="button"
                    className={`nl-tag-pill ${isActive ? 'active' : ''}`}
                    onClick={() => onSetScope(isActive ? { kind: 'all' } : { kind: 'tag', tag: tg.tag })}
                  >
                    <span>{`#${tg.tag}`}</span>
                    <span className="nl-tag-pill-cnt">{tg.count}</span>
                  </button>
                );
              })}
            </div>
          )}
        </div>
      )}

      {/* Clean Bottom Footer */}
      <div className="nl-foot">
        <button
          type="button"
          className={`nl-foot-btn ${scope.kind === 'trash' ? 'active' : ''}`}
          title={t('trash')}
          onClick={() => onSetScope(scope.kind === 'trash' ? { kind: 'all' } : { kind: 'trash' })}
          onContextMenu={(e) => {
            openMenu(e, [
              {
                label: t('emptyTrash'),
                icon: 'trash',
                danger: true,
                disabled: trashCount <= 0 || emptyingTrash,
                run: onEmptyTrash,
              },
            ]);
          }}
        >
          <Icon name="trash" size={12} />
          <span>{t('trash')}</span>
          {trashCount > 0 && <span className="nl-foot-badge">{trashCount}</span>}
        </button>
        <span className="nl-foot-cnt">{t('noteCount', { count: visibleNotes.length })}</span>
      </div>

      <button
        type="button"
        className="notes-mobile-fab"
        onClick={() => onInstantCreate()}
        aria-label={t('newNote')}
      >
        <Icon name="plus" size={16} />
        <span>{t('newNote')}</span>
      </button>
    </div>
  );
}
