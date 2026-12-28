import type { MouseEvent as ReactMouseEvent, RefObject } from 'react';
import { getT } from '../../i18n';
import { setActiveReviewId } from '../../reviewState';
import { hostStatus } from '../../store';
import { resolveSessionBadge, sessionToolLabel, type ReviewSessionMeta, type SessionInfo, type TurnCheckpoint } from '../../types';
import { Icon, ToolBadge, type IconName } from '../Icon';
import type { BranchesResult, WorktreeEntry } from '../GitOpsDialogs';
import type { MergeDialogPreset } from '../MergeBranchDialog';
import { openMenu } from '../Overlay';
import { PrStatusBadge } from '../PrDialogs';
import { sideChatTitle, sideTabPath } from '../SideChatTab';
import { WorktreeHookBanner } from '../WorktreeSpaceModal';
import { LineStat } from '../fileIcons';
import { openGitDockActionsMenu } from './fileMenus';
import type { ConflictStatusState } from './useGitActions';
import { baseName, norm, type GitInfo } from './utils';

const tx = getT('filePanel');

export function GitContextBar({
  hostId,
  cwd,
  baseCwd,
  sessionId,
  standalone,
  git,
  worktrees,
  branchesInfo,
  wtLabel,
  isOtherWorktree,
  bwOpen,
  bwBtnRef,
  prRefreshTick,
  fetching,
  gitBusy,
  onToggleBwPopover,
  onSwitchWorktree,
  onPull,
  onFetch,
}: {
  hostId: string;
  cwd: string;
  baseCwd?: string;
  sessionId: string;
  standalone?: boolean;
  git: GitInfo;
  worktrees: WorktreeEntry[];
  branchesInfo: BranchesResult | null;
  wtLabel: string;
  isOtherWorktree: boolean;
  bwOpen: boolean;
  bwBtnRef: RefObject<HTMLButtonElement | null>;
  prRefreshTick: number;
  fetching: boolean;
  gitBusy: boolean;
  onToggleBwPopover: () => void;
  onSwitchWorktree?: (targetPath: string) => void;
  onPull: () => void;
  onFetch: () => void;
}) {
  const curWt = worktrees.find((w) => w.isCurrent || norm(w.path) === norm(cwd));
  const curBr = branchesInfo?.branches.find((b) => b.current || (!!git.branch && b.name === git.branch));
  const aheadCount = git.hasTrack ? (git.ahead ?? 0) : (curBr?.ahead ?? curWt?.ahead ?? 0);
  const behindCount = git.hasTrack ? (git.behind ?? 0) : (curBr?.behind ?? curWt?.behind ?? 0);
  const inLinkedWt = isOtherWorktree || (!!curWt && !curWt.isMain);
  const pullOnly = behindCount > 0 && aheadCount === 0;

  return (
    <div className={`wp-ctx-bar ${isOtherWorktree ? 'other' : ''}`}>
      <button
        ref={bwBtnRef}
        type="button"
        className={`wp-ctx-branch truncate ${isOtherWorktree ? 'other' : ''} ${bwOpen ? 'open' : ''}`}
        aria-expanded={bwOpen}
        aria-haspopup="dialog"
        title={onSwitchWorktree && worktrees.length > 1 ? tx('switchBranchOrWorktree') : tx('switchOrCreateBranch')}
        onClick={onToggleBwPopover}
      >
        <Icon name={inLinkedWt ? 'git-worktree' : 'git-branch'} size={12} />
        <span className="truncate">{git.branch || wtLabel || 'HEAD'}</span>
        <Icon name="down" size={10} />
      </button>
      <div className="grow" />
      <WorktreeHookBanner hostId={hostId} cwd={cwd} />
      <PrStatusBadge
        hostId={hostId}
        cwd={cwd}
        sessionId={standalone ? undefined : sessionId}
        branch={git.branch}
        onRefreshTrigger={prRefreshTick}
      />
      {onSwitchWorktree && isOtherWorktree && baseCwd && (
        <button
          type="button"
          className="wp-wt-back"
          title={tx('backToSessionDir')}
          onClick={() => onSwitchWorktree(baseCwd)}
        >
          <Icon name="back" size={11} />
          <span>{tx('mainDirShort')}</span>
        </button>
      )}
      <button
        type="button"
        className={`wp-ctx-sync ${fetching || gitBusy ? 'spinning' : ''}`}
        disabled={fetching || gitBusy}
        title={pullOnly ? tx('pullSyncAction') : tx('fetchRemotesAction')}
        aria-label={pullOnly ? tx('pullSyncAction') : tx('fetchRemotesAction')}
        onClick={() => (pullOnly ? onPull() : onFetch())}
      >
        <Icon name="refresh" size={11} />
        {aheadCount > 0 && <span className="mono">↑{aheadCount}</span>}
        {behindCount > 0 && <span className="mono">↓{behindCount}</span>}
      </button>
    </div>
  );
}

