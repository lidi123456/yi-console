import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type RefObject } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { writeClipboard } from '../clipboard';
import { isPrimaryMod } from '../keyboard';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { rpc } from '../transport';
import type { BrowserBookmark } from '../types';
import { Icon } from './Icon';
import { askConfirm, askText, openMenu } from './Overlay';
import { useAnchoredPopover } from './useAnchoredPopover';

const t = getT('browserSession');

export const BROWSER_BOOKMARKS_UPDATED = 'yi-browser-bookmarks-updated';

export function notifyBrowserBookmarksUpdated(hostId: string) {
  window.dispatchEvent(new CustomEvent(BROWSER_BOOKMARKS_UPDATED, { detail: { hostId } }));
}

export function normalizeBookmarkUrl(u?: string): string {
  const s = (u ?? '').trim();
  if (!s) return '';
  try {
    const parsed = new URL(s);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return s;
    parsed.hash = '';
    return parsed.href;
  } catch {
    return s;
  }
}

export function findMatchingBookmark(bookmarks: BrowserBookmark[], url: string): BrowserBookmark | undefined {
  const target = normalizeBookmarkUrl(url);
  if (!target) return undefined;
  return bookmarks.find((b) => b.kind === 'bookmark' && normalizeBookmarkUrl(b.url) === target);
}

function safeHost(u?: string): string {
  if (!u) return '';
  try {
    return new URL(u).hostname;
  } catch {
    return '';
  }
}

function faviconMeta(url?: string): { letter: string; tone: number } {
  const host = safeHost(url).replace(/^www\./i, '');
  const ch = (host[0] || 'W').toUpperCase();
  let sum = 0;
  for (let i = 0; i < host.length; i++) sum = (sum * 31 + host.charCodeAt(i)) % 6;
  return { letter: /[A-Z0-9]/.test(ch) ? ch : 'W', tone: sum };
}

function sortBookmarks(list: BrowserBookmark[]): BrowserBookmark[] {
  return [...list].sort((a, b) => a.position - b.position || a.createdAt - b.createdAt || a.id.localeCompare(b.id));
}

export interface BookmarkPopoverState {
  bookmark: BrowserBookmark;
  isNew: boolean;
}

