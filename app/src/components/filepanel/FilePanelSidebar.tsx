import type {
  ButtonHTMLAttributes,
  DragEvent,
  KeyboardEvent,
  MouseEvent as ReactMouseEvent,
  MutableRefObject,
  ReactNode,
  RefObject,
} from 'react';
import { isDiskBackedTabKey, stripDiffTabPrefix, type OpenFile } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import { isImeComposing } from '../../keyboard';
import type { FileIssueBadge } from '../../reviewState';
import type { ReviewSessionMeta, SessionInfo, TurnCheckpoint } from '../../types';
import { GrepPanel } from '../GrepPanel';
import { GitHistory } from '../GitHistory';
import type { BranchesResult, WorktreeEntry } from '../GitOpsDialogs';
import { Icon } from '../Icon';
import type { MergeDialogPreset } from '../MergeBranchDialog';
import { openMenu } from '../Overlay';
import type { QuickMode } from '../QuickOpen';
import type { ReviewLaunchPreset } from '../ReviewTab';
import { LineStat } from '../fileIcons';
import {
  ChangesScopeStrip,
  GitCommitDock,
  GitConflictBanner,
  GitContextBar,
  NewWorktreeNotice,
  ReviewOverviewBar,
} from './GitCommitDock';
import { Rows } from './TreeRows';
import type { ConflictStatusState } from './useGitActions';
import type { BranchDiffInfo, GitFile, GitInfo, TreeRow } from './utils';

const tx = getT('filePanel');

export interface FilePanelSidebarProps {
  hostId: string;
  cwd: string;
  baseCwd?: string;
  sessionId: string;
  visible: boolean;
  standalone?: boolean;
  isLocal: boolean;
  isOtherWorktree: boolean;
  paneShown: boolean;
  treeW: number;
  sideRef: RefObject<HTMLDivElement | null>;
  treeBox: RefObject<HTMLDivElement | null>;
  bwBtnRef: RefObject<HTMLButtonElement | null>;
  lastRow: MutableRefObject<{ path: string; isDir: boolean } | null>;
  root: string | null;
  file: OpenFile | null;
  curDiskPath: string | null;
  isDiff: boolean;
  dirty: boolean;
  tabs: string[];
  view: 'all' | 'changes' | 'search';
  filter: string;
  q: string;
  hidden: boolean;
  treeLoading: boolean;
  loadingDirs: Set<string>;
  search: { q: string; paths: string[]; truncated: boolean; error?: boolean } | null;
  rows: TreeRow[];
  sRows: TreeRow[];
  cRows: TreeRow[];
  focusKey: string | null;
  dropDir: string | null;
  uploading: number;
  git: GitInfo | null;
  gitReady: boolean;
  gitLoading: boolean;
  activeChangesGit: GitInfo | null;
  worktrees: WorktreeEntry[];
  branchesInfo: BranchesResult | null;
  wtLabel: string;
  newWorktree: WorktreeEntry | null;
  bwOpen: boolean;
  prRefreshTick: number;
  fetching: boolean;
  gitBusy: boolean;
  discarding: boolean;
  diffScope: 'uncommitted' | 'branch' | 'turn';
  effBranchBase: string;
  branchDiff: BranchDiffInfo | null;
  branchDiffLoading: boolean;
  turnCheckpoints: TurnCheckpoint[];
  activeTurnCkpt: TurnCheckpoint | null;
  turnDiff: { baseRef: string; endRef: string; total?: number | null; files: Map<string, GitFile> } | null;
  turnDiffLoading: boolean;
  uncommittedKeys: string[];
  changed: string[];
  touchedSize: number;
  totals: { a: number; d: number } | null;
  combinedDiffCount: number;
  combinedDiffOpen: boolean;
  conflictStatus: ConflictStatusState | null;
  activeReviewInfo: SessionInfo | undefined;
  activeReviewId: string | null;
  activeReviewMeta: ReviewSessionMeta | null;
  activeReviewBusy: boolean;
  activeReviewHasStructuredBlock: boolean;
  activeReviewTotals: { high: number; medium: number; low: number; total: number; open: number };
  reviewOnlyFilter: boolean;
  reviewSessions: SessionInfo[];
  fileIssueBadges: Map<string, FileIssueBadge>;
  reviewRelOf: (p: string) => string;
  reviewCleanCheck: (relPath: string) => boolean;
  dockCurWt: WorktreeEntry | undefined;
  commitFileCount: number;
  dockAheadCount: number;
  dockBehindCount: number;
  canOpenMerge: boolean;
  smartMergeTarget: string;
  showAdaptiveMerge: boolean;
  busyDock: boolean;
  preferCommitPush: boolean;
  grepInclude: { value: string; n: number } | null;
  grepQuery: { query: string; caseSensitive?: boolean; wholeWord?: boolean; regex?: boolean; n: number } | null;
  rel: (p: string) => string;
  relOpen: (r: string) => string;
  getLiveDirtyForGrep: () => { path: string; rel: string; rev: number; draft: string } | null;
  onGrepPreview: (r: string, line: number, col: number, len: number, after: string) => void;
  onGrepDraft: (next: string, expect: { path: string; rev: number; draft: string }) => number | null;
  onGrepReplaced: (paths: string[]) => void;
  onPickView: (v: 'all' | 'changes' | 'search') => void;
  onOpenQuick: (m: QuickMode) => void;
  onOpenNewMenu: (e: ReactMouseEvent<HTMLElement>) => void;
  onRefreshTree: () => void;
  onToggleBwPopover: () => void;
  onSwitchWorktree?: (targetPath: string) => void;
  onDismissNewWorktree: () => void;
  onPull: () => void;
  onFetch: () => void;
  onSelectUncommittedScope: () => void;
  onClickBranchScopeTab: (e: ReactMouseEvent<HTMLElement>) => void;
  onClickTurnScopeTab: (e: ReactMouseEvent<HTMLElement>) => void;
  onToggleCombinedDiff: () => void;
  onDiscardAllUncommitted: () => void;
  onAbortConflict: () => void;
  onResolveConflictsWithAi: () => void;
  onFilterChange: (v: string) => void;
  onSetFocusKey: (k: string | null) => void;
  onTreeKeyDown: (e: KeyboardEvent) => void;
  onTreeDragOver: (e: DragEvent) => void;
  onTreeDragLeave: (e: DragEvent) => void;
  onTreeDrop: (e: DragEvent) => void;
  onCreate: (dir: string, kind: 'file' | 'dir') => void;
  onToggleHidden: () => void;
  onCopy: (text: string) => void;
  onOpenNative: (path: string, reveal: boolean) => void;
  onToggleDir: (dir: string) => void;
  onToggleCollapsed: (r: TreeRow) => void;
  onOpenFile: (path: string, diff?: boolean, at?: { line: number; col?: number; len?: number; colUnit?: 'char' | 'utf16' }) => void;
  onRowMenu: (e: ReactMouseEvent, r: TreeRow) => void;
  onDiscardRow: (r: TreeRow) => void;
  onDragRow: (e: DragEvent, r: TreeRow) => void;
  onSetDropDir: (d: string | null) => void;
  onToggleReviewOnly: () => void;
  onSetReviewPreset: (preset: ReviewLaunchPreset | null) => void;
  onSetPreferCommitPush: (v: boolean) => void;
  onOpenCommit: (push: boolean) => void;
  onPush: (forceWithLease?: boolean) => void;
  onOpenMergeDialog: (preset: MergeDialogPreset) => void;
}

