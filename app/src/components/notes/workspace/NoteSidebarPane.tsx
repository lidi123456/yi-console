import { useState, type CSSProperties, type DragEvent, type MouseEvent, type ReactNode, type RefObject } from 'react';
import { getT } from '../../../i18n';
import {
  openQuickSwitcher,
  type NoteMeta,
  type NotesListResult,
  type SearchHit,
  type VaultConfig,
} from '../../../notes';
import { timeAgo } from '../../../util';
import { Icon } from '../../Icon';
import { openMenu } from '../../Overlay';
import { MOD } from '../../Palette';
import { statusLabel } from '../PropertiesPanel';
import { isDraftNotePath } from '../noteDrafts';
import type { NotesNavMode, NoteTreeFolder, NoteTreeModel, TimelineDensity, TimeNoteGroup } from '../noteNav';
import { highlightSearchMatches } from '../noteSearch';
import type { NotePaneId } from '../noteWorkspace';
import { NOTE_DRAG_MIME, STATUS_DOT, timeGroupLabel, type ScopeFilter } from './workspaceState';
import { openNewItemMenu } from './workspaceMenus';

const t = getT('notes');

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
  listData: NotesListResult | null;
  trashCount: number;
  emptyingTrash: boolean;
  onOpenVaultMenu: (e: MouseEvent) => void;
  onInstantCreate: (folderOverride?: string) => void;
  onCreateNotebook: (folderOverride?: string) => void;
  onCreateHtml: (folderOverride?: string) => void;
  onCreateFolder: (parentFolder: string) => void;
  onRevealActiveNote: () => void;
  onQueryChange: (q: string) => void;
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
  onOpenNote: (path: string, opts?: { newTab?: boolean; pane?: NotePaneId }) => void;
  onOpenNoteContextMenu: (e: MouseEvent, n: NoteMeta) => void;
  onOpenFolderContextMenu: (e: MouseEvent, folder: NoteTreeFolder) => void;
  onMoveNote: (fromPath: string, targetFolder: string) => void;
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
  listData,
  trashCount,
  emptyingTrash,
  onOpenVaultMenu,
  onInstantCreate,
  onCreateNotebook,
  onCreateHtml,
  onCreateFolder,
  onRevealActiveNote,
  onQueryChange,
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
}: NoteSidebarPaneProps) {
  const [draggedNotePath, setDraggedNotePath] = useState<string | null>(null);
  const [dropTargetFolder, setDropTargetFolder] = useState<string | null>(null);

  const onNoteDragStart = (e: DragEvent, n: NoteMeta) => {
    if (n.inTrash) return;
    e.dataTransfer.setData(NOTE_DRAG_MIME, n.path);
    e.dataTransfer.setData('text/plain', n.path);
    e.dataTransfer.effectAllowed = 'move';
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
          disabled={!activePath || isDraftNotePath(activePath)}
          title={t('locateActiveNote')}
          aria-label={t('locateActiveNote')}
          onClick={onRevealActiveNote}
        >
          <Icon name="locate" size={14} />
        </button>
      </div>

      {activeVault?.isObsidian && (
        <div className="nl-vault-meta truncate">{`${t('obsidianVault')} · ${activeVault.rootPath}`}</div>
      )}

      <div className="nl-search-wrap">
        <div className="nl-search">
          <Icon name="search" size={13} />
          <input value={query} placeholder={t('searchPlaceholder')} onChange={(e) => onQueryChange(e.target.value)} />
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
            <div className="nl-search-summary">{t('searchHitCount', { count: searchHits?.length ?? 0 })}</div>
            {(searchHits?.length ?? 0) === 0 ? (
              <div className="nl-empty">
                <p>{t('emptyList')}</p>
              </div>
            ) : (
              (searchHits ?? []).map((h) => renderNoteCard(h.meta, true, h.snippet))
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
