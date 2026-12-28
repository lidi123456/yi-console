// Obsidian-compatible Bookmarks explorer pane: supports groups, files, headings, blocks,
// folders, and saved search expressions, with inline group creation, reorder, rename, delete,
// and explicit read-only re-import from `.obsidian/bookmarks.json`.

import { useMemo, useState, type MouseEvent } from 'react';
import { getT, useLang } from '../../i18n';
import type { NoteBookmark } from '../../notes';
import { Icon, type IconName } from '../Icon';
import { openMenu } from '../Overlay';

const t = getT('notes');

export interface NoteBookmarksPaneProps {
  bookmarks: NoteBookmark[];
  activePath: string | null;
  isObsidianVault?: boolean;
  onOpenBookmark: (bm: NoteBookmark, opts?: { newTab?: boolean }) => void;
  onAddGroup: () => void;
  onBookmarkActiveNote: () => void;
  canBookmarkActiveNote: boolean;
  onRenameBookmark: (bm: NoteBookmark) => void;
  onRemoveBookmark: (bm: NoteBookmark) => void;
  onMoveBookmark: (bm: NoteBookmark, delta: -1 | 1) => void;
  onReimportObsidian?: () => void;
}

function bookmarkIcon(kind: NoteBookmark['kind']): IconName {
  switch (kind) {
    case 'group':
      return 'folder';
    case 'folder':
      return 'folder';
    case 'search':
      return 'search';
    case 'heading':
      return 'outline';
    case 'block':
      return 'link';
    default:
      return 'star';
  }
}

export function NoteBookmarksPane({
  bookmarks,
  activePath,
  isObsidianVault,
  onOpenBookmark,
  onAddGroup,
  onBookmarkActiveNote,
  canBookmarkActiveNote,
  onRenameBookmark,
  onRemoveBookmark,
  onMoveBookmark,
  onReimportObsidian,
}: NoteBookmarksPaneProps) {
  useLang();
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});

  const byParent = useMemo(() => {
    const map = new Map<string, NoteBookmark[]>();
    for (const bm of bookmarks) {
      const key = bm.parentId ?? '';
      const arr = map.get(key) ?? [];
      arr.push(bm);
      map.set(key, arr);
    }
    return map;
  }, [bookmarks]);

  const openCtx = (e: MouseEvent, bm: NoteBookmark, siblings: NoteBookmark[], idx: number) => {
    e.preventDefault();
    e.stopPropagation();
    openMenu(e, [
      ...(bm.kind !== 'group'
        ? [{ label: t('openInNewTab'), icon: 'external', run: () => onOpenBookmark(bm, { newTab: true }) }]
        : []),
      { label: t('bookmarkRename'), icon: 'edit', run: () => onRenameBookmark(bm) },
      { label: t('blockMoveUp'), icon: 'up', disabled: idx === 0, run: () => onMoveBookmark(bm, -1) },
      {
        label: t('blockMoveDown'),
        icon: 'down',
        disabled: idx >= siblings.length - 1,
        run: () => onMoveBookmark(bm, 1),
      },
      '-',
      { label: t('bookmarkRemove'), icon: 'trash', danger: true, run: () => onRemoveBookmark(bm) },
    ]);
  };

  const renderList = (parentId: string, depth: number, visited: ReadonlySet<string>) => {
    if (depth > 12) return null;
    const items = byParent.get(parentId) ?? [];
    return items.map((bm, idx) => {
      if (bm.kind === 'group') {
        if (visited.has(bm.id)) return null;
        const collapsed = Boolean(collapsedGroups[bm.id]);
        const kids = byParent.get(bm.id) ?? [];
        const nextVisited = new Set(visited);
        nextVisited.add(bm.id);
        return (
          <div key={bm.id} className="nbm-group">
            <div
              className="nbm-row nbm-group-row"
              style={{ paddingLeft: 8 + depth * 14 }}
              onClick={() => setCollapsedGroups((cur) => ({ ...cur, [bm.id]: !cur[bm.id] }))}
              onContextMenu={(e) => openCtx(e, bm, items, idx)}
            >
              <span className="nl-tree-chev">
                <Icon name={collapsed ? 'chevron' : 'down'} size={11} />
              </span>
              <Icon name="folder" size={13} />
              <span className="nbm-title truncate">{bm.title}</span>
              <span className="nl-tree-cnt">{kids.length}</span>
            </div>
            {!collapsed && <div className="nbm-children">{renderList(bm.id, depth + 1, nextVisited)}</div>}
          </div>
        );
      }

      const isActive = Boolean(activePath && bm.path && bm.path === activePath && bm.kind === 'file');
      return (
        <div
          key={bm.id}
          className={`nbm-row${isActive ? ' active' : ''}`}
          style={{ paddingLeft: 10 + depth * 14 }}
          title={bm.query || (bm.path ? `${bm.path}${bm.subpath ?? ''}` : bm.title)}
          onClick={(e) => onOpenBookmark(bm, { newTab: e.metaKey || e.ctrlKey })}
          onAuxClick={(e) => {
            if (e.button === 1) {
              e.preventDefault();
              onOpenBookmark(bm, { newTab: true });
            }
          }}
          onContextMenu={(e) => openCtx(e, bm, items, idx)}
        >
          <span className="nbm-ic">
            <Icon name={bookmarkIcon(bm.kind)} size={12} />
          </span>
          <span className="nbm-title truncate">{bm.title}</span>
          {bm.subpath && <span className="nbm-sub mono truncate">{bm.subpath}</span>}
          <button
            type="button"
            className="nbm-del-btn"
            title={t('bookmarkRemove')}
            aria-label={t('bookmarkRemove')}
            onClick={(e) => {
              e.stopPropagation();
              onRemoveBookmark(bm);
            }}
          >
            <Icon name="x" size={11} />
          </button>
        </div>
      );
    });
  };

  const rootItems = byParent.get('') ?? [];

  return (
    <div className="nbm-pane">
      <div className="nl-tree-sec-bar">
        <span className="nl-tree-sec-label">{t('bookmarks')}</span>
        <div className="nl-tree-sec-actions">
          {canBookmarkActiveNote && (
            <button
              type="button"
              className="icon-btn nl-tree-sec-btn"
              title={t('bookmarkAddCurrent')}
              aria-label={t('bookmarkAddCurrent')}
              onClick={onBookmarkActiveNote}
            >
              <Icon name="star" size={12} />
            </button>
          )}
          <button
            type="button"
            className="icon-btn nl-tree-sec-btn"
            title={t('bookmarkNewGroup')}
            aria-label={t('bookmarkNewGroup')}
            onClick={onAddGroup}
          >
            <Icon name="new-folder" size={12} />
          </button>
          {isObsidianVault && onReimportObsidian && (
            <button
              type="button"
              className="icon-btn nl-tree-sec-btn"
              title={t('bookmarkReimportObsidian')}
              aria-label={t('bookmarkReimportObsidian')}
              onClick={onReimportObsidian}
            >
              <Icon name="refresh" size={12} />
            </button>
          )}
        </div>
      </div>

      {rootItems.length === 0 ? (
        <div className="nl-empty">
          <p>{t('bookmarksEmpty')}</p>
        </div>
      ) : (
        <div className="nbm-list">{renderList('', 0, new Set())}</div>
      )}
    </div>
  );
}
