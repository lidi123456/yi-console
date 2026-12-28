// Scrollable top tab bar for NotesView, matching FilePanel's TabBar overflow & scroll ergonomics:
// horizontal wheel scrolling, auto-revealing active tab on switch/resize, edge fades,
// always-visible `+` button outside the scroller, and an overflow dropdown listing all open tabs.

import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { getT, useLang } from '../../i18n';
import type { NoteMeta } from '../../notes';
import { Icon } from '../Icon';
import { openMenu } from '../Overlay';
import { deriveDraftTabTitle, draftUntitledLabel, type NoteDraft } from './noteDrafts';
import {
  GRAPH_TAB_PATH,
  computeActiveTabScrollLeft,
  isVirtualNoteTab,
  measureTabStripOverflow,
  parsePdfTabPath,
  type NoteTab,
  type TabStripOverflowState,
} from './noteWorkspace';

const t = getT('notes');

export interface NoteTabBarProps {
  tabs: NoteTab[];
  activeTabPath: string | null;
  draftById: Map<string, NoteDraft>;
  noteByPath: Map<string, NoteMeta>;
  onSelectTab: (path: string) => void;
  onCloseTab: (path: string) => void;
  onTabContextMenu: (e: React.MouseEvent, tab: NoteTab) => void;
  onNewTab: () => void;
  onNewTabContextMenu?: (e: React.MouseEvent<HTMLElement>) => void;
  rightControls: ReactNode;
}