export function NewWorktreeNotice({
  worktree,
  onSwitch,
  onDismiss,
}: {
  worktree: WorktreeEntry;
  onSwitch: (path: string) => void;
  onDismiss: () => void;
}) {
  return (
    <div className="wp-wt-notice">
      <span className="truncate" title={worktree.path}>
        {tx('newWorktreeDetected', { name: worktree.branch || baseName(worktree.path) })}
      </span>
      <button type="button" className="wp-wt-notice-act" onClick={() => onSwitch(worktree.path)}>
        {tx('switchToWorktree')}
      </button>
      <button type="button" className="icon-btn" title={tx('close')} onClick={onDismiss}>
        <Icon name="x" size={11} />
      </button>
    </div>
  );
}

export function ChangesScopeStrip({
  diffScope,
  uncommittedCount,
  effBranchBase,
  turnCheckpoints,
  activeTurnCkpt,
  totals,
  changedCount,
  combinedDiffCount,
  combinedDiffOpen,
  discarding,
  onSelectUncommitted,
  onClickBranchTab,
  onClickTurnTab,
  onToggleCombinedDiff,
  onDiscardAllUncommitted,
}: {
  diffScope: 'uncommitted' | 'branch' | 'turn';
  uncommittedCount: number;
  effBranchBase: string;
  turnCheckpoints: TurnCheckpoint[];
  activeTurnCkpt: TurnCheckpoint | null;
  totals: { a: number; d: number } | null;
  changedCount: number;
  combinedDiffCount: number;
  combinedDiffOpen: boolean;
  discarding: boolean;
  onSelectUncommitted: () => void;
  onClickBranchTab: (e: ReactMouseEvent<HTMLElement>) => void;
  onClickTurnTab: (e: ReactMouseEvent<HTMLElement>) => void;
  onToggleCombinedDiff: () => void;
  onDiscardAllUncommitted: () => void;
}) {
  return (
    <div className="wp-scope-strip">
      <div className="wp-scope-tabs" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={diffScope === 'uncommitted'}
          className={`wp-scope-tab ${diffScope === 'uncommitted' ? 'active' : ''}`}
          onClick={onSelectUncommitted}
        >
          <span>{tx('diffScopeUncommitted')}</span>
          {uncommittedCount > 0 && <span className="wp-scope-cnt">{uncommittedCount}</span>}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={diffScope === 'branch'}
          className={`wp-scope-tab ${diffScope === 'branch' ? 'active' : ''}`}
          title={
            diffScope === 'branch'
              ? tx('changeBaseBranch')
              : effBranchBase
                ? tx('diffScopeBranchVs', { base: effBranchBase })
                : tx('diffScopeBranch')
          }
          onClick={onClickBranchTab}
        >
          <span className="truncate">
            {effBranchBase ? tx('diffScopeBranchVs', { base: effBranchBase }) : tx('diffScopeBranch')}
          </span>
          {diffScope === 'branch' && <Icon name="down" size={10} />}
        </button>
        {turnCheckpoints.length > 0 && activeTurnCkpt && (
          <button
            type="button"
            role="tab"
            aria-selected={diffScope === 'turn'}
            className={`wp-scope-tab ${diffScope === 'turn' ? 'active' : ''}`}
            title={
              diffScope === 'turn'
                ? tx('changeTurnCheckpoint')
                : tx('diffScopeTurnN', { n: activeTurnCkpt.turn })
            }
            onClick={onClickTurnTab}
          >
            <span>{tx('diffScopeTurnN', { n: activeTurnCkpt.turn })}</span>
            {diffScope === 'turn' && turnCheckpoints.length > 1 && <Icon name="down" size={10} />}
          </button>
        )}
      </div>
      <div className="wp-scope-right">
        {totals && changedCount > 0 && <LineStat a={totals.a} d={totals.d} />}
        {combinedDiffCount > 0 && (
          <button
            type="button"
            className={`icon-btn wp-scope-act ${combinedDiffOpen ? 'active' : ''}`}
            title={tx('combinedDiffTitle')}
            aria-label={tx('combinedDiffTitle')}
            onClick={onToggleCombinedDiff}
          >
            <Icon name="layers" size={13} />
          </button>
        )}
        {diffScope === 'uncommitted' && uncommittedCount > 0 && (
          <button
            type="button"
            className="icon-btn wp-scope-act"
            title={tx('discardAllChanges')}
            aria-label={tx('discardAllChanges')}
            disabled={discarding}
            onClick={onDiscardAllUncommitted}
          >
            <Icon name="rotate-l" size={13} />
          </button>
        )}
      </div>
    </div>
  );
}

