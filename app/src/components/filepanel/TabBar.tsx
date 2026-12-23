import type { ReactNode, RefObject } from 'react';
import { DRAG_REF } from '../../dropFiles';
import { isDiffTab, isWorkspaceFileTab, stripDiffTabPrefix, type OpenFile } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import { fmtShortcut } from '../../keyboard';
import { writeClipboard } from '../../clipboard';
import { effectiveNotesSrc } from '../../notes';
import { isNoteTab, noteTabLabel, parseNoteTab } from '../../noteTabPath';
import { navigate, toast } from '../../store';
import type { SessionInfo } from '../../types';
import { aiTabSession, isAiTab } from '../AiBrowser';
import { getCachedBrowserProfile, parseWebTab, useBrowserProfiles } from '../../browserProfiles';
import { isWebTab, webTabTitle, webTabTooltip } from '../Browser';
import { FileIcon, gitMark } from '../fileIcons';
import { parseCommitTab } from '../GitHistory';
import { Icon } from '../Icon';
import { openMenu, type MenuItem } from '../Overlay';
import { getReviewMeta, isReviewTab } from '../ReviewTab';
import { isSideTab, sideTabSession } from '../SideChatTab';
import { isSubagentTab } from '../../subagentTab';
import { AiTabIcon } from './Breadcrumbs';
import { baseName, isGitIgnored, isUntitled, norm, type GitFile, type GitInfo } from './utils';

const tx = getT('filePanel');