export function NoteTabBar({
  tabs,
  activeTabPath,
  draftById,
  noteByPath,
  onSelectTab,
  onCloseTab,
  onTabContextMenu,
  onNewTab,
  onNewTabContextMenu,
  rightControls,
}: NoteTabBarProps) {
  useLang();
  const barRef = useRef<HTMLDivElement>(null);
  const stripRef = useRef<HTMLDivElement>(null);
  const [overflowState, setOverflowState] = useState<TabStripOverflowState>({
    overflow: false,
    moreLeft: false,
    moreRight: false,
  });

  const untitledLabels = {
    markdown: t('draftUntitledPrefix'),
    notebook: t('newNotebookTitle'),
    html: t('newHtmlTitle'),
    canvas: t('newCanvasTitle'),
  };

  const resolvedTabs = tabs.map((tab) => {
    const isGraphTab = tab.path === GRAPH_TAB_PATH;
    const pdfRelPath = parsePdfTabPath(tab.path);
    const isPdfTab = Boolean(pdfRelPath);
    const isVirtual = isVirtualNoteTab(tab.path);
    const draft = isVirtual ? undefined : draftById.get(tab.path);
    const isDraftTab = Boolean(draft);
    const meta = isDraftTab || isVirtual ? undefined : noteByPath.get(tab.path);
    const title = isGraphTab
      ? t('graphGlobalTitle')
      : pdfRelPath
        ? pdfRelPath.split('/').pop() || pdfRelPath
        : draft
          ? deriveDraftTabTitle(draft, draftUntitledLabel(draft.docKind, untitledLabels))
          : meta?.title ??
            tab.path
              .split('/')
              .pop()
              ?.replace(/\.(?:md|ipynb|html?|canvas)$/i, '') ??
            tab.path;
    const tabIsNotebook =
      !isVirtual &&
      (draft?.docKind === 'notebook' || meta?.docKind === 'notebook' || tab.path.toLowerCase().endsWith('.ipynb'));
    const tabIsHtml =
      !isVirtual &&
      !tabIsNotebook &&
      (draft?.docKind === 'html' || meta?.docKind === 'html' || /\.html?$/i.test(tab.path));
    const tabIsCanvas =
      !isVirtual &&
      !tabIsNotebook &&
      !tabIsHtml &&
      (draft?.docKind === 'canvas' || meta?.docKind === 'canvas' || /\.canvas$/i.test(tab.path));
    return { tab, isDraftTab, isGraphTab, isPdfTab, pdfRelPath, meta, title, tabIsNotebook, tabIsHtml, tabIsCanvas };
  });
  const titlesSignature = resolvedTabs.map((r) => `${r.tab.path}:${r.tab.pinned ? 1 : 0}:${r.title}`).join('\0');

  const measureTabs = useCallback(() => {
    const el = stripRef.current;
    const next: TabStripOverflowState = el
      ? measureTabStripOverflow(el.scrollLeft, el.clientWidth, el.scrollWidth)
      : { overflow: false, moreLeft: false, moreRight: false };
    setOverflowState((prev) =>
      prev.overflow === next.overflow && prev.moreLeft === next.moreLeft && prev.moreRight === next.moreRight
        ? prev
        : next,
    );
  }, []);

  // Scroll the active tab into view by mutating only the strip's scrollLeft (never outer scroll containers)
  const revealActiveTab = useCallback(() => {
    const bar = stripRef.current;
    const tab = bar?.querySelector<HTMLElement>('.ne-tab.active');
    if (!bar || !tab) return;
    const b = bar.getBoundingClientRect();
    const r = tab.getBoundingClientRect();
    const tabLeft = r.left - b.left + bar.scrollLeft;
    const nextScrollLeft = computeActiveTabScrollLeft({
      scrollLeft: bar.scrollLeft,
      clientWidth: bar.clientWidth,
      scrollWidth: bar.scrollWidth,
      tabLeft,
      tabWidth: r.width,
    });
    if (Math.abs(nextScrollLeft - bar.scrollLeft) > 0.5) {
      bar.scrollLeft = nextScrollLeft;
    }
  }, []);

  useEffect(() => {
    const bar = barRef.current;
    const strip = stripRef.current;
    if (!bar || !strip || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      revealActiveTab();
      measureTabs();
    });
    ro.observe(bar);
    ro.observe(strip);
    return () => ro.disconnect();
  }, [revealActiveTab, measureTabs]);

  useLayoutEffect(() => {
    revealActiveTab();
    measureTabs();
  }, [activeTabPath, titlesSignature, overflowState.overflow, revealActiveTab, measureTabs]);

  const openAllTabsMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.right - 260, clientY: r.bottom + 4 },
      [...resolvedTabs].reverse().map(({ tab, isDraftTab, isGraphTab, isPdfTab, pdfRelPath, meta, title, tabIsNotebook, tabIsHtml, tabIsCanvas }) => ({
        label: title,
        icon: tab.pinned ? 'pin' : isGraphTab ? 'graph' : isPdfTab ? 'file' : tabIsCanvas ? 'layers' : tabIsNotebook ? 'code' : tabIsHtml ? 'globe' : 'note',
        hint: isDraftTab
          ? t('draftUnsaved')
          : pdfRelPath
            ? pdfRelPath.includes('/')
              ? pdfRelPath.slice(0, pdfRelPath.lastIndexOf('/'))
              : t('docKindPdf')
            : meta?.folder || undefined,
        active: tab.path === activeTabPath,
        run: () => {
          onSelectTab(tab.path);
          if (tab.path === activeTabPath) {
            revealActiveTab();
            measureTabs();
          }
        },
      })),
    );
  };

  const stripCls = [
    'ne-tabs-strip',
    overflowState.overflow ? 'is-overflow' : '',
    overflowState.moreLeft ? 'fade-l' : '',
    overflowState.moreRight ? 'fade-r' : '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <div
      ref={barRef}
      className="ne-tabs-bar"
      onDoubleClick={(e) => {
        if (e.target === e.currentTarget) onNewTab();
      }}
    >
      <div
        ref={stripRef}
        className={stripCls}
        role="tablist"
        aria-label={t('openTabs')}
        onScroll={measureTabs}
        // Like VS Code and FilePanel: vertical wheel scrolling scrolls the tab strip horizontally
        onWheel={(e) => {
          if (Math.abs(e.deltaY) > Math.abs(e.deltaX)) {
            e.currentTarget.scrollLeft += e.deltaY;
          }
        }}
        onDoubleClick={(e) => {
          if (e.target === e.currentTarget) onNewTab();
        }}
      >
        {resolvedTabs.map(({ tab, isDraftTab, isGraphTab, isPdfTab, pdfRelPath, title, tabIsNotebook, tabIsHtml, tabIsCanvas }) => {
          const isTabActive = tab.path === activeTabPath;
          return (
            <div
              key={tab.path}
              role="tab"
              aria-selected={isTabActive}
              className={`ne-tab${isTabActive ? ' active' : ''}${tab.pinned ? ' pinned' : ''}${isDraftTab ? ' is-draft' : ''}${isGraphTab ? ' is-graph-tab' : ''}${isPdfTab ? ' is-pdf-tab' : ''}${tabIsCanvas ? ' is-canvas-tab' : ''}${tabIsHtml ? ' is-html-tab' : ''}${tabIsNotebook ? ' is-nb-tab' : ''}`}
              title={isGraphTab ? title : pdfRelPath ? pdfRelPath : isDraftTab ? `${title} (${t('draftUnsaved')})` : tab.path}
              onClick={() => onSelectTab(tab.path)}
              onAuxClick={(e) => {
                if (e.button === 1 && !tab.pinned) {
                  e.preventDefault();
                  onCloseTab(tab.path);
                }
              }}
              onContextMenu={(e) => onTabContextMenu(e, tab)}
            >
              {tab.pinned && (
                <span className="ne-tab-pin">
                  <Icon name="pin" size={10} />
                </span>
              )}
              {isDraftTab && <span className="ne-tab-dirty-dot" aria-hidden="true" />}
              {(isGraphTab || isPdfTab || tabIsCanvas || tabIsHtml || tabIsNotebook) && (
                <span className="ne-tab-doc-ic" aria-hidden="true">
                  <Icon name={isGraphTab ? 'graph' : isPdfTab ? 'file' : tabIsCanvas ? 'layers' : tabIsHtml ? 'globe' : 'code'} size={12} />
                </span>
              )}
              <span className="ne-tab-title truncate">{title}</span>
              {!tab.pinned && (
                <button
                  type="button"
                  className="ne-tab-x"
                  title={t('tabClose')}
                  aria-label={t('tabClose')}
                  onClick={(e) => {
                    e.stopPropagation();
                    onCloseTab(tab.path);
                  }}
                >
                  <Icon name="x" size={11} />
                </button>
              )}
            </div>
          );
        })}
      </div>

      <button
        type="button"
        className="icon-btn ne-tab-add"
        title={onNewTabContextMenu ? t('newNoteOrMenuHint') : t('newNote')}
        aria-label={t('newNote')}
        onClick={onNewTab}
        onContextMenu={onNewTabContextMenu}
      >
        <Icon name="plus" size={14} />
      </button>

      {overflowState.overflow && (
        <button
          type="button"
          className="icon-btn ne-tabs-more"
          title={t('allOpenTabs', { length: tabs.length })}
          aria-label={t('allOpenTabs', { length: tabs.length })}
          onClick={openAllTabsMenu}
        >
          <Icon name="down" size={14} />
        </button>
      )}

      <div className="ne-tabs-right">{rightControls}</div>
    </div>
  );
}
