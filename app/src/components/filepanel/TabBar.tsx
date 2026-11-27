import type { ReactNode, RefObject } from 'react';
import { DRAG_REF } from '../../dropFiles';
import type { OpenFile } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import { writeClipboard } from '../../clipboard';
import { toast } from '../../store';
import type { SessionInfo } from '../../types';
import { aiTabSession, isAiTab } from '../AiBrowser';
import { isWebTab, WEB_PREFIX, webTabTitle } from '../Browser';
import { FileIcon, gitMark } from '../fileIcons';
import { parseCommitTab } from '../GitHistory';
import { Icon } from '../Icon';
import { openMenu, type MenuItem } from '../Overlay';
import { getReviewMeta, isReviewTab } from '../ReviewTab';
import { isSideTab, sideTabSession } from '../SideChatTab';
import { AiTabIcon } from './Breadcrumbs';
import { baseName, isGitIgnored, isUntitled, type GitFile, type GitInfo } from './utils';

const tx = getT('filePanel');

/** Scrollable top tab bar for opened files, diffs, web tabs, review tabs, and side chats. */
export function TabBar({
  hostId,
  file,
  dirty,
  tabs,
  tabsRef,
  tabsMoreRight,
  tabsOverflow,
  git,
  canSideChat,
  treeOpen,
  panelBtns,
  untitled,
  measureTabs,
  newUntitled,
  openFile,
  closeTab,
  closeItems,
  tabsMenu,
  openPlusMenu,
  openWeb,
  setTree,
  sideTabInfo,
  sideTabLabel,
  reviewTabLabel,
  nameOf,
  rel,
  gitOf,
  wide,
  openSecond,
  compareWith,
  download,
  copyRef,
}: {
  hostId: string;
  file: OpenFile;
  dirty: boolean;
  tabs: string[];
  tabsRef: RefObject<HTMLDivElement | null>;
  tabsMoreRight: boolean;
  tabsOverflow: boolean;
  git: GitInfo | null;
  canSideChat: boolean;
  treeOpen: boolean;
  panelBtns: ReactNode;
  untitled: Map<string, string>;
  measureTabs: () => void;
  newUntitled: () => void;
  openFile: (path: string) => void;
  closeTab: (path: string) => void;
  closeItems: (t: string) => (MenuItem | '-')[];
  tabsMenu: (e: React.MouseEvent<HTMLElement>) => void;
  openPlusMenu: (e: React.MouseEvent<HTMLElement>) => void;
  openWeb: (url?: string) => void;
  setTree: (open: boolean) => void;
  sideTabInfo: (t: string) => SessionInfo | undefined;
  sideTabLabel: (t: string) => string;
  reviewTabLabel: (t: string) => string;
  nameOf: (t: string) => string;
  rel: (p: string) => string;
  gitOf: (p: string) => GitFile | undefined;
  wide: () => boolean;
  openSecond: (path: string) => void;
  compareWith: (path: string) => void;
  download: (path: string) => void;
  copyRef: (path: string, isDir: boolean) => void;
}) {
  const copy = async (text: string, ok: string = tx('pathCopied')) => toast((await writeClipboard(text)) ? ok : tx('couldNotCopy'));
  const activeCommit = file.kind === 'commit' ? file.commit : null;

  return (
    <div className="wp-top wp-tabbar" onDoubleClick={(e) => e.target === e.currentTarget && newUntitled()}>
      <div
        className={`wp-filetabs ${tabsMoreRight ? 'fade-r' : ''}`}
        role="tablist"
        aria-label={tx('openFiles')}
        ref={tabsRef}
        onScroll={measureTabs}
        // Like VS Code: vertical wheel scrolling scrolls the tabs horizontally
        onWheel={(e) => {
          if (Math.abs(e.deltaY) > Math.abs(e.deltaX)) e.currentTarget.scrollLeft += e.deltaY;
        }}
        // Like VS Code: double-clicking the empty part of the tab bar opens a new untitled file
        onDoubleClick={(e) => e.target === e.currentTarget && newUntitled()}
      >
        {tabs.map((t) => {
          const cur = t === file.path;
          if (isSideTab(t)) {
            const sinfo = sideTabInfo(t);
            const sattn = (sinfo?.pendingPermissions ?? 0) > 0 || sinfo?.status === 'waiting-permission';
            const sbusy = sinfo?.status === 'running' || sinfo?.status === 'starting';
            const isRevSide = !!(sinfo?.review || getReviewMeta(sideTabSession(t)));
            const label = sideTabLabel(t);
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab wp-ftab-side ${cur ? 'active' : ''}`}
                title={label}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) => openMenu(e, [{ label: tx('close'), icon: 'x', run: () => closeTab(t) }, ...closeItems(t)])}
              >
                {sattn ? <span className="wp-side-dot attn" /> : sbusy ? <span className="wp-side-dot running" /> : <Icon name={isRevSide ? 'sparkles' : 'sideChat'} size={13} />}
                <span className="truncate">{label}</span>
                <button
                  className="wp-ftab-x"
                  title={tx('close')}
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTab(t);
                  }}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
            );
          }
          if (isReviewTab(t))
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab ${cur ? 'active' : ''}`}
                title={reviewTabLabel(t)}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) => openMenu(e, [{ label: tx('close'), icon: 'x', run: () => closeTab(t) }, ...closeItems(t)])}
              >
                <Icon name="sparkles" size={13} />
                <span className="truncate">{reviewTabLabel(t)}</span>
                <button
                  className="wp-ftab-x"
                  title={tx('close')}
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTab(t);
                  }}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
            );
          const ct = parseCommitTab(t);
          if (ct)
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab ${cur ? 'active' : ''}`}
                title={`${ct.rel}\n${ct.baseHash ? `${tx('reviewRangeReadOnly')} ${ct.baseHash.slice(0, 7)}..${ct.hash.slice(0, 7)}` : `${tx('commit')} ${ct.hash.slice(0, 10)}`}${cur && activeCommit && !activeCommit.baseHash ? ` · ${activeCommit.subject}` : ''}`}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) =>
                  openMenu(e, [
                    { label: tx('close'), icon: 'x', run: () => closeTab(t) },
                    ...closeItems(t),
                    '-',
                    { label: tx('copyCommitHash'), icon: 'copy', run: () => copy(ct.baseHash ? `${ct.baseHash}..${ct.hash}` : ct.hash, tx('commitHashCopied')) },
                  ])
                }
              >
                <Icon name="diff" size={13} />
                <span className="truncate">{baseName(ct.rel)}</span>
                <span className="wp-ftab-hash">{ct.baseHash ? `${ct.baseHash.slice(0, 7)}..${ct.hash.slice(0, 7)}` : ct.hash.slice(0, 7)}</span>
                <button
                  className="wp-ftab-x"
                  title={tx('close')}
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTab(t);
                  }}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
            );
          if (isUntitled(t)) {
            const unsaved = cur ? dirty : !!untitled.get(t);
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab ${cur ? 'active' : ''}`}
                title={nameOf(t)}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) => openMenu(e, [{ label: tx('close'), icon: 'x', run: () => closeTab(t) }, ...closeItems(t)])}
              >
                <Icon name="file" size={13} />
                <span className="truncate">{nameOf(t)}</span>
                <button
                  className={`wp-ftab-x ${unsaved ? 'dirty' : ''}`}
                  title={tx('close')}
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTab(t);
                  }}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
            );
          }
          if (isWebTab(t))
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab ${cur ? 'active' : ''}`}
                title={isAiTab(t) ? webTabTitle(t) : t.slice(WEB_PREFIX.length) || tx('newTab')}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) => openMenu(e, [{ label: tx('close'), icon: 'x', run: () => closeTab(t) }, ...closeItems(t)])}
              >
                {isAiTab(t) ? <AiTabIcon hostId={hostId} sessionId={aiTabSession(t)} /> : <Icon name="globe" size={13} />}
                <span className="truncate">{webTabTitle(t)}</span>
                <button
                  className="wp-ftab-x"
                  title={tx('close')}
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTab(t);
                  }}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
            );
          const g = gitOf(t);
          const mark = g ? gitMark(g.status) : null;
          const ignored = !mark && isGitIgnored(git, t);
          return (
            <div
              key={t}
              role="tab"
              aria-selected={cur}
              className={`wp-ftab ${cur ? 'active' : ''} ${mark ? mark[1] : ignored ? 'g-ign' : ''}`}
              title={ignored ? `${t}\n${tx('ignored')}` : t}
              draggable
              onDragStart={(e) => {
                e.dataTransfer.setData(DRAG_REF, `@${rel(t)} `);
                e.dataTransfer.setData('text/plain', t);
              }}
              onClick={() => openFile(t)}
              onAuxClick={(e) => e.button === 1 && closeTab(t)}
              onContextMenu={(e) =>
                openMenu(e, [
                  ...(!cur && wide()
                    ? [
                        { label: tx('openToTheSide'), icon: 'columns', run: () => openSecond(t) },
                        { label: tx('compareWith', { v: baseName(file.path) }), icon: 'compare', run: () => compareWith(t) },
                        '-' as const,
                      ]
                    : []),
                  { label: tx('close'), icon: 'x', run: () => closeTab(t) },
                  ...closeItems(t),
                  '-',
                  { label: tx('download'), icon: 'download', run: () => download(t) },
                  { label: tx('copyPasteInInputTo'), icon: 'copy', run: () => copyRef(t, false) },
                  { label: tx('copyRelativePath'), run: () => copy(rel(t)) },
                ])
              }
            >
              <FileIcon name={baseName(t)} size={13} />
              <span className="truncate">{baseName(t)}</span>
              <button
                className={`wp-ftab-x ${cur && dirty ? 'dirty' : ''}`}
                title={tx('close')}
                onClick={(e) => {
                  e.stopPropagation();
                  closeTab(t);
                }}
              >
                <Icon name="x" size={11} />
              </button>
            </div>
          );
        })}
      </div>
      <button className="icon-btn wp-tab-new" title={tx('newUntitledFileTip')} onClick={newUntitled}>
        <Icon name="plus" size={14} />
      </button>
      {tabsOverflow && (
        <button className="icon-btn wp-tabs-more" title={tx('allOpenFiles', { length: tabs.length })} onClick={tabsMenu}>
          <Icon name="down" size={14} />
        </button>
      )}
      <button
        className="icon-btn"
        title={canSideChat ? tx('sideChatOrWebTip') : tx('openWebPageNewBrowser')}
        onClick={canSideChat ? openPlusMenu : () => openWeb()}
      >
        <Icon name={canSideChat ? 'sideChat' : 'globe'} size={14} />
      </button>
      <button
        className={`icon-btn ${treeOpen ? 'active' : ''}`}
        title={treeOpen ? tx('hideFileTree') : tx('showFileTree')}
        onClick={() => setTree(!treeOpen)}
      >
        <Icon name="fileTree" size={14} />
      </button>
      {panelBtns}
    </div>
  );
}
