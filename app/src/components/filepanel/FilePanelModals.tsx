import type { RefObject } from 'react';
import { hasTextBuffer, isDiskBackedTabKey, stripDiffTabPrefix, type OpenFile } from '../../fileTabPredicates';
import { navigate, openNewSession } from '../../store';
import { sessionAgentId, type NavLocation, type NavReferencesResult, type SessionInfo } from '../../types';
import { DefinitionPicker, PeekReferences } from '../CodeNavOverlays';
import type { NavCoords } from '../EditorCodeNav';
import {
  BranchWorktreePopover,
  CommitDialog,
  NewWorktreeDialog,
  type BranchesResult,
  type CommitFileItem,
  type WorktreeEntry,
} from '../GitOpsDialogs';
import type { MergeDialogPreset } from '../MergeBranchDialog';
import { QuickOpen, type QuickMode } from '../QuickOpen';
import { ReviewLaunchDialog, type ReviewLaunchPreset } from '../ReviewTab';
import { sideTabPath } from '../SideChatTab';
import { openWorktreeSpaceModal } from '../WorktreeSpaceModal';
import { baseName, type BranchDiffInfo, type GitInfo, type NavPoint } from './utils';

export interface FilePanelModalsProps {
  hostId: string;
  cwd: string;
  root: string | null;
  sessionId: string;
  standalone?: boolean;
  file: OpenFile | null;
  curDiskPath: string | null;
  tabs: string[];
  git: GitInfo | null;
  sessInfo: SessionInfo | undefined;
  hostSessions: SessionInfo[];
  worktrees: WorktreeEntry[];
  wtDefaultBranch: string | null;
  effDefaultBranch: string;
  effBranchBase: string;
  branchesInfo: BranchesResult | null;
  branchesLoading: boolean;
  fetching: boolean;
  diffScope: 'uncommitted' | 'branch' | 'turn';
  branchDiff: BranchDiffInfo | null;
  uncommittedCount: number;
  branchCount: number;
  commitFiles: CommitFileItem[];
  quick: QuickMode | null;
  commitOpen: boolean;
  commitDefaultPush: boolean;
  newWtOpen: boolean;
  newWtBase: string | null;
  reviewPreset: ReviewLaunchPreset | null;
  bwOpen: boolean;
  bwBtnRef: RefObject<HTMLButtonElement | null>;
  mainRef: RefObject<HTMLDivElement | null>;
  navPicker: {
    symbol: string;
    locations: NavLocation[];
    coords: NavCoords;
    origin: NavPoint;
    originNavPath: string;
  } | null;
  navPeek: {
    symbol: string;
    loading: boolean;
    result: NavReferencesResult | null;
    coords: NavCoords;
    origin: NavPoint;
    originNavPath: string;
  } | null;
  rel: (p: string) => string;
  relOpen: (r: string) => string;
  onOpenFile: (path: string) => void;
  onQuickGoto: (line: number) => void;
  onCloseQuick: () => void;
  onCommitted: () => void;
  onCloseCommit: () => void;
  onWorktreeCreated: (wtPath: string, branch: string, openSess: boolean) => void;
  onCloseNewWt: () => void;
  onCloseReviewPreset: () => void;
  onSwitchWorktree?: (path: string) => void;
  onCheckoutBranch: (branch: string) => void;
  onCreateBranch: (base?: string) => void;
  onCreateWorktree: (base?: string) => void;
  onOpenBranchInWorktree: (branch: string) => void;
  onOpenMergeDialog: (preset: MergeDialogPreset) => void;
  onCompareBranch: (branch: string) => void;
  onRenameBranch: (branch: string) => void;
  onDeleteBranch: (branch: string) => void;
  onDeleteWorktree: (wt: WorktreeEntry) => void;
  onCleanupMergedWorktrees: (candidates: WorktreeEntry[]) => void;
  onFetch: () => void;
  onCopy: (p: string) => void;
  onCloseBw: () => void;
  onCancelPendingNav: () => void;
  onJumpToNavTarget: (
    origin: NavPoint,
    originNavPath: string,
    absPath: string,
    line: number,
    col: number,
    len: number,
  ) => void;
  onOpenPeekInSearch: (sym: string) => void;
}