export function GitConflictBanner({
  conflictStatus,
  gitBusy,
  standalone,
  onAbort,
  onResolveWithAi,
}: {
  conflictStatus: ConflictStatusState;
  gitBusy: boolean;
  standalone?: boolean;
  onAbort: () => void;
  onResolveWithAi: () => void;
}) {
  return (
    <div className="wp-conflict-banner" role="alert">
      <div className="wp-conflict-head">
        <Icon name="alert" size={13} />
        <strong>
          {tx('gitConflictBannerTitle', {
            op: conflictStatus.operation || 'merge',
            count: conflictStatus.files.length,
          })}
        </strong>
      </div>
      {conflictStatus.files.length > 0 && (
        <div className="wp-conflict-files mono small">
          {conflictStatus.files.slice(0, 6).join(', ')}
          {conflictStatus.files.length > 6 ? ` +${conflictStatus.files.length - 6}` : ''}
        </div>
      )}
      <div className="wp-conflict-acts">
        <button type="button" className="btn small" disabled={gitBusy} onClick={onAbort}>
          {tx('abortConflictBtn')}
        </button>
        {!standalone && (
          <button type="button" className="btn small primary" onClick={onResolveWithAi}>
            <Icon name="bolt" size={12} />
            <span>{tx('resolveWithAiBtn')}</span>
          </button>
        )}
      </div>
    </div>
  );
}

export function ReviewOverviewBar({
  hostId,
  sessionId,
  activeReviewInfo,
  activeReviewId,
  activeReviewMeta,
  activeReviewBusy,
  hasStructuredBlock,
  totals,
  reviewOnlyFilter,
  reviewSessions,
  onOpenSideChat,
  onToggleReviewOnly,
}: {
  hostId: string;
  sessionId: string;
  activeReviewInfo: SessionInfo;
  activeReviewId: string | null;
  activeReviewMeta: ReviewSessionMeta | null;
  activeReviewBusy: boolean;
  hasStructuredBlock: boolean;
  totals: { high: number; medium: number; low: number; total: number; open: number };
  reviewOnlyFilter: boolean;
  reviewSessions: SessionInfo[];
  onOpenSideChat: (path: string) => void;
  onToggleReviewOnly: () => void;
}) {
  const hello = hostStatus(hostId).hello;
  const badge = resolveSessionBadge(activeReviewInfo, hello?.agents, hello?.acpAgents);

  return (
    <div className="wp-review-ov-bar">
      <button
        type="button"
        className="wp-review-ov-main"
        onClick={() => onOpenSideChat(sideTabPath(activeReviewInfo.id))}
        title={activeReviewMeta?.scopeLabel ?? tx('reviewTabPrefix')}
      >
        <ToolBadge tool={badge.tool} size={13} label={badge.label} color={badge.color} />
        {activeReviewBusy ? (
          <span className="wp-review-ov-stat">
            <span className="spinner mini" />
            <span>{tx('reviewOverviewRunning')}</span>
          </span>
        ) : hasStructuredBlock ? (
          totals.total > 0 ? (
            <span className="wp-review-ov-counts">
              {totals.high > 0 && <span className="wp-review-sev sev-high">{totals.high}</span>}
              {totals.medium > 0 && <span className="wp-review-sev sev-medium">{totals.medium}</span>}
              {totals.low > 0 && <span className="wp-review-sev sev-low">{totals.low}</span>}
            </span>
          ) : (
            <span className="wp-review-ov-clean">{tx('reviewNoIssuesFound')}</span>
          )
        ) : (
          <span className="truncate muted small">{activeReviewMeta?.scopeLabel ?? tx('reviewTabPrefix')}</span>
        )}
      </button>
      <div className="wp-review-ov-acts">
        {totals.total > 0 && (
          <button
            type="button"
            className={`wp-review-chip ${reviewOnlyFilter ? 'active' : ''}`}
            onClick={onToggleReviewOnly}
          >
            {tx('reviewOnlyWithIssues')}
          </button>
        )}
        {reviewSessions.length > 1 && (
          <button
            type="button"
            className="icon-btn"
            title={tx('reviewSwitchRun')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              openMenu(
                { clientX: r.right - 220, clientY: r.bottom + 4 },
                reviewSessions.map((rs) => ({
                  label: sideChatTitle(rs),
                  icon: 'aiReview',
                  active: rs.id === activeReviewId,
                  hint:
                    rs.review?.scopeLabel ??
                    sessionToolLabel(rs, hostStatus(hostId).hello?.acpAgents, hostStatus(hostId).hello?.agents),
                  run: () => setActiveReviewId(hostId, sessionId, rs.id),
                })),
              );
            }}
          >
            <Icon name="down" size={11} />
          </button>
        )}
      </div>
    </div>
  );
}