/** Scrollable top tab bar for opened files, diffs, web tabs, review tabs, and side chats. */
export function TabBar({
  hostId,
  file,
  combinedDiffOpen,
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
  subagentTabInfo,
  reviewTabLabel,
  noteTitles,
  nameOf,
  rel,
  gitOf,
  diffGitOf,
  hasChange,
  hasDirtyDraft,
  diffScopeLabel,
  wide,
  openSecond,
  compareWith,
  download,
  nativeItems,
  copyRef,
}: {
  hostId: string;
  file: OpenFile;
  combinedDiffOpen?: boolean;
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
  openFile: (path: string, diff?: boolean) => void;
  closeTab: (path: string) => void;
  closeItems: (t: string) => (MenuItem | '-')[];
  tabsMenu: (e: React.MouseEvent<HTMLElement>) => void;
  openPlusMenu: (e: React.MouseEvent<HTMLElement>) => void;
  openWeb: (url?: string) => void;
  setTree: (open: boolean) => void;
  sideTabInfo: (t: string) => SessionInfo | undefined;
  sideTabLabel: (t: string) => string;
  subagentTabInfo: (t: string) => { label: string; running: boolean; status: string };
  reviewTabLabel: (t: string) => string;
  noteTitles?: Record<string, string>;
  nameOf: (t: string) => string;
  rel: (p: string) => string;
  gitOf: (p: string) => GitFile | undefined;
  diffGitOf: (p: string) => GitFile | undefined;
  hasChange: (p: string) => boolean;
  hasDirtyDraft: (diskPath: string) => boolean;
  diffScopeLabel: string;
  wide: () => boolean;
  openSecond: (path: string) => void;
  compareWith: (path: string) => void;
  download: (path: string) => void;
  nativeItems: (path: string) => MenuItem[];
  copyRef: (path: string, isDir: boolean) => void;
}) {
  const copy = async (text: string, ok: string = tx('pathCopied')) => toast((await writeClipboard(text)) ? ok : tx('couldNotCopy'));
  useBrowserProfiles(hostId, true);
  const activeCommit = combinedDiffOpen ? null : file.kind === 'commit' ? file.commit : null;

  return (
    <div className="wp-top wp-tabbar" onDoubleClick={(e) => e.target === e.currentTarget && newUntitled()}>
      <div
        className={`wp-filetabs ${tabsOverflow ? 'is-overflow' : ''} ${tabsMoreRight ? 'fade-r' : ''}`}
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
          const cur = !combinedDiffOpen && t === file.path;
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
                {sattn ? <span className="wp-side-dot attn" /> : sbusy ? <span className="wp-side-dot running" /> : <Icon name={isRevSide ? 'review' : 'sideChat'} size={13} />}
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
          if (isSubagentTab(t)) {
            const si = subagentTabInfo(t);
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab wp-ftab-subagent ${cur ? 'active' : ''}`}
                title={si.label}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) => openMenu(e, [{ label: tx('close'), icon: 'x', run: () => closeTab(t) }, ...closeItems(t)])}
              >
                {si.running ? (
                  <span className="wp-side-dot running" />
                ) : (
                  <Icon
                    name={si.status === 'failed' ? 'x' : si.status === 'stopped' ? 'stop' : 'check'}
                    size={12}
                  />
                )}
                <span className="truncate">{si.label}</span>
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
          if (isNoteTab(t)) {
            const parsedNote = parseNoteTab(t);
            const label = noteTitles?.[t] || noteTabLabel(t);
            const isNb = Boolean(parsedNote?.path.toLowerCase().endsWith('.ipynb'));
            const isHtmlNote = Boolean(parsedNote && /\.html?$/i.test(parsedNote.path));
            const tip = parsedNote ? `${parsedNote.vaultId} · ${parsedNote.path}` : label;
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab wp-ftab-note ${cur ? 'active' : ''}`}
                title={tip}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) =>
                  openMenu(e, [
                    ...(parsedNote
                      ? [
                          {
                            label: tx('openNoteInWorkspace'),
                            icon: 'external',
                            run: () =>
                              navigate({
                                kind: 'notes',
                                vaultId: parsedNote.vaultId,
                                path: parsedNote.path,
                                src: effectiveNotesSrc() || undefined,
                              }),
                          } as MenuItem,
                          '-' as const,
                        ]
                      : []),
                    { label: tx('close'), icon: 'x', run: () => closeTab(t) },
                    ...closeItems(t),
                  ])
                }
              >
                <Icon name={isNb ? 'code' : isHtmlNote ? 'globe' : 'note'} size={13} />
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
                <Icon name="review" size={13} />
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
          if (isWebTab(t)) {
            const parsedWeb = !isAiTab(t) ? parseWebTab(t) : null;
            const webProf = parsedWeb?.profileId ? getCachedBrowserProfile(hostId, parsedWeb.profileId) : undefined;
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab ${cur ? 'active' : ''}`}
                title={webTabTooltip(hostId, t, tx('newTab'))}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) => openMenu(e, [{ label: tx('close'), icon: 'x', run: () => closeTab(t) }, ...closeItems(t)])}
              >
                {isAiTab(t) ? (
                  <AiTabIcon hostId={hostId} sessionId={aiTabSession(t)} />
                ) : parsedWeb?.profileId ? (
                  <span className={`bs-dot bs-bg-${webProf?.color || 'blue'}`} />
                ) : (
                  <Icon name="globe" size={13} />
                )}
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
          }
          if (isDiffTab(t)) {
            const diskPath = stripDiffTabPrefix(t);
            const g = diffGitOf(diskPath) ?? gitOf(diskPath);
            const mark = g ? gitMark(g.status) : null;
            const isDel = mark?.[0] === 'D';
            const tabDirty = cur ? dirty : hasDirtyDraft(diskPath);
            return (
              <div
                key={t}
                role="tab"
                aria-selected={cur}
                className={`wp-ftab wp-ftab-diff ${cur ? 'active' : ''} ${mark ? mark[1] : ''}`}
                title={tx('diffTabTitle', { path: diskPath, scope: diffScopeLabel })}
                draggable
                onDragStart={(e) => {
                  e.dataTransfer.setData(DRAG_REF, `@${rel(diskPath)} `);
                  e.dataTransfer.setData('text/plain', diskPath);
                }}
                onClick={() => openFile(t)}
                onAuxClick={(e) => e.button === 1 && closeTab(t)}
                onContextMenu={(e) =>
                  openMenu(e, [
                    ...(!isDel
                      ? [{ label: tx('openFileAction'), icon: 'file', run: () => openFile(diskPath, false) }, '-' as const]
                      : []),
                    { label: tx('close'), icon: 'x', run: () => closeTab(t) },
                    ...closeItems(t),
                    '-',
                    ...(!isDel ? [{ label: tx('download'), icon: 'download', run: () => download(diskPath) }, ...nativeItems(diskPath)] : []),
                    { label: tx('copyPasteInInputTo'), icon: 'copy', run: () => copyRef(diskPath, false) },
                    { label: tx('copyRelativePath'), run: () => copy(rel(diskPath)) },
                  ])
                }
              >
                <Icon name="diff" size={13} />
                <span className="truncate">{baseName(diskPath)}</span>
                <span className="wp-ftab-diff-tag">{tx('diffTabBadge')}</span>
                <button
                  className={`wp-ftab-x ${tabDirty ? 'dirty' : ''}`}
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
          const g = gitOf(t);
          const mark = g ? gitMark(g.status) : null;
          const ignored = !mark && isGitIgnored(git, t);
          const tabDirty = cur ? dirty : hasDirtyDraft(t);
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
                  ...(hasChange(t)
                    ? [{ label: tx('openChangesAction'), icon: 'diff', run: () => openFile(t, true) }, '-' as const]
                    : []),
                  ...(isWorkspaceFileTab(file) && (file.kind === 'untitled' || norm(stripDiffTabPrefix(file.path)) !== norm(t)) && wide()
                    ? [
                        { label: tx('openToTheSide'), icon: 'columns', run: () => openSecond(t) },
                        { label: tx('compareWith', { v: nameOf(file.path) }), icon: 'compare', run: () => compareWith(t) },
                        '-' as const,
                      ]
                    : []),
                  { label: tx('close'), icon: 'x', run: () => closeTab(t) },
                  ...closeItems(t),
                  '-',
                  { label: tx('download'), icon: 'download', run: () => download(t) },
                  ...nativeItems(t),
                  { label: tx('copyPasteInInputTo'), icon: 'copy', run: () => copyRef(t, false) },
                  { label: tx('copyRelativePath'), run: () => copy(rel(t)) },
                ])
              }
            >
              <FileIcon name={baseName(t)} size={13} />
              <span className="truncate">{baseName(t)}</span>
              <button
                className={`wp-ftab-x ${tabDirty ? 'dirty' : ''}`}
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
      <button className="icon-btn wp-tab-new" title={tx('newUntitledFileTip', { key: fmtShortcut('N', { mod: true, alt: true }) })} onClick={newUntitled}>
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