export function FilePanelSidebar(p: FilePanelSidebarProps) {
  const histGrow = p.view === 'changes' && !!p.git && p.gitReady && p.cRows.length === 0;

  const viewTab = (
    v: 'all' | 'changes' | 'search',
    label: ReactNode,
    extra: Partial<ButtonHTMLAttributes<HTMLButtonElement>> = {},
  ) => (
    <button
      role="tab"
      aria-selected={p.view === v}
      className={p.view === v ? 'active' : ''}
      onClick={() => p.onPickView(v)}
      {...extra}
    >
      {label}
    </button>
  );

  return (
    <div className="wp-side" ref={p.sideRef} style={p.paneShown ? { width: p.treeW } : undefined}>
      <div className="wp-side-head">
        <div className="wp-views" role="tablist" aria-label={tx('fileViews')}>
          {viewTab('all', tx('files'))}
          {viewTab(
            'changes',
            <>
              {tx('changes')}
              {p.changed.length > 0 && <span className="wp-count">{p.changed.length}</span>}
            </>,
            {
              disabled: p.gitReady && !p.git && p.touchedSize === 0,
              title:
                p.git || !p.gitReady
                  ? tx('uncommittedChangesInTheWorkspace')
                  : p.touchedSize
                    ? tx('filesChangedByToolsIn')
                    : tx('notAGitRepoAnd'),
            },
          )}
          {viewTab('search', tx('search'), { title: tx('searchInFileContents') })}
        </div>
        <div className="grow" />
        {p.view !== 'changes' && (
          <>
            <button
              className="icon-btn"
              title={tx('quickOpenP', { v: navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+' })}
              onClick={() => p.onOpenQuick('')}
            >
              <Icon name="zoom" size={14} />
            </button>
            <button className="icon-btn" title={tx('new')} disabled={!p.root} onClick={p.onOpenNewMenu}>
              <Icon name="plus" size={15} />
            </button>
          </>
        )}
        <button className="icon-btn" title={tx('refresh')} onClick={p.onRefreshTree}>
          {p.treeLoading || (p.view === 'changes' && p.gitLoading) ? (
            <span className="spinner mini" />
          ) : (
            <Icon name="refresh" size={14} />
          )}
        </button>
      </div>

      {p.git && (
        <GitContextBar
          hostId={p.hostId}
          cwd={p.cwd}
          baseCwd={p.baseCwd}
          sessionId={p.sessionId}
          standalone={p.standalone}
          git={p.git}
          worktrees={p.worktrees}
          branchesInfo={p.branchesInfo}
          wtLabel={p.wtLabel}
          isOtherWorktree={p.isOtherWorktree}
          bwOpen={p.bwOpen}
          bwBtnRef={p.bwBtnRef}
          prRefreshTick={p.prRefreshTick}
          fetching={p.fetching}
          gitBusy={p.gitBusy}
          onToggleBwPopover={p.onToggleBwPopover}
          onSwitchWorktree={p.onSwitchWorktree}
          onPull={p.onPull}
          onFetch={p.onFetch}
        />
      )}

      {p.onSwitchWorktree && p.newWorktree && (
        <NewWorktreeNotice
          worktree={p.newWorktree}
          onSwitch={p.onSwitchWorktree}
          onDismiss={p.onDismissNewWorktree}
        />
      )}

      {p.view === 'search' && p.root ? (
        <GrepPanel
          hostId={p.hostId}
          root={p.root}
          visible={p.visible && p.view === 'search'}
          onOpen={(r, line, col, len) => p.onOpenFile(p.relOpen(r), false, { line, col, len, colUnit: 'char' })}
          openFiles={[
            ...new Set(
              p.tabs
                .filter((t) => isDiskBackedTabKey(t))
                .map((t) => stripDiffTabPrefix(t))
                .filter((dp) => p.rel(dp) !== dp)
                .map(p.rel),
            ),
          ]}
          dirty={
            p.dirty && p.file && p.file.kind === 'text' && p.curDiskPath && p.rel(p.curDiskPath) !== p.curDiskPath
              ? { rel: p.rel(p.curDiskPath), draft: p.file.draft }
              : null
          }
          getLiveDirty={p.getLiveDirtyForGrep}
          includeRequest={p.grepInclude}
          queryRequest={p.grepQuery}
          onPreview={p.onGrepPreview}
          onDraft={p.onGrepDraft}
          onReplaced={p.onGrepReplaced}
        />
      ) : (
        <>
          {p.view === 'changes' && p.git && (
            <ChangesScopeStrip
              diffScope={p.diffScope}
              uncommittedCount={p.uncommittedKeys.length}
              effBranchBase={p.effBranchBase}
              turnCheckpoints={p.turnCheckpoints}
              activeTurnCkpt={p.activeTurnCkpt}
              totals={p.totals}
              changedCount={p.changed.length}
              combinedDiffCount={p.combinedDiffCount}
              combinedDiffOpen={p.combinedDiffOpen}
              discarding={p.discarding}
              onSelectUncommitted={p.onSelectUncommittedScope}
              onClickBranchTab={p.onClickBranchScopeTab}
              onClickTurnTab={p.onClickTurnScopeTab}
              onToggleCombinedDiff={p.onToggleCombinedDiff}
              onDiscardAllUncommitted={p.onDiscardAllUncommitted}
            />
          )}

          {p.view === 'changes' && p.conflictStatus?.inConflict && (
            <GitConflictBanner
              conflictStatus={p.conflictStatus}
              gitBusy={p.gitBusy}
              standalone={p.standalone}
              onAbort={p.onAbortConflict}
              onResolveWithAi={p.onResolveConflictsWithAi}
            />
          )}

          {p.view === 'all' && (
            <div className="wp-filter">
              <Icon name="search" size={13} />
              <input
                value={p.filter}
                onChange={(e) => p.onFilterChange(e.target.value)}
                placeholder={tx('filterByFileName')}
                aria-label={tx('filterByFileName2')}
                onKeyDown={(e) => !isImeComposing(e) && e.key === 'Escape' && p.onFilterChange('')}
              />
              {p.filter && (
                <button className="icon-btn" title={tx('clear')} onClick={() => p.onFilterChange('')}>
                  <Icon name="x" size={12} />
                </button>
              )}
            </div>
          )}

          <div
            className={`wp-tree ${p.dropDir === p.root ? 'drop' : ''} ${histGrow ? 'shrink' : ''}`}
            role="tree"
            aria-label={tx('fileTree')}
            tabIndex={0}
            ref={p.treeBox}
            onDragOver={p.onTreeDragOver}
            onDragLeave={p.onTreeDragLeave}
            onDrop={p.onTreeDrop}
            onPointerDownCapture={(e) => {
              const row = (e.target as Element).closest<HTMLElement>('[data-path]');
              if (row) {
                p.lastRow.current = { path: row.dataset.path!, isDir: row.dataset.dir === '1' };
                p.onSetFocusKey(row.dataset.key ?? null);
              }
            }}
            onKeyDown={p.onTreeKeyDown}
            onContextMenu={(e) =>
              p.root &&
              !p.q &&
              openMenu(e, [
                { label: tx('newFile'), icon: 'plus', run: () => p.onCreate(p.root!, 'file') },
                { label: tx('newFolder'), icon: 'folder', run: () => p.onCreate(p.root!, 'dir') },
                '-',
                { label: p.hidden ? tx('hideHiddenFiles') : tx('showHiddenFiles'), icon: 'eye', run: p.onToggleHidden },
                { label: tx('copyDirectoryPath'), icon: 'copy', run: () => p.onCopy(p.root!) },
                ...(p.isLocal ? [{ label: tx('showInFileManager'), icon: 'folder', run: () => p.onOpenNative(p.root!, false) }] : []),
              ])
            }
          >
            {p.view === 'all' && p.q ? (
              !p.search || p.search.q !== p.q ? (
                <div className="wp-tip">{tx('searching')}</div>
              ) : p.search.error ? (
                <div className="wp-tip">
                  <b>{tx('cannotSearchFilesRightNow')}</b>
                  {tx('tryAgainLaterOrClear')}
                </div>
              ) : p.sRows.length === 0 ? (
                <div className="wp-tip">
                  <b>{tx('noMatchingFiles')}</b>
                  {tx('tryAnotherTermOrSwitch')}
                </div>
              ) : (
                <>
                  <Rows
                    rows={p.sRows}
                    scroller={p.treeBox}
                    git={p.git}
                    selected={p.isDiff ? undefined : p.file?.path}
                    focused={p.focusKey}
                    onToggle={p.onToggleCollapsed}
                    onOpen={(r) => p.onOpenFile(r.path)}
                    onMenu={p.onRowMenu}
                    onDragRow={p.onDragRow}
                  />
                  {p.search.truncated && (
                    <div className="wp-limit">{tx('showingTheFirstResultsNarrow', { length: p.search.paths.length })}</div>
                  )}
                </>
              )
            ) : p.view === 'changes' &&
              (!p.gitReady ||
                (p.diffScope === 'branch' && p.branchDiffLoading && !p.branchDiff) ||
                (p.diffScope === 'turn' && p.turnDiffLoading && !p.turnDiff)) ? (
              <div className="wp-tip wp-tip-loading">
                <span className="spinner mini" />
                <span>{tx('readingChanges')}</span>
              </div>
            ) : p.view === 'changes' && (p.git || p.touchedSize > 0) ? (
              <>
                {!p.git && <div className="wp-limit">{tx('notAGitRepoFiles')}</div>}
                {p.activeChangesGit?.total && (
                  <div className="wp-limit">
                    {tx('tooManyChangesShowingThe', {
                      total: p.activeChangesGit.total,
                      size: p.activeChangesGit.files.size,
                    })}
                  </div>
                )}
                {!p.git && p.totals && p.changed.length > 0 && (
                  <div className="wp-totals">
                    {tx('files2', { length: p.changed.length })}
                    <LineStat a={p.totals.a} d={p.totals.d} />
                  </div>
                )}
                {!p.standalone && p.activeReviewInfo && (
                  <ReviewOverviewBar
                    hostId={p.hostId}
                    sessionId={p.sessionId}
                    activeReviewInfo={p.activeReviewInfo}
                    activeReviewId={p.activeReviewId}
                    activeReviewMeta={p.activeReviewMeta}
                    activeReviewBusy={p.activeReviewBusy}
                    hasStructuredBlock={p.activeReviewHasStructuredBlock}
                    totals={p.activeReviewTotals}
                    reviewOnlyFilter={p.reviewOnlyFilter}
                    reviewSessions={p.reviewSessions}
                    onOpenSideChat={(path) => p.onOpenFile(path)}
                    onToggleReviewOnly={p.onToggleReviewOnly}
                  />
                )}
                {p.cRows.length ? (
                  <Rows
                    rows={p.cRows}
                    scroller={p.treeBox}
                    stats
                    git={p.activeChangesGit}
                    selected={p.isDiff ? (p.curDiskPath ?? undefined) : undefined}
                    focused={p.focusKey}
                    onToggle={p.onToggleCollapsed}
                    onOpen={(r) => p.onOpenFile(r.path, true)}
                    onMenu={p.onRowMenu}
                    onDiscard={p.diffScope === 'uncommitted' && p.git ? p.onDiscardRow : undefined}
                    onDragRow={p.onDragRow}
                    reviewBadges={p.activeReviewId ? p.fileIssueBadges : undefined}
                    reviewRelOf={p.activeReviewId ? p.reviewRelOf : undefined}
                    reviewCleanCheck={p.activeReviewId ? p.reviewCleanCheck : undefined}
                  />
                ) : p.reviewOnlyFilter && p.changed.length > 0 ? (
                  <div className="wp-tip">
                    <b>{tx('reviewNoIssuesUnderFilter')}</b>
                    <button type="button" className="wp-review-link" onClick={p.onToggleReviewOnly}>
                      {tx('reviewShowAllChanged')}
                    </button>
                  </div>
                ) : (
                  <div className="wp-tip">
                    <b>{tx('noChanges')}</b>
                    {p.diffScope === 'branch' && p.effBranchBase
                      ? tx('branchMatchesBase', { base: p.effBranchBase })
                      : tx('workingTreeMatchesTheLast')}
                  </div>
                )}
              </>
            ) : p.root ? (
              p.rows.length ? (
                <Rows
                  rows={p.rows}
                  scroller={p.treeBox}
                  git={p.git}
                  loadingDirs={p.loadingDirs}
                  selected={p.isDiff ? undefined : p.file?.path}
                  focused={p.focusKey}
                  onToggle={(r) => p.onToggleDir(r.path)}
                  onOpen={(r) => p.onOpenFile(r.path)}
                  onMenu={p.onRowMenu}
                  onDragRow={p.onDragRow}
                  dropDir={p.dropDir}
                  onDropOver={(d) => p.dropDir !== d && p.onSetDropDir(d)}
                />
              ) : (
                <div className="wp-tip">{tx('thisFolderIsEmpty')}</div>
              )
            ) : (
              <div className="wp-tip wp-tip-loading">
                <span className="spinner mini" />
                <span>{tx('loading2')}</span>
              </div>
            )}
          </div>

          {p.view === 'changes' && (!p.gitReady || p.git) && (
            <GitHistory
              hostId={p.hostId}
              cwd={p.cwd}
              head={p.git?.head}
              selected={p.file?.path}
              grow={histGrow}
              onOpen={(t) => p.onOpenFile(t)}
              onReviewCommit={p.standalone ? undefined : (preset) => p.onSetReviewPreset(preset)}
            />
          )}

          {p.view === 'changes' && p.git && (
            <GitCommitDock
              hostId={p.hostId}
              cwd={p.cwd}
              standalone={p.standalone}
              git={p.git}
              curWt={p.dockCurWt}
              commitFileCount={p.commitFileCount}
              aheadCount={p.dockAheadCount}
              behindCount={p.dockBehindCount}
              canOpenMerge={p.canOpenMerge}
              mergeTargetForDock={p.smartMergeTarget}
              showAdaptiveMerge={p.showAdaptiveMerge}
              busyDock={p.busyDock}
              preferCommitPush={p.preferCommitPush}
              onSetPreferCommitPush={p.onSetPreferCommitPush}
              onOpenCommit={p.onOpenCommit}
              onPush={p.onPush}
              onPull={p.onPull}
              onFetch={p.onFetch}
              onOpenMergeDialog={p.onOpenMergeDialog}
              onOpenReview={() => p.onSetReviewPreset({})}
            />
          )}

          {(p.dropDir || p.uploading > 0) && (
            <div className="wp-dropbar">
              {p.uploading > 0 ? (
                <>
                  <span className="spinner" /> {tx('uploadingFiles', { uploading: p.uploading })}
                </>
              ) : (
                <>
                  <Icon name="upload" size={13} /> {tx('dropToUploadTo', { v: p.rel(p.dropDir!) })}
                </>
              )}
            </div>
          )}
        </>
      )}
    </div>
  );
}