export function GitCommitDock({
  hostId,
  cwd,
  standalone,
  git,
  curWt,
  commitFileCount,
  aheadCount,
  behindCount,
  canOpenMerge,
  mergeTargetForDock,
  showAdaptiveMerge,
  busyDock,
  preferCommitPush,
  onSetPreferCommitPush,
  onOpenCommit,
  onPush,
  onPull,
  onFetch,
  onOpenMergeDialog,
  onOpenReview,
}: {
  hostId: string;
  cwd: string;
  standalone?: boolean;
  git: GitInfo;
  curWt: WorktreeEntry | undefined;
  commitFileCount: number;
  aheadCount: number;
  behindCount: number;
  canOpenMerge: boolean;
  mergeTargetForDock: string;
  showAdaptiveMerge: boolean;
  busyDock: boolean;
  preferCommitPush: boolean;
  onSetPreferCommitPush: (v: boolean) => void;
  onOpenCommit: (push: boolean) => void;
  onPush: (forceWithLease?: boolean) => void;
  onPull: () => void;
  onFetch: () => void;
  onOpenMergeDialog: (preset: MergeDialogPreset) => void;
  onOpenReview: () => void;
}) {
  let splitPrimary = false;
  let splitIcon: IconName = 'refresh';
  let splitLabel: string = tx('syncBtnShort');
  let splitTitle: string = tx('fetchRemotesAction');
  let splitRun: () => void = () => onFetch();

  if (commitFileCount > 0) {
    splitPrimary = true;
    splitIcon = 'git-commit';
    splitLabel = preferCommitPush
      ? tx('commitAndPushCount', { n: commitFileCount })
      : tx('commitOnlyCount', { n: commitFileCount });
    splitTitle = tx('commitChanges');
    splitRun = () => onOpenCommit(preferCommitPush);
  } else if (behindCount > 0 && aheadCount === 0) {
    splitPrimary = true;
    splitIcon = 'download';
    splitLabel = tx('pullBehindBtn', { n: behindCount });
    splitTitle = tx('pullSyncAction');
    splitRun = () => onPull();
  } else if (aheadCount > 0) {
    splitPrimary = true;
    splitIcon = 'upload';
    splitLabel = tx('pushAheadBtn', { n: aheadCount });
    splitTitle = tx('pushBranch');
    splitRun = () => onPush(false);
  } else if (showAdaptiveMerge) {
    splitPrimary = false;
    splitIcon = 'git-merge';
    splitLabel = tx('mergeSubmitMergeBtn', { target: mergeTargetForDock });
    splitTitle = tx('mergeBranchMenuItem');
    splitRun = () =>
      onOpenMergeDialog({
        anchorBranch: git.branch,
        anchorCwd: cwd,
        anchorWorktree: curWt ?? null,
        direction: 'into-target',
      });
  }

  return (
    <div className="wp-git-dock">
      <div className="wp-git-dock-cta">
        <div className={`wp-dock-split ${splitPrimary ? 'primary' : ''}`}>
          <button
            type="button"
            className="wp-dock-split-main"
            disabled={busyDock}
            title={splitTitle}
            onClick={splitRun}
          >
            {busyDock ? <span className="spinner mini" /> : <Icon name={splitIcon} size={13} />}
            <span className="truncate">{splitLabel}</span>
          </button>
          <button
            type="button"
            className="wp-dock-split-chev"
            disabled={busyDock}
            title={tx('gitActionsMenuTip')}
            aria-label={tx('gitActionsMenuTip')}
            onClick={(e) =>
              openGitDockActionsMenu(e, {
                hostId,
                cwd,
                git,
                curWt,
                commitFileCount,
                aheadCount,
                behindCount,
                busyDock,
                preferCommitPush,
                canOpenMerge,
                mergeTargetForDock,
                onSetPreferCommitPush,
                onOpenCommit,
                onPush: (force) => onPush(force),
                onPull,
                onFetch,
                onOpenMergeDialog,
              })
            }
          >
            <Icon name="down" size={11} />
          </button>
        </div>
        {!standalone && (
          <button type="button" className="wp-dock-btn ai" title={tx('crossToolReviewTitle')} onClick={onOpenReview}>
            <Icon name="aiReview" size={13} />
            <span>{tx('reviewBtn')}</span>
          </button>
        )}
      </div>
    </div>
  );
}