export function BookmarkStarPopover({
  open,
  state,
  anchorRef,
  hostId,
  bookmarks,
  onClose,
  onSaved,
  onDeleted,
  onFolderCreated,
}: {
  open: boolean;
  state: BookmarkPopoverState | null;
  anchorRef: RefObject<HTMLElement | null>;
  hostId: string;
  bookmarks: BrowserBookmark[];
  onClose: () => void;
  onSaved: (bm: BrowserBookmark) => void;
  onDeleted: (id: string) => void;
  onFolderCreated: (folder: BrowserBookmark) => void;
}) {
  useLang();
  useBack(open, onClose);

  const popRef = useRef<HTMLDivElement>(null);
  const popStyle = useAnchoredPopover(open && !!state, anchorRef, popRef, { align: 'right', gap: 6 });
  const [title, setTitle] = useState('');
  const [url, setUrl] = useState('');
  const [parentId, setParentId] = useState('');
  const [saving, setSaving] = useState(false);
  const [creatingFolder, setCreatingFolder] = useState(false);
  const [newFolderName, setNewFolderName] = useState('');
  const titleInputRef = useRef<HTMLInputElement>(null);

  const folders = useMemo(
    () => sortBookmarks(bookmarks.filter((b) => b.kind === 'folder')),
    [bookmarks],
  );

  useEffect(() => {
    if (!open || !state) return;
    setTitle(state.bookmark.title);
    setUrl(state.bookmark.url ?? '');
    setParentId(state.bookmark.parentId ?? '');
    setCreatingFolder(false);
    setNewFolderName('');
    requestAnimationFrame(() => titleInputRef.current?.select());
  }, [open, state?.bookmark.id]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as HTMLElement | null;
      if (!target) return;
      if (popRef.current?.contains(target) || anchorRef.current?.contains(target)) return;
      if (target.closest('.modal-bg, .dlg-bg, .ctx-menu, .ctx-scrim')) return;
      onClose();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [open, anchorRef, onClose]);

  if (!open || !state) return null;

  const isFolder = state.bookmark.kind === 'folder';

  const createInlineFolder = async () => {
    const clean = newFolderName.trim();
    if (!clean || saving) return;
    setSaving(true);
    try {
      const created = await rpc<BrowserBookmark>(hostId, 'browser.bookmarks.create', {
        kind: 'folder',
        title: clean,
      });
      onFolderCreated(created);
      notifyBrowserBookmarksUpdated(hostId);
      setParentId(created.id);
      setCreatingFolder(false);
      setNewFolderName('');
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  };

  const handleSave = async (e?: React.FormEvent) => {
    e?.preventDefault();
    if (creatingFolder && newFolderName.trim()) {
      await createInlineFolder();
      return;
    }
    const cleanTitle = title.trim();
    const cleanUrl = url.trim();
    if (!cleanTitle) {
      toast(t('bookmarkTitleRequired'));
      return;
    }
    if (!isFolder && !(cleanUrl.startsWith('http://') || cleanUrl.startsWith('https://'))) {
      toast(t('bookmarkInvalidUrl'));
      return;
    }
    setSaving(true);
    try {
      const updated = await rpc<BrowserBookmark>(hostId, 'browser.bookmarks.update', {
        id: state.bookmark.id,
        title: cleanTitle,
        ...(isFolder ? {} : { url: cleanUrl }),
        parentId: parentId || '',
      });
      onSaved(updated);
      notifyBrowserBookmarksUpdated(hostId);
      toast(t('bookmarkSavedToast'));
      onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  };

  const handleRemove = async () => {
    setSaving(true);
    try {
      await rpc(hostId, 'browser.bookmarks.delete', { id: state.bookmark.id });
      onDeleted(state.bookmark.id);
      notifyBrowserBookmarksUpdated(hostId);
      toast(t('bookmarkRemovedToast'));
      onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  };

  return createPortal(
    <div
      ref={popRef}
      className="pop bs-bm-pop"
      role="dialog"
      aria-label={state.isNew ? t('bookmarkAddedTitle') : t('bookmarkEditTitle')}
      style={popStyle}
    >
      <div className="bs-bm-pop-head">
        <div className="bs-bm-pop-title-row">
          <Icon name="star" size={14} />
          <span className="bs-bm-pop-title">
            {state.isNew ? t('bookmarkAddedTitle') : isFolder ? t('bookmarkEditFolderTitle') : t('bookmarkEditTitle')}
          </span>
        </div>
        <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
          <Icon name="x" size={13} />
        </button>
      </div>

      <form className="bs-bm-pop-form" onSubmit={(e) => void handleSave(e)}>
        <label className="bs-bm-field">
          <span className="bs-bm-field-label">{t('bookmarkFieldTitle')}</span>
          <input
            ref={titleInputRef}
            className="bs-bm-input"
            value={title}
            onChange={(e) => setTitle(e.target.value)}
            placeholder={t('bookmarkTitlePlaceholder')}
          />
        </label>

        {!isFolder && (
          <label className="bs-bm-field">
            <span className="bs-bm-field-label">{t('bookmarkFieldUrl')}</span>
            <input
              className="bs-bm-input mono"
              value={url}
              onChange={(e) => setUrl(e.target.value)}
              placeholder={t('bookmarkUrlPlaceholder')}
            />
          </label>
        )}

        {!isFolder && (
          <div className="bs-bm-field">
            <span className="bs-bm-field-label">{t('bookmarkFieldFolder')}</span>
            <div className="bs-bm-folder-row">
              {!creatingFolder ? (
                <>
                  <select
                    className="bs-bm-input bs-bm-select"
                    value={parentId}
                    onChange={(e) => setParentId(e.target.value)}
                  >
                    <option value="">{t('bookmarkRootBar')}</option>
                    {folders.map((f) => (
                      <option key={f.id} value={f.id}>
                        {f.title}
                      </option>
                    ))}
                  </select>
                  <button
                    type="button"
                    className="btn small"
                    title={t('bookmarkNewFolder')}
                    onClick={() => setCreatingFolder(true)}
                  >
                    <Icon name="new-folder" size={13} />
                  </button>
                </>
              ) : (
                <>
                  <input
                    className="bs-bm-input"
                    value={newFolderName}
                    onChange={(e) => setNewFolderName(e.target.value)}
                    placeholder={t('bookmarkNewFolderPlaceholder')}
                    autoFocus
                    onKeyDown={(e) => {
                      if (e.key === 'Escape') {
                        e.stopPropagation();
                        setCreatingFolder(false);
                      }
                    }}
                  />
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('bookmarkCreateFolderConfirm')}
                    disabled={saving || !newFolderName.trim()}
                    onClick={() => void createInlineFolder()}
                  >
                    <Icon name="check" size={13} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('close')}
                    onClick={() => setCreatingFolder(false)}
                  >
                    <Icon name="x" size={13} />
                  </button>
                </>
              )}
            </div>
          </div>
        )}

        <div className="bs-bm-global-note muted tiny">
          <Icon name="globe" size={11} />
          <span>{t('bookmarkGlobalHint')}</span>
        </div>

        <div className="bs-bm-pop-foot">
          <button
            type="button"
            className="btn small danger"
            disabled={saving}
            onClick={() => void handleRemove()}
          >
            {t('bookmarkRemoveBtn')}
          </button>
          <span className="grow" />
          <button type="submit" className="btn small primary" disabled={saving}>
            {t('bookmarkDoneBtn')}
          </button>
        </div>
      </form>
    </div>,
    document.body,
  );
}

export function BrowserBookmarksBar({
  bookmarks,
  visible,
  activeUrl,
  activeTitle,
  hostId,
  onOpenUrl,
  onOpenNewTab,
  onEditBookmark,
  onBookmarksChanged,
  onHideBar,
}: {
  bookmarks: BrowserBookmark[];
  visible: boolean;
  activeUrl: string;
  activeTitle: string;
  hostId: string;
  onOpenUrl: (url: string) => void;
  onOpenNewTab: (url: string) => void;
  onEditBookmark: (bookmark: BrowserBookmark) => void;
  onBookmarksChanged: () => void;
  onHideBar: () => void;
}) {
  useLang();
  const barRef = useRef<HTMLDivElement>(null);
  const measureRef = useRef<HTMLDivElement>(null);
  const folderBtnRefs = useRef(new Map<string, HTMLButtonElement>());
  const folderPopRef = useRef<HTMLDivElement>(null);
  const overflowBtnRef = useRef<HTMLButtonElement>(null);
  const overflowPopRef = useRef<HTMLDivElement>(null);
  const [openFolderId, setOpenFolderId] = useState<string | null>(null);
  const [overflowOpen, setOverflowOpen] = useState(false);
  const [expandedOverflowFolderId, setExpandedOverflowFolderId] = useState<string | null>(null);
  const [visibleCount, setVisibleCount] = useState<number>(bookmarks.length);

  const closeMenus = useCallback(() => {
    setOpenFolderId(null);
    setOverflowOpen(false);
    setExpandedOverflowFolderId(null);
  }, []);

  const topItems = useMemo(
    () => sortBookmarks(bookmarks.filter((b) => !b.parentId)),
    [bookmarks],
  );

  const visibleItems = topItems.slice(0, visibleCount);
  const overflowItems = topItems.slice(visibleCount);
  const openFolderItem =
    visible && openFolderId ? visibleItems.find((x) => x.kind === 'folder' && x.id === openFolderId) ?? null : null;
  const showOverflowPop = visible && overflowOpen && overflowItems.length > 0;
  const anyMenuOpen = openFolderItem !== null || showOverflowPop;
  useBack(anyMenuOpen, closeMenus);

  // Clear stale folder/overflow menu state whenever the bar hides or responsive reflow moves/empties the anchor.
  useEffect(() => {
    if (!visible) {
      if (openFolderId !== null || overflowOpen || expandedOverflowFolderId !== null) closeMenus();
      return;
    }
    if (openFolderId !== null && !openFolderItem) {
      setOpenFolderId(null);
    }
    if (overflowOpen && overflowItems.length === 0) {
      setOverflowOpen(false);
      setExpandedOverflowFolderId(null);
    }
  }, [visible, openFolderId, openFolderItem, overflowOpen, overflowItems.length, expandedOverflowFolderId, closeMenus]);

  const childrenMap = useMemo(() => {
    const map = new Map<string, BrowserBookmark[]>();
    for (const b of sortBookmarks(bookmarks)) {
      if (!b.parentId) continue;
      const list = map.get(b.parentId) ?? [];
      list.push(b);
      map.set(b.parentId, list);
    }
    return map;
  }, [bookmarks]);

  const recomputeVisible = useCallback(() => {
    const bar = barRef.current;
    const measure = measureRef.current;
    if (!bar || !measure) {
      setVisibleCount(topItems.length);
      return;
    }
    const barW = bar.clientWidth;
    if (barW <= 0) {
      setVisibleCount(topItems.length);
      return;
    }
    const nodes = measure.querySelectorAll<HTMLElement>('[data-bm-measure]');
    // Reserve horizontal padding + space for overflow chevron when needed
    const padReserve = 24;
    const overflowBtnW = 30;
    let totalW = 0;
    const widths: number[] = [];
    nodes.forEach((n) => {
      const w = Math.ceil(n.getBoundingClientRect().width) + 2;
      widths.push(w);
      totalW += w;
    });
    if (totalW <= barW - padReserve) {
      setVisibleCount(topItems.length);
      return;
    }
    let acc = 0;
    let fit = 0;
    const budget = Math.max(60, barW - padReserve - overflowBtnW);
    for (const w of widths) {
      if (fit > 0 && acc + w > budget) break;
      acc += w;
      fit++;
    }
    setVisibleCount(Math.max(0, fit));
  }, [topItems]);

  useLayoutEffect(() => {
    if (!visible) return;
    recomputeVisible();
  }, [visible, recomputeVisible]);

  useEffect(() => {
    if (!visible || !barRef.current) return;
    const ro = new ResizeObserver(() => recomputeVisible());
    ro.observe(barRef.current);
    return () => ro.disconnect();
  }, [visible, recomputeVisible]);

  useEffect(() => {
    if (!anyMenuOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as HTMLElement | null;
      if (!target) return;
      if (target.closest('.bs-bm-chip-wrap, .bs-bm-overflow-wrap, .bs-bm-folder-pop, .modal-bg, .dlg-bg, .ctx-menu, .ctx-scrim')) return;
      closeMenus();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        closeMenus();
      }
    };
    const onBlur = () => closeMenus();
    document.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('blur', onBlur);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('blur', onBlur);
    };
  }, [anyMenuOpen, closeMenus]);

  const canBookmarkActive = activeUrl.startsWith('http://') || activeUrl.startsWith('https://');

  const createFolder = async () => {
    const title = await askText({
      title: t('bookmarkNewFolderTitle'),
      label: t('bookmarkFieldTitle'),
      placeholder: t('bookmarkNewFolderPlaceholder'),
    });
    const clean = title?.trim();
    if (!clean) return;
    try {
      await rpc(hostId, 'browser.bookmarks.create', { kind: 'folder', title: clean });
      notifyBrowserBookmarksUpdated(hostId);
      onBookmarksChanged();
      toast(t('bookmarkFolderCreatedToast', { title: clean }));
    } catch (e) {
      errorToast(e);
    }
  };

  const addCurrentPageTo = async (folderId?: string, folderName?: string) => {
    if (!canBookmarkActive) {
      toast(t('bookmarkEmptyUrl'));
      return;
    }
    try {
      await rpc(hostId, 'browser.bookmarks.create', {
        kind: 'bookmark',
        title: activeTitle || safeHost(activeUrl) || activeUrl,
        url: activeUrl,
        ...(folderId ? { parentId: folderId } : {}),
      });
      notifyBrowserBookmarksUpdated(hostId);
      onBookmarksChanged();
      toast(
        folderName
          ? t('bookmarkAddedToFolderToast', { folder: folderName })
          : t('bookmarkSavedToast'),
      );
    } catch (e) {
      errorToast(e);
    }
  };

  const deleteBookmarkItem = async (item: BrowserBookmark) => {
    if (item.kind === 'folder') {
      const count = (childrenMap.get(item.id) ?? []).length;
      if (count > 0) {
        const ok = await askConfirm({
          title: t('bookmarkDeleteFolderConfirmTitle', { title: item.title }),
          message: t('bookmarkDeleteFolderConfirmMsg', { count }),
          okText: t('bookmarkRemoveBtn'),
          danger: true,
        });
        if (!ok) return;
      }
    }
    try {
      await rpc(hostId, 'browser.bookmarks.delete', { id: item.id });
      if (openFolderId === item.id) setOpenFolderId(null);
      notifyBrowserBookmarksUpdated(hostId);
      onBookmarksChanged();
      toast(t('bookmarkRemovedToast'));
    } catch (e) {
      errorToast(e);
    }
  };

  const renameFolderItem = async (folder: BrowserBookmark) => {
    const next = await askText({
      title: t('bookmarkEditFolderTitle'),
      label: t('bookmarkFieldTitle'),
      value: folder.title,
    });
    const clean = next?.trim();
    if (!clean || clean === folder.title) return;
    try {
      await rpc(hostId, 'browser.bookmarks.update', { id: folder.id, title: clean });
      notifyBrowserBookmarksUpdated(hostId);
      onBookmarksChanged();
    } catch (e) {
      errorToast(e);
    }
  };

  const openBookmarkContextMenu = (e: React.MouseEvent, item: BrowserBookmark) => {
    e.stopPropagation();
    if (item.kind === 'folder') {
      openMenu(e, [
        {
          label: t('bookmarkAddCurrentToFolder'),
          icon: 'plus',
          disabled: !canBookmarkActive,
          run: () => void addCurrentPageTo(item.id, item.title),
        },
        {
          label: t('bookmarkRenameFolder'),
          icon: 'edit',
          run: () => void renameFolderItem(item),
        },
        '-',
        {
          label: t('bookmarkDeleteFolder'),
          icon: 'trash',
          danger: true,
          run: () => void deleteBookmarkItem(item),
        },
      ]);
      return;
    }
    openMenu(e, [
      {
        label: t('bookmarkOpenMenu'),
        icon: 'external',
        run: () => {
          closeMenus();
          if (item.url) onOpenUrl(item.url);
        },
      },
      {
        label: t('bookmarkOpenNewTabMenu'),
        icon: 'plus',
        run: () => {
          closeMenus();
          if (item.url) onOpenNewTab(item.url);
        },
      },
      {
        label: t('bookmarkCopyUrlMenu'),
        icon: 'copy',
        run: () => {
          if (item.url) void writeClipboard(item.url).then(() => toast(t('bookmarkCopiedToast')));
        },
      },
      '-',
      {
        label: t('bookmarkEditMenu'),
        icon: 'edit',
        run: () => {
          closeMenus();
          onEditBookmark(item);
        },
      },
      {
        label: t('bookmarkRemoveBtn'),
        icon: 'trash',
        danger: true,
        run: () => void deleteBookmarkItem(item),
      },
    ]);
  };

  const openBarContextMenu = (e: React.MouseEvent) => {
    if ((e.target as HTMLElement | null)?.closest('.bs-bm-chip, .bs-bm-folder-pop, .bs-bm-overflow-btn')) return;
    openMenu(e, [
      {
        label: t('bookmarkAddCurrentHere'),
        icon: 'star',
        disabled: !canBookmarkActive,
        run: () => void addCurrentPageTo(),
      },
      {
        label: t('bookmarkNewFolder'),
        icon: 'new-folder',
        run: () => void createFolder(),
      },
      '-',
      {
        label: t('hideBookmarksBar'),
        icon: 'x',
        run: onHideBar,
      },
    ]);
  };

  const getOpenFolderAnchor = useCallback(
    () => (openFolderItem ? folderBtnRefs.current.get(openFolderItem.id) ?? null : null),
    [openFolderItem],
  );
  const folderPopStyle = useAnchoredPopover(openFolderItem !== null, getOpenFolderAnchor, folderPopRef, {
    align: 'left',
    gap: 4,
    anchorKey: openFolderItem?.id ?? null,
  });
  const overflowPopStyle = useAnchoredPopover(showOverflowPop, overflowBtnRef, overflowPopRef, {
    align: 'right',
    gap: 4,
  });

  if (!visible) return null;

  return (
    <div
      ref={barRef}
      className="bs-bm-bar"
      role="navigation"
      aria-label={t('bookmarksBarAria')}
      onContextMenu={openBarContextMenu}
    >
      {/* Hidden offscreen row solely for measuring exact natural chip widths */}
      <div ref={measureRef} className="bs-bm-measure" aria-hidden="true">
        {topItems.map((item) => (
          <span key={item.id} data-bm-measure={item.id} className={`bs-bm-chip ${item.kind === 'folder' ? 'folder' : ''}`}>
            {item.kind === 'folder' ? (
              <>
                <Icon name="folder" size={13} />
                <span className="bs-bm-chip-label">{item.title}</span>
                <Icon name="down" size={11} />
              </>
            ) : (
              <>
                <span className="bs-bm-favicon" />
                <span className="bs-bm-chip-label">{item.title}</span>
              </>
            )}
          </span>
        ))}
      </div>

      {topItems.length === 0 ? (
        <div className="bs-bm-empty-hint">
          <Icon name="star" size={12} />
          <span className="truncate">{t('bookmarkBarEmptyHint')}</span>
          <span className="grow" />
          <button type="button" className="bs-bm-add-btn" onClick={() => void createFolder()}>
            <Icon name="new-folder" size={12} />
            <span>{t('bookmarkNewFolder')}</span>
          </button>
        </div>
      ) : (
        <>
          <div className="bs-bm-track">
            {visibleItems.map((item) => {
              if (item.kind === 'folder') {
                const isOpen = openFolderId === item.id;
                return (
                  <div key={item.id} className="bs-bm-chip-wrap">
                    <button
                      ref={(node) => {
                        if (node) folderBtnRefs.current.set(item.id, node);
                        else folderBtnRefs.current.delete(item.id);
                      }}
                      type="button"
                      className={`bs-bm-chip folder ${isOpen ? 'open' : ''}`}
                      title={item.title}
                      aria-expanded={isOpen}
                      onClick={() => {
                        setOverflowOpen(false);
                        setOpenFolderId((cur) => (cur === item.id ? null : item.id));
                      }}
                      onContextMenu={(e) => openBookmarkContextMenu(e, item)}
                    >
                      <Icon name="folder" size={13} />
                      <span className="bs-bm-chip-label">{item.title}</span>
                      <Icon name="down" size={11} />
                    </button>
                  </div>
                );
              }

              const fav = faviconMeta(item.url);
              return (
                <button
                  key={item.id}
                  type="button"
                  className="bs-bm-chip"
                  title={`${item.title}\n${item.url ?? ''}`}
                  onClick={(e) => {
                    closeMenus();
                    if (!item.url) return;
                    if (isPrimaryMod(e)) {
                      e.preventDefault();
                      onOpenNewTab(item.url);
                    } else {
                      onOpenUrl(item.url);
                    }
                  }}
                  onAuxClick={(e) => {
                    if (e.button === 1 && item.url) {
                      e.preventDefault();
                      closeMenus();
                      onOpenNewTab(item.url);
                    }
                  }}
                  onContextMenu={(e) => openBookmarkContextMenu(e, item)}
                >
                  <span className={`bs-bm-favicon tone-${fav.tone}`} aria-hidden="true">
                    {fav.letter}
                  </span>
                  <span className="bs-bm-chip-label">{item.title}</span>
                </button>
              );
            })}
          </div>

          {overflowItems.length > 0 && (
            <div className="bs-bm-overflow-wrap">
              <button
                ref={overflowBtnRef}
                type="button"
                className={`bs-bm-overflow-btn ${overflowOpen ? 'open' : ''}`}
                title={t('bookmarksOverflowTitle')}
                aria-expanded={overflowOpen}
                onClick={() => {
                  setOpenFolderId(null);
                  setOverflowOpen((v) => !v);
                }}
              >
                <span className="bs-bm-chev" aria-hidden="true" />
              </button>
            </div>
          )}

          {openFolderItem &&
            createPortal(
              <div
                ref={folderPopRef}
                className="pop bs-bm-folder-pop"
                role="menu"
                aria-label={openFolderItem.title}
                style={folderPopStyle}
              >
                <div className="bs-bm-folder-head">
                  <Icon name="folder" size={12} />
                  <span className="truncate">{openFolderItem.title}</span>
                  <span className="grow" />
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('bookmarkRenameFolder')}
                    onClick={() => {
                      closeMenus();
                      void renameFolderItem(openFolderItem);
                    }}
                  >
                    <Icon name="edit" size={12} />
                  </button>
                </div>
                <div className="bs-bm-folder-list">
                  {(childrenMap.get(openFolderItem.id) ?? []).length === 0 ? (
                    <div className="bs-bm-folder-empty muted tiny">{t('bookmarkFolderEmpty')}</div>
                  ) : (
                    (childrenMap.get(openFolderItem.id) ?? []).map((child) => {
                      const fav = faviconMeta(child.url);
                      return (
                        <button
                          key={child.id}
                          type="button"
                          className="bs-bm-menu-item"
                          title={child.url || child.title}
                          onClick={(e) => {
                            closeMenus();
                            if (!child.url) return;
                            if (isPrimaryMod(e)) {
                              e.preventDefault();
                              onOpenNewTab(child.url);
                            } else {
                              onOpenUrl(child.url);
                            }
                          }}
                          onAuxClick={(e) => {
                            if (e.button === 1 && child.url) {
                              e.preventDefault();
                              closeMenus();
                              onOpenNewTab(child.url);
                            }
                          }}
                          onContextMenu={(e) => openBookmarkContextMenu(e, child)}
                        >
                          <span className={`bs-bm-favicon tone-${fav.tone}`} aria-hidden="true">
                            {fav.letter}
                          </span>
                          <span className="bs-bm-menu-label truncate">{child.title}</span>
                        </button>
                      );
                    })
                  )}
                </div>
                <div className="bs-bm-folder-foot">
                  <button
                    type="button"
                    className="bs-bm-menu-item add"
                    disabled={!canBookmarkActive}
                    onClick={() => {
                      closeMenus();
                      void addCurrentPageTo(openFolderItem.id, openFolderItem.title);
                    }}
                  >
                    <Icon name="plus" size={12} />
                    <span className="truncate">{t('bookmarkAddCurrentToFolder')}</span>
                  </button>
                </div>
              </div>,
              document.body,
            )}

          {showOverflowPop &&
            createPortal(
              <div
                ref={overflowPopRef}
                className="pop bs-bm-folder-pop bs-bm-overflow-pop"
                role="menu"
                aria-label={t('bookmarksOverflowTitle')}
                style={overflowPopStyle}
              >
                <div className="bs-bm-folder-list">
                  {overflowItems.map((item) => {
                    if (item.kind === 'folder') {
                      const expanded = expandedOverflowFolderId === item.id;
                      const children = childrenMap.get(item.id) ?? [];
                      return (
                        <div key={item.id} className="bs-bm-ov-group">
                          <button
                            type="button"
                            className="bs-bm-menu-item"
                            onClick={() => setExpandedOverflowFolderId((cur) => (cur === item.id ? null : item.id))}
                            onContextMenu={(e) => openBookmarkContextMenu(e, item)}
                          >
                            <Icon name="folder" size={13} />
                            <span className="bs-bm-menu-label truncate">{item.title}</span>
                            <Icon name={expanded ? 'down' : 'chevron'} size={11} />
                          </button>
                          {expanded && (
                            <div className="bs-bm-ov-children">
                              {children.length === 0 ? (
                                <div className="bs-bm-folder-empty muted tiny">{t('bookmarkFolderEmpty')}</div>
                              ) : (
                                children.map((child) => {
                                  const fav = faviconMeta(child.url);
                                  return (
                                    <button
                                      key={child.id}
                                      type="button"
                                      className="bs-bm-menu-item nested"
                                      title={child.url || child.title}
                                      onClick={(e) => {
                                        closeMenus();
                                        if (!child.url) return;
                                        if (isPrimaryMod(e)) {
                                          e.preventDefault();
                                          onOpenNewTab(child.url);
                                        } else {
                                          onOpenUrl(child.url);
                                        }
                                      }}
                                      onAuxClick={(e) => {
                                        if (e.button === 1 && child.url) {
                                          e.preventDefault();
                                          closeMenus();
                                          onOpenNewTab(child.url);
                                        }
                                      }}
                                      onContextMenu={(e) => openBookmarkContextMenu(e, child)}
                                    >
                                      <span className={`bs-bm-favicon tone-${fav.tone}`} aria-hidden="true">
                                        {fav.letter}
                                      </span>
                                      <span className="bs-bm-menu-label truncate">{child.title}</span>
                                    </button>
                                  );
                                })
                              )}
                            </div>
                          )}
                        </div>
                      );
                    }

                    const fav = faviconMeta(item.url);
                    return (
                      <button
                        key={item.id}
                        type="button"
                        className="bs-bm-menu-item"
                        title={item.url || item.title}
                        onClick={(e) => {
                          closeMenus();
                          if (!item.url) return;
                          if (isPrimaryMod(e)) {
                            e.preventDefault();
                            onOpenNewTab(item.url);
                          } else {
                            onOpenUrl(item.url);
                          }
                        }}
                        onAuxClick={(e) => {
                          if (e.button === 1 && item.url) {
                            e.preventDefault();
                            closeMenus();
                            onOpenNewTab(item.url);
                          }
                        }}
                        onContextMenu={(e) => openBookmarkContextMenu(e, item)}
                      >
                        <span className={`bs-bm-favicon tone-${fav.tone}`} aria-hidden="true">
                          {fav.letter}
                        </span>
                        <span className="bs-bm-menu-label truncate">{item.title}</span>
                      </button>
                    );
                  })}
                </div>
              </div>,
              document.body,
            )}
        </>
      )}
    </div>
  );
}