export function FilePanelModals(p: FilePanelModalsProps) {
  return (
    <>
      {p.quick !== null && p.root && (
        <QuickOpen
          hostId={p.hostId}
          root={p.root}
          initial={p.quick}
          recent={[
            ...new Set(
              [...p.tabs]
                .reverse()
                .filter((t) => isDiskBackedTabKey(t))
                .map((t) => p.rel(stripDiffTabPrefix(t))),
            ),
          ]}
          current={
            p.file && hasTextBuffer(p.file)
              ? { name: baseName(p.curDiskPath ?? p.file.path), text: p.file.draft, lines: p.file.draft.split('\n').length }
              : null
          }
          onOpen={(r) => p.onOpenFile(p.relOpen(r))}
          onGoto={p.onQuickGoto}
          onClose={p.onCloseQuick}
        />
      )}
      {p.commitOpen && p.git && (
        <CommitDialog
          hostId={p.hostId}
          cwd={p.cwd}
          sessionId={p.standalone ? undefined : p.sessionId}
          branch={p.git.branch}
          defaultBranch={p.branchesInfo?.defaultBranch ?? p.wtDefaultBranch}
          defaultPush={p.commitDefaultPush}
          files={p.commitFiles}
          onCommitted={p.onCommitted}
          onClose={p.onCloseCommit}
        />
      )}
      {p.newWtOpen && p.git && (
        <NewWorktreeDialog
          hostId={p.hostId}
          cwd={p.cwd}
          defaultBase={p.newWtBase || p.git.branch || p.effDefaultBranch}
          branchesInfo={p.branchesInfo}
          worktrees={p.worktrees}
          canOpenSession={!p.standalone}
          onCreated={p.onWorktreeCreated}
          onClose={p.onCloseNewWt}
        />
      )}
      {p.reviewPreset && !p.standalone && p.git && (
        <ReviewLaunchDialog
          hostId={p.hostId}
          cwd={p.cwd}
          parentSessionId={p.sessionId}
          currentAgent={sessionAgentId(p.sessInfo)}
          currentTool={p.sessInfo?.tool}
          parentPermissionMode={p.sessInfo?.permissionMode}
          currentBranch={p.git.branch}
          branchesInfo={p.branchesInfo}
          defaultScope={p.diffScope === 'branch' ? 'branch' : 'uncommitted'}
          branchBase={p.effBranchBase || undefined}
          branchMergeBase={p.branchDiff?.mergeBase || undefined}
          uncommittedCount={p.uncommittedCount}
          branchCount={p.branchCount}
          preset={p.reviewPreset}
          onStarted={(rsid) => {
            p.onOpenFile(sideTabPath(rsid));
          }}
          onClose={p.onCloseReviewPreset}
        />
      )}
      {p.bwOpen && p.bwBtnRef.current && p.git && (
        <BranchWorktreePopover
          anchor={p.bwBtnRef.current}
          cwd={p.cwd}
          standalone={p.standalone}
          worktrees={p.worktrees}
          currentBranch={p.git.branch}
          defaultBranch={p.wtDefaultBranch}
          sessionBaseBranch={p.sessInfo?.worktree?.baseBranch ?? null}
          branchesInfo={p.branchesInfo}
          loadingBranches={p.branchesLoading}
          fetching={p.fetching}
          hostSessions={p.hostSessions}
          currentSessionId={p.sessionId}
          onSwitchWorktree={p.onSwitchWorktree}
          onJumpToSession={(sid) => navigate({ kind: 'session', hostId: p.hostId, sessionId: sid })}
          onNewSessionAt={p.standalone ? undefined : (wtPath) => openNewSession({ hostId: p.hostId, cwd: wtPath })}
          onCheckoutBranch={p.onCheckoutBranch}
          onCreateBranch={p.onCreateBranch}
          onCreateWorktree={p.onCreateWorktree}
          onOpenBranchInWorktree={p.onOpenBranchInWorktree}
          onOpenMergeDialog={p.onOpenMergeDialog}
          onCompareBranch={p.onCompareBranch}
          onRenameBranch={p.onRenameBranch}
          onDeleteBranch={p.onDeleteBranch}
          onDeleteWorktree={p.onDeleteWorktree}
          onCleanupMergedWorktrees={p.onCleanupMergedWorktrees}
          onManageWorktreeSpace={() => openWorktreeSpaceModal(p.hostId)}
          onFetch={p.onFetch}
          onCopyPath={p.onCopy}
          onClose={p.onCloseBw}
        />
      )}
      {p.navPicker && (
        <DefinitionPicker
          symbol={p.navPicker.symbol}
          locations={p.navPicker.locations}
          coords={p.navPicker.coords}
          onPick={(loc) => {
            const orig = p.navPicker!.origin;
            const origNavPath = p.navPicker!.originNavPath;
            p.onCancelPendingNav();
            p.onJumpToNavTarget(orig, origNavPath, loc.absPath, loc.line, loc.col, loc.len);
          }}
          onClose={p.onCancelPendingNav}
        />
      )}
      {p.navPeek && (
        <PeekReferences
          symbol={p.navPeek.symbol}
          loading={p.navPeek.loading}
          result={p.navPeek.result}
          coords={p.navPeek.coords}
          containerWidth={p.mainRef.current?.clientWidth ?? 640}
          onJump={(hit) => {
            const orig = p.navPeek!.origin;
            const origNavPath = p.navPeek!.originNavPath;
            p.onCancelPendingNav();
            p.onJumpToNavTarget(orig, origNavPath, hit.absPath, hit.line, hit.col, hit.len);
          }}
          onOpenInSearch={p.onOpenPeekInSearch}
          onClose={p.onCancelPendingNav}
        />
      )}
    </>
  );
}
