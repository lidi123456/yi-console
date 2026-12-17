import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import {
  buildDefaultSquashMessage,
  inspectWorktreeSessionBinding,
  pickDefaultMergeTarget,
  resolveTargetOnDirectionSwap,
  resolveWorktreeBaseBranch,
  type MergeDirection,
  type MergeStrategy,
} from '../mergeDialogModel';
import { isUnknownMethod, rpcErrorDetail, rpcErrorKey } from '../rpcError';
import { errorToast, errText, toast } from '../store';
import { rpc } from '../transport';
import type { SessionInfo } from '../types';
import type { BranchesResult, WorktreeEntry } from './GitOpsDialogs';
import { Icon } from './Icon';

const tx = getT('filePanel');
const normPath = (p: string) => p.replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();

export interface MergeDialogPreset {
  anchorBranch: string;
  anchorCwd: string;
  anchorWorktree?: WorktreeEntry | null;
  direction: MergeDirection;
  otherBranch?: string | null;
  strategy?: MergeStrategy;
}

export interface MergePreviewResult {
  source: string;
  target: string;
  sameBranch: boolean;
  alreadyUpToDate: boolean;
  commitsAhead: number;
  commitsBehind: number;
  canFastForward: boolean;
  commitSubjects?: string[];
  sourceDirtyCount: number;
  sourceWorktreePath?: string | null;
  targetDirtyCount: number;
  targetWorktreePath?: string | null;
  fallbackMainDirty?: boolean;
  targetHasUpstream: boolean;
  targetUpstream?: string | null;
  hasRemote: boolean;
  conflictCheckSupported: boolean;
  hasConflicts: boolean;
  conflictFiles?: string[];
}

interface BranchOption {
  name: string;
  isRemote: boolean;
  tag?: string;
  tagAccent?: boolean;
}

export function MergeBranchDialog({
  hostId,
  panelCwd,
  preset,
  branchesInfo,
  worktrees,
  defaultBranch,
  sessionBaseBranch,
  hostSessions,
  currentSessionId,
  onApproveArchiveHook,
  onSwitchWorktree,
  onMerged,
  onConflictsKept,
  onClose,
}: {
  hostId: string;
  panelCwd: string;
  preset: MergeDialogPreset;
  branchesInfo: BranchesResult | null;
  worktrees: WorktreeEntry[];
  defaultBranch?: string | null;
  sessionBaseBranch?: string | null;
  hostSessions: SessionInfo[];
  currentSessionId?: string;
  onApproveArchiveHook: (repoCwd: string) => Promise<string | undefined>;
  onSwitchWorktree?: (targetPath: string) => void;
  onMerged: () => void;
  onConflictsKept: () => void;
  onClose: () => void;
}) {
  const [, lang] = useLang();
  const effDefaultBranch = defaultBranch || branchesInfo?.defaultBranch || '';
  const anchorBranch = preset.anchorBranch;
  const anchorCwd = preset.anchorCwd;

  const anchorWt = useMemo(
    () =>
      preset.anchorWorktree ??
      worktrees.find((w) => normPath(w.path) === normPath(anchorCwd)) ??
      worktrees.find((w) => w.branch === anchorBranch) ??
      null,
    [preset.anchorWorktree, worktrees, anchorCwd, anchorBranch],
  );

  const anchorBaseBranch = useMemo(
    () =>
      resolveWorktreeBaseBranch(
        anchorWt?.path ?? anchorCwd,
        hostSessions,
        normPath(anchorCwd) === normPath(panelCwd) ? sessionBaseBranch : null,
      ),
    [anchorWt?.path, anchorCwd, hostSessions, panelCwd, sessionBaseBranch],
  );

  const localBranchNames = useMemo(
    () => (branchesInfo?.branches ?? []).map((b) => b.name).filter(Boolean),
    [branchesInfo?.branches],
  );
  const remoteBranchNames = useMemo(
    () => (branchesInfo?.remoteBranches ?? []).filter(Boolean),
    [branchesInfo?.remoteBranches],
  );
  const worktreeByBranch = useMemo(() => {
    const m = new Map<string, WorktreeEntry>();
    for (const w of worktrees) {
      if (w.branch && !w.prunable) m.set(w.branch, w);
    }
    return m;
  }, [worktrees]);

  const initialDirection: MergeDirection = preset.direction;
  const initialStrategy: MergeStrategy = (() => {
    if (initialDirection === 'into-target') {
      return preset.strategy === 'squash' ? 'squash' : 'merge';
    }
    return preset.strategy === 'rebase' ? 'rebase' : 'merge';
  })();
  const initialOther = (() => {
    if (preset.otherBranch && preset.otherBranch !== anchorBranch) return preset.otherBranch;
    return pickDefaultMergeTarget(anchorBranch, localBranchNames, anchorBaseBranch, effDefaultBranch);
  })();

  const [direction, setDirection] = useState<MergeDirection>(initialDirection);
  const [strategy, setStrategy] = useState<MergeStrategy>(initialStrategy);
  const [otherBranch, setOtherBranch] = useState<string>(initialOther);
  const [squashMsg, setSquashMsg] = useState<string>('');
  const squashMsgDirtyRef = useRef(false);

  const [pushAfter, setPushAfter] = useState(false);
  const [cleanupAfter, setCleanupAfter] = useState(false);

  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerQuery, setPickerQuery] = useState('');
  const [pickerIdx, setPickerIdx] = useState(0);
  const pickerWrapRef = useRef<HTMLDivElement>(null);
  const pickerInputRef = useRef<HTMLInputElement>(null);
  const squashRef = useRef<HTMLTextAreaElement>(null);

  const modalRef = useRef<HTMLDivElement>(null);
  const [previewState, setPreviewState] = useState<{
    pairKey: string;
    fullKey: string;
    data: MergePreviewResult;
  } | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewFallbackKey, setPreviewFallbackKey] = useState<string | null>(null);
  const [previewTick, setPreviewTick] = useState(0);
  const previewSeqRef = useRef(0);

  const [runtimeConflict, setRuntimeConflict] = useState<{ target: string; files: string[] } | null>(null);
  const [busy, setBusy] = useState(false);
  const [resolvingReverse, setResolvingReverse] = useState(false);

  // Register modal back handler first, then nested picker back handler on top (LIFO in back.ts)
  const handleClose = () => {
    if (busy || resolvingReverse) return;
    onClose();
  };
  useBack(true, handleClose);
  useBack(pickerOpen, () => setPickerOpen(false));

  // Focus dialog on mount so pressing Enter immediately executes the smart default merge
  useEffect(() => {
    requestAnimationFrame(() => {
      if (initialDirection === 'into-target' && initialStrategy === 'squash') {
        squashRef.current?.focus();
      } else {
        modalRef.current?.focus();
      }
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // If branchesInfo arrived after modal opened and no otherBranch was chosen yet, fill default target
  useEffect(() => {
    if (otherBranch || !localBranchNames.length) return;
    const def = pickDefaultMergeTarget(anchorBranch, localBranchNames, anchorBaseBranch, effDefaultBranch);
    if (def) setOtherBranch(def);
  }, [otherBranch, localBranchNames, anchorBranch, anchorBaseBranch, effDefaultBranch]);

  const sourceBranch = direction === 'into-target' ? anchorBranch : otherBranch;
  const targetBranch = direction === 'into-target' ? otherBranch : anchorBranch;
  const previewPairKey =
    sourceBranch && targetBranch && sourceBranch !== targetBranch
      ? `${hostId}|${anchorCwd}|${direction}|${sourceBranch}|${targetBranch}`
      : '';
  const previewFullKey = previewPairKey ? `${previewPairKey}|${strategy}|${previewTick}` : '';
  const preview = previewState && previewState.fullKey === previewFullKey ? previewState.data : null;
  const previewReady = !!previewFullKey && (preview !== null || previewFallbackKey === previewFullKey);

  // Reset manual squash edit flag whenever source/target pair changes
  useEffect(() => {
    squashMsgDirtyRef.current = false;
    setSquashMsg('');
    setRuntimeConflict(null);
  }, [sourceBranch, targetBranch, direction]);

  // Fetch dry-run merge preview whenever branch pair, strategy, or refresh tick changes
  useEffect(() => {
    if (!previewFullKey || !sourceBranch || !targetBranch || sourceBranch === targetBranch) {
      setPreviewState(null);
      setPreviewFallbackKey(null);
      setPreviewLoading(false);
      return;
    }
    let cancelled = false;
    const seq = ++previewSeqRef.current;
    const reqPairKey = previewPairKey;
    const reqFullKey = previewFullKey;
    setPreviewState((cur) => (cur && cur.fullKey === reqFullKey ? cur : null));
    setPreviewFallbackKey((cur) => (cur === reqFullKey ? cur : null));
    setPreviewLoading(true);
    rpc<MergePreviewResult>(hostId, 'git.mergePreview', {
      cwd: anchorCwd,
      source: sourceBranch,
      target: targetBranch,
      mode: strategy,
    })
      .then((res) => {
        if (cancelled || previewSeqRef.current !== seq) return;
        setPreviewState({ pairKey: reqPairKey, fullKey: reqFullKey, data: res });
        setPreviewFallbackKey(null);
        setPreviewLoading(false);
        if (!squashMsgDirtyRef.current && direction === 'into-target') {
          setSquashMsg(buildDefaultSquashMessage(sourceBranch, res.commitSubjects, res.commitsAhead));
        }
      })
      .catch((err) => {
        if (cancelled || previewSeqRef.current !== seq) return;
        setPreviewState(null);
        setPreviewFallbackKey(reqFullKey);
        setPreviewLoading(false);
        if (isUnknownMethod(err) && !squashMsgDirtyRef.current && direction === 'into-target') {
          setSquashMsg(buildDefaultSquashMessage(sourceBranch, null, null));
        }
      });
    return () => {
      cancelled = true;
    };
  }, [hostId, anchorCwd, sourceBranch, targetBranch, strategy, direction, previewPairKey, previewFullKey, previewTick]);

  // Ensure squash message has a sensible fallback once preview settles (or falls back on older daemons)
  useEffect(() => {
    if (
      direction === 'into-target' &&
      strategy === 'squash' &&
      previewReady &&
      !squashMsgDirtyRef.current &&
      !squashMsg
    ) {
      setSquashMsg(buildDefaultSquashMessage(sourceBranch, preview?.commitSubjects, preview?.commitsAhead));
    }
  }, [direction, strategy, previewReady, squashMsg, sourceBranch, preview]);

  // Close branch picker on outside click or Esc
  useEffect(() => {
    if (!pickerOpen) return;
    requestAnimationFrame(() => pickerInputRef.current?.focus());
    const onDown = (e: MouseEvent) => {
      if (pickerWrapRef.current?.contains(e.target as Node)) return;
      setPickerOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !isImeComposing(e)) {
        e.preventDefault();
        e.stopImmediatePropagation();
        setPickerOpen(false);
      }
    };
    window.addEventListener('mousedown', onDown);
    window.addEventListener('keydown', onKey, true);
    return () => {
      window.removeEventListener('mousedown', onDown);
      window.removeEventListener('keydown', onKey, true);
    };
  }, [pickerOpen]);

  // Modal Escape key when picker is closed
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || isImeComposing(e) || pickerOpen) return;
      if (document.querySelector('.dlg-bg')) return;
      e.preventDefault();
      handleClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pickerOpen, busy, resolvingReverse]);

  // Sorted & filtered branch choices for the picker
  const { localOptions, remoteOptions, allOptions } = useMemo(() => {
    const q = pickerQuery.trim().toLowerCase();
    const locals: BranchOption[] = localBranchNames
      .filter((name) => name !== anchorBranch && (!q || name.toLowerCase().includes(q)))
      .map((name) => {
        if (anchorBaseBranch && name === anchorBaseBranch) {
          return { name, isRemote: false, tag: tx('mergeBaseBranchTag'), tagAccent: true };
        }
        if (effDefaultBranch && name === effDefaultBranch) {
          return { name, isRemote: false, tag: tx('defaultBranchTag') };
        }
        if (worktreeByBranch.has(name)) {
          return { name, isRemote: false, tag: tx('worktreeTag') };
        }
        return { name, isRemote: false };
      })
      .sort((a, b) => {
        const rank = (x: BranchOption) => {
          if (anchorBaseBranch && x.name === anchorBaseBranch) return 0;
          if (effDefaultBranch && x.name === effDefaultBranch) return 1;
          if (worktreeByBranch.has(x.name)) return 2;
          return 3;
        };
        const ra = rank(a);
        const rb = rank(b);
        return ra !== rb ? ra - rb : 0;
      });

    const remotes: BranchOption[] =
      direction === 'into-current'
        ? remoteBranchNames
            .filter((name) => !q || name.toLowerCase().includes(q))
            .map((name) => ({ name, isRemote: true }))
        : [];

    return { localOptions: locals, remoteOptions: remotes, allOptions: [...locals, ...remotes] };
  }, [pickerQuery, localBranchNames, remoteBranchNames, anchorBranch, anchorBaseBranch, effDefaultBranch, worktreeByBranch, direction, lang]);

  useEffect(() => {
    setPickerIdx(0);
  }, [pickerQuery, pickerOpen, direction]);

  const swapDirection = () => {
    if (busy || resolvingReverse) return;
    const nextDir: MergeDirection = direction === 'into-target' ? 'into-current' : 'into-target';
    setDirection(nextDir);
    setPickerOpen(false);
    setPickerQuery('');
    setRuntimeConflict(null);
    if (nextDir === 'into-target') {
      if (strategy === 'rebase') setStrategy('merge');
      setOtherBranch((cur) =>
        resolveTargetOnDirectionSwap(cur, anchorBranch, localBranchNames, anchorBaseBranch, effDefaultBranch),
      );
    } else {
      if (strategy === 'squash') setStrategy('merge');
      setPushAfter(false);
      setCleanupAfter(false);
    }
  };

  // Dirty & binding state
  const sourceDirtyCount = preview?.sourceDirtyCount ?? (direction === 'into-target' ? (anchorWt?.dirtyCount ?? 0) : 0);
  const targetDirtyCount = preview?.targetDirtyCount ?? (direction === 'into-current' ? (anchorWt?.dirtyCount ?? 0) : 0);
  const fallbackMainDirty = direction === 'into-target' && !!preview?.fallbackMainDirty;

  // Target push availability (forward mode only)
  const targetEntry = useMemo(
    () => (branchesInfo?.branches ?? []).find((b) => b.name === otherBranch),
    [branchesInfo?.branches, otherBranch],
  );
  const targetUpstream = preview ? (preview.targetUpstream ?? null) : (targetEntry?.upstream ?? null);
  const targetHasUpstream = preview ? preview.targetHasUpstream : !!targetEntry?.upstream;
  const canOfferPushTarget =
    direction === 'into-target' &&
    !!otherBranch &&
    (preview ? preview.targetHasUpstream || preview.hasRemote : !!targetEntry?.upstream || remoteBranchNames.length > 0);

  // Non-bare fallback worktree used as the repo anchor when cleaning up a linked worktree
  const fallbackCleanupCwd = useMemo(() => {
    if (!anchorWt) return '';
    const targetWt = worktreeByBranch.get(otherBranch);
    if (targetWt && !targetWt.bare && !targetWt.prunable && normPath(targetWt.path) !== normPath(anchorWt.path)) {
      return targetWt.path;
    }
    const mainWt = worktrees.find(
      (w) => w.isMain && !w.bare && !w.prunable && normPath(w.path) !== normPath(anchorWt.path),
    );
    if (mainWt) return mainWt.path;
    const anyOtherWt = worktrees.find(
      (w) => !w.bare && !w.prunable && normPath(w.path) !== normPath(anchorWt.path),
    );
    return anyOtherWt?.path ?? '';
  }, [anchorWt, otherBranch, worktreeByBranch, worktrees]);

  // Worktree cleanup eligibility (forward mode only; strict active-session guard matching WorktreeSpaceModal)
  const showCleanupOption =
    direction === 'into-target' && !!anchorWt && !anchorWt.isMain && !anchorWt.prunable && !!fallbackCleanupCwd;
  const sessionBinding = useMemo(
    () => inspectWorktreeSessionBinding(anchorWt?.path, hostSessions, currentSessionId),
    [anchorWt?.path, hostSessions, currentSessionId],
  );
  const cleanupDisabledReason = useMemo(() => {
    if (!showCleanupOption) return null;
    if (sessionBinding.count > 0) {
      return sessionBinding.includesCurrent
        ? tx('mergeCleanupBlockedCurrentSession')
        : tx('mergeCleanupBlockedOtherSession');
    }
    if (sourceDirtyCount > 0) return tx('mergeCleanupBlockedDirty');
    return null;
  }, [showCleanupOption, sessionBinding, sourceDirtyCount, lang]);

  useEffect(() => {
    if (previewReady && cleanupDisabledReason && cleanupAfter) setCleanupAfter(false);
  }, [previewReady, cleanupDisabledReason, cleanupAfter]);

  useEffect(() => {
    if (previewReady && !canOfferPushTarget && pushAfter) setPushAfter(false);
  }, [previewReady, canOfferPushTarget, pushAfter]);

  const conflictFiles = runtimeConflict?.files ?? (preview?.hasConflicts ? (preview.conflictFiles ?? []) : []);
  const hasForwardConflict = direction === 'into-target' && (!!runtimeConflict || !!preview?.hasConflicts);
  const reverseResolveBlockedByDirty = sourceDirtyCount > 0;

  const isUpToDate = !!preview?.alreadyUpToDate;
  const blockedByDirty =
    direction === 'into-target'
      ? targetDirtyCount > 0 || fallbackMainDirty
      : targetDirtyCount > 0;
  const missingSquashMsg = direction === 'into-target' && strategy === 'squash' && !squashMsg.trim();
  const canSubmit =
    !busy &&
    !resolvingReverse &&
    !!sourceBranch &&
    !!targetBranch &&
    sourceBranch !== targetBranch &&
    previewReady &&
    !isUpToDate &&
    !blockedByDirty &&
    !missingSquashMsg;

  const resolveConflictsViaReverseMerge = async () => {
    if (busy || resolvingReverse || !otherBranch || reverseResolveBlockedByDirty || !previewReady) return;
    const sourceDir = preview?.sourceWorktreePath || anchorCwd;
    setResolvingReverse(true);
    try {
      const r = await rpc<{ alreadyUpToDate?: boolean; conflicts?: boolean; files?: string[] }>(hostId, 'git.merge', {
        cwd: sourceDir,
        source: otherBranch,
        keepConflicts: true,
      });
      if (r?.conflicts) {
        toast(tx('gitConflictsDetectedToast', { count: r.files?.length ?? 0 }), 'error');
        if (normPath(sourceDir) !== normPath(panelCwd) && onSwitchWorktree) {
          onSwitchWorktree(sourceDir);
        } else {
          onConflictsKept();
        }
        onClose();
      } else {
        toast(
          r?.alreadyUpToDate
            ? tx('mergeAlreadyUpToDateToast', { source: otherBranch, target: anchorBranch })
            : tx('mergedBranchToast', { source: otherBranch, target: anchorBranch }),
        );
        onMerged();
        setRuntimeConflict(null);
        setPreviewState(null);
        setPreviewFallbackKey(null);
        setPreviewTick((n) => n + 1);
      }
    } catch (err) {
      errorToast(err);
    } finally {
      setResolvingReverse(false);
    }
  };

  const submit = async () => {
    if (!canSubmit) return;
    setBusy(true);
    setRuntimeConflict(null);
    try {
      if (direction === 'into-current') {
        if (strategy === 'rebase') {
          const r = await rpc<{ conflicts?: boolean; files?: string[] }>(hostId, 'git.rebase', {
            cwd: anchorCwd,
            onto: sourceBranch,
            keepConflicts: true,
          });
          if (r?.conflicts) {
            toast(tx('gitConflictsDetectedToast', { count: r.files?.length ?? 0 }), 'error');
            if (normPath(anchorCwd) !== normPath(panelCwd) && onSwitchWorktree) {
              onSwitchWorktree(anchorCwd);
            } else {
              onConflictsKept();
            }
          } else {
            toast(tx('rebasedBranchToast', { branch: anchorBranch, onto: sourceBranch }));
            onMerged();
          }
          onClose();
          return;
        }
        const r = await rpc<{ alreadyUpToDate?: boolean; conflicts?: boolean; files?: string[] }>(hostId, 'git.merge', {
          cwd: anchorCwd,
          source: sourceBranch,
          keepConflicts: true,
        });
        if (r?.conflicts) {
          toast(tx('gitConflictsDetectedToast', { count: r.files?.length ?? 0 }), 'error');
          if (normPath(anchorCwd) !== normPath(panelCwd) && onSwitchWorktree) {
            onSwitchWorktree(anchorCwd);
          } else {
            onConflictsKept();
          }
        } else {
          toast(
            r?.alreadyUpToDate
              ? tx('mergeAlreadyUpToDateToast', { source: sourceBranch, target: anchorBranch })
              : tx('mergedBranchToast', { source: sourceBranch, target: anchorBranch }),
          );
          onMerged();
        }
        onClose();
        return;
      }

      // Forward mode: merge or squash `anchorBranch` -> `otherBranch`
      const isSquash = strategy === 'squash';
      const mergeRes = await rpc<{ alreadyUpToDate?: boolean }>(hostId, 'git.merge', {
        cwd: anchorCwd,
        source: anchorBranch,
        target: otherBranch,
        squash: isSquash,
        ...(isSquash && squashMsg.trim() ? { message: squashMsg.trim() } : {}),
      });

      if (mergeRes?.alreadyUpToDate) {
        onMerged();
        toast(tx('mergeAlreadyUpToDateToast', { source: anchorBranch, target: otherBranch }));
        onClose();
        return;
      }

      // Optional follow-up 1: push target branch
      let pushedRemote: string | null = null;
      let pushErr: string | null = null;
      if (pushAfter && canOfferPushTarget) {
        try {
          const p = await rpc<{ remote?: string }>(hostId, 'git.push', {
            cwd: anchorCwd,
            branch: otherBranch,
            setUpstream: !targetHasUpstream,
          });
          pushedRemote = p?.remote || 'origin';
        } catch (err) {
          pushErr = errText(err);
        }
      }

      // Optional follow-up 2: clean up non-main, clean, unbound worktree & just-merged source branch
      let cleanedUp = false;
      let cleanupErr: string | null = null;
      let switchedPanel = false;
      if (cleanupAfter && showCleanupOption && !cleanupDisabledReason && anchorWt && fallbackCleanupCwd) {
        const fallbackCwd = fallbackCleanupCwd;
        let removedWorktree = false;
        try {
          const approveArchiveSha256 = await onApproveArchiveHook(fallbackCwd);
          // Remove only the clean worktree first (deleteBranch: false) so Squash and non-main merges
          // don't trip `git branch -d` after already deleting the directory.
          await rpc(hostId, 'git.worktreeRemove', {
            cwd: fallbackCwd,
            path: anchorWt.path,
            force: false,
            deleteBranch: false,
            approveArchiveSha256,
          });
          removedWorktree = true;
          if (anchorBranch && anchorBranch !== effDefaultBranch) {
            // The source branch was just merged into `otherBranch` (standard or squash); delete it safely now.
            await rpc(hostId, 'git.branchDelete', {
              cwd: fallbackCwd,
              branch: anchorBranch,
              force: true,
            });
          }
          cleanedUp = true;
        } catch (err) {
          cleanupErr = errText(err);
        } finally {
          // Always move the panel off the removed directory even if deleting the branch failed.
          if (removedWorktree && normPath(anchorWt.path) === normPath(panelCwd) && onSwitchWorktree) {
            switchedPanel = true;
            onSwitchWorktree(fallbackCwd);
          }
        }
      }

      if (!switchedPanel) onMerged();
      if (pushErr && cleanupErr) {
        toast(
          tx('mergedPushAndCleanupFailedToast', {
            source: anchorBranch,
            target: otherBranch,
            pushErr,
            cleanupErr,
          }),
          'error',
        );
      } else if (pushErr) {
        toast(tx('mergedPushFailedToast', { source: anchorBranch, target: otherBranch, err: pushErr }), 'error');
      } else if (cleanupErr) {
        toast(tx('mergedCleanupFailedToast', { source: anchorBranch, target: otherBranch, err: cleanupErr }), 'error');
      } else if (pushedRemote && cleanedUp) {
        toast(tx('mergedPushedAndCleanedToast', { source: anchorBranch, target: otherBranch }));
      } else if (pushedRemote) {
        toast(tx('mergedAndPushedToast', { source: anchorBranch, target: otherBranch, remote: pushedRemote }));
      } else if (cleanedUp) {
        toast(tx('mergedAndCleanedToast', { source: anchorBranch, target: otherBranch }));
      } else {
        toast(tx('mergedBranchToast', { source: anchorBranch, target: otherBranch }));
      }
      onClose();
    } catch (err) {
      if (direction === 'into-target' && rpcErrorKey(err) === 'git.mergeConflictAborted') {
        const rawFiles = String(rpcErrorDetail(err)?.params?.files ?? '');
        const files = rawFiles
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
        setRuntimeConflict({ target: otherBranch, files });
        setBusy(false);
        return;
      }
      errorToast(err);
      setBusy(false);
    }
  };

  const renderAnchorSlot = (label: string) => (
    <div className="wp-merge-slot">
      <span className="wp-merge-slot-label">{label}</span>
      <div className="wp-merge-slot-fixed" title={anchorBranch}>
        <Icon name={anchorWt && !anchorWt.isMain ? 'git-worktree' : 'git-branch'} size={13} />
        <span className="mono truncate">{anchorBranch}</span>
        {normPath(anchorCwd) === normPath(panelCwd) && (
          <span className="wp-bw-quiet-tag">{tx('currentTag')}</span>
        )}
      </div>
    </div>
  );

  const selectedTag = useMemo(() => {
    if (!otherBranch) return null;
    if (anchorBaseBranch && otherBranch === anchorBaseBranch) {
      return { text: tx('mergeBaseBranchTag'), accent: true };
    }
    if (effDefaultBranch && otherBranch === effDefaultBranch) {
      return { text: tx('defaultBranchTag'), accent: false };
    }
    if (worktreeByBranch.has(otherBranch)) {
      return { text: tx('worktreeTag'), accent: false };
    }
    return null;
  }, [otherBranch, anchorBaseBranch, effDefaultBranch, worktreeByBranch, lang]);

  const selectOption = (name: string) => {
    setOtherBranch(name);
    setPickerOpen(false);
    setPickerQuery('');
  };

  const renderPickerSlot = (label: string) => (
    <div className="wp-merge-slot wp-merge-picker-wrap" ref={pickerWrapRef}>
      <span className="wp-merge-slot-label">{label}</span>
      <button
        type="button"
        className={`wp-merge-slot-btn ${pickerOpen ? 'open' : ''}`}
        disabled={busy || resolvingReverse}
        aria-expanded={pickerOpen}
        aria-haspopup="listbox"
        onClick={() => setPickerOpen((v) => !v)}
      >
        <Icon name={remoteBranchNames.includes(otherBranch) ? 'cloud' : 'git-branch'} size={13} />
        <span className="mono truncate grow">{otherBranch || tx('mergeSelectBranchPlaceholder')}</span>
        {selectedTag && (
          <span className={`wp-bw-quiet-tag ${selectedTag.accent ? 'accent' : ''}`}>{selectedTag.text}</span>
        )}
        <Icon name="down" size={11} />
      </button>

      {pickerOpen && (
        <div className="wp-merge-picker-pop" role="listbox">
          <div className="wp-merge-picker-search">
            <Icon name="search" size={12} />
            <input
              ref={pickerInputRef}
              type="text"
              value={pickerQuery}
              placeholder={
                direction === 'into-current'
                  ? tx('mergeSearchLocalOrRemoteBranches')
                  : tx('mergeSearchLocalBranches')
              }
              onChange={(e) => setPickerQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                if (e.key === 'ArrowDown') {
                  e.preventDefault();
                  if (allOptions.length) setPickerIdx((i) => (i + 1) % allOptions.length);
                } else if (e.key === 'ArrowUp') {
                  e.preventDefault();
                  if (allOptions.length) setPickerIdx((i) => (i <= 0 ? allOptions.length - 1 : i - 1));
                } else if (e.key === 'Enter') {
                  e.preventDefault();
                  const opt = allOptions[pickerIdx];
                  if (opt) selectOption(opt.name);
                }
              }}
            />
            {pickerQuery && (
              <button
                type="button"
                className="icon-btn"
                title={tx('clear')}
                onClick={() => {
                  setPickerQuery('');
                  pickerInputRef.current?.focus();
                }}
              >
                <Icon name="x" size={11} />
              </button>
            )}
          </div>
          <div className="wp-merge-picker-list">
            {allOptions.length === 0 ? (
              <div className="wp-bw-empty">{tx('mergeNoTargetBranches')}</div>
            ) : (
              <>
                {direction === 'into-current' && localOptions.length > 0 && (
                  <div className="wp-merge-picker-group">{tx('mergeLocalBranchesGroup')}</div>
                )}
                {localOptions.map((opt, idx) => (
                  <button
                    key={`loc:${opt.name}`}
                    type="button"
                    role="option"
                    aria-selected={opt.name === otherBranch}
                    className={`wp-merge-picker-item ${idx === pickerIdx ? 'sel' : ''} ${opt.name === otherBranch ? 'active' : ''}`}
                    onMouseMove={() => setPickerIdx(idx)}
                    onClick={() => selectOption(opt.name)}
                  >
                    <span className="wp-merge-picker-chk">
                      {opt.name === otherBranch && <Icon name="check" size={12} />}
                    </span>
                    <span className="mono truncate grow">{opt.name}</span>
                    {opt.tag && (
                      <span className={`wp-bw-quiet-tag ${opt.tagAccent ? 'accent' : ''}`}>{opt.tag}</span>
                    )}
                  </button>
                ))}
                {direction === 'into-current' && remoteOptions.length > 0 && (
                  <>
                    <div className="wp-merge-picker-group">{tx('mergeRemoteBranchesGroup')}</div>
                    {remoteOptions.map((opt, rIdx) => {
                      const idx = localOptions.length + rIdx;
                      return (
                        <button
                          key={`rem:${opt.name}`}
                          type="button"
                          role="option"
                          aria-selected={opt.name === otherBranch}
                          className={`wp-merge-picker-item ${idx === pickerIdx ? 'sel' : ''} ${opt.name === otherBranch ? 'active' : ''}`}
                          onMouseMove={() => setPickerIdx(idx)}
                          onClick={() => selectOption(opt.name)}
                        >
                          <span className="wp-merge-picker-chk">
                            {opt.name === otherBranch ? <Icon name="check" size={12} /> : <Icon name="cloud" size={12} />}
                          </span>
                          <span className="mono truncate grow">{opt.name}</span>
                        </button>
                      );
                    })}
                  </>
                )}
              </>
            )}
          </div>
        </div>
      )}
    </div>
  );

  const submitLabel = (() => {
    if (direction === 'into-current' && strategy === 'rebase') {
      return tx('mergeSubmitRebaseBtn', { source: sourceBranch || '…' });
    }
    if (direction === 'into-target' && strategy === 'squash') {
      return tx('mergeSubmitSquashBtn', { target: targetBranch || '…' });
    }
    return tx('mergeSubmitMergeBtn', { target: targetBranch || '…' });
  })();

  return (
    <div className="modal-bg" onClick={handleClose}>
      <div
        ref={modalRef}
        tabIndex={-1}
        className="modal wp-merge-modal"
        role="dialog"
        aria-modal="true"
        aria-label={tx('mergeBranchDialogTitle')}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.nativeEvent.isComposing || e.keyCode === 229 || pickerOpen) return;
          const tag = (e.target as HTMLElement)?.tagName;
          if (tag === 'TEXTAREA') {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && canSubmit) {
              e.preventDefault();
              void submit();
            }
            return;
          }
          if (e.key === 'Enter' && tag !== 'BUTTON' && canSubmit) {
            e.preventDefault();
            void submit();
          }
        }}
      >
        <div className="modal-head">
          <div className="row">
            <Icon name={direction === 'into-current' && strategy === 'rebase' ? 'git-rebase' : 'git-merge'} size={16} />
            <h3>{tx('mergeBranchDialogTitle')}</h3>
          </div>
          <button type="button" className="icon-btn" onClick={handleClose} disabled={busy || resolvingReverse} title={tx('close')}>
            <Icon name="x" size={15} />
          </button>
        </div>

        {/* Direction bar: Source <-> Target */}
        <div className="wp-merge-dir-card">
          {direction === 'into-target'
            ? renderAnchorSlot(tx('mergeSourceBranchLabel'))
            : renderPickerSlot(tx('mergeSourceBranchLabel'))}
          <button
            type="button"
            className={`wp-merge-swap-btn ${direction === 'into-current' ? 'active' : ''}`}
            disabled={busy || resolvingReverse}
            title={tx('mergeSwapDirectionTip')}
            aria-label={tx('mergeSwapDirectionTip')}
            onClick={swapDirection}
          >
            <Icon name="swap" size={14} />
          </button>
          {direction === 'into-target'
            ? renderPickerSlot(tx('mergeTargetBranchLabel'))
            : renderAnchorSlot(tx('mergeTargetBranchLabel'))}
        </div>

        {/* 2-tab Strategy segmented control */}
        <div className="wp-merge-seg" role="tablist">
          {direction === 'into-target' ? (
            <>
              <button
                type="button"
                role="tab"
                aria-selected={strategy === 'merge'}
                className={`wp-merge-seg-btn ${strategy === 'merge' ? 'active' : ''}`}
                disabled={busy || resolvingReverse}
                onClick={() => setStrategy('merge')}
              >
                {tx('mergeStrategyStandard')}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={strategy === 'squash'}
                className={`wp-merge-seg-btn ${strategy === 'squash' ? 'active' : ''}`}
                disabled={busy || resolvingReverse}
                onClick={() => {
                  setStrategy('squash');
                  requestAnimationFrame(() => squashRef.current?.focus());
                }}
              >
                {tx('mergeStrategySquash')}
              </button>
            </>
          ) : (
            <>
              <button
                type="button"
                role="tab"
                aria-selected={strategy === 'merge'}
                className={`wp-merge-seg-btn ${strategy === 'merge' ? 'active' : ''}`}
                disabled={busy || resolvingReverse}
                onClick={() => setStrategy('merge')}
              >
                {tx('mergeStrategyStandard')}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={strategy === 'rebase'}
                className={`wp-merge-seg-btn ${strategy === 'rebase' ? 'active' : ''}`}
                disabled={busy || resolvingReverse}
                onClick={() => setStrategy('rebase')}
              >
                {tx('mergeStrategyRebase')}
              </button>
            </>
          )}
        </div>

        {/* Inline Squash Commit Message */}
        {direction === 'into-target' && strategy === 'squash' && (
          <label className="wp-review-field">
            <span>{tx('squashCommitMsgLabel')}</span>
            <textarea
              ref={squashRef}
              rows={4}
              className="mono wp-merge-squash-msg"
              value={squashMsg}
              placeholder={tx('mergeSquashMessagePlaceholder')}
              disabled={busy || resolvingReverse}
              onChange={(e) => {
                squashMsgDirtyRef.current = true;
                setSquashMsg(e.target.value);
              }}
            />
          </label>
        )}

        {/* Reverse Rebase helper explanation */}
        {direction === 'into-current' && strategy === 'rebase' && preview && !isUpToDate && (
          <div className="wp-merge-note">
            <span>
              {tx('mergeRebaseHelperNote', {
                target: anchorBranch,
                source: sourceBranch,
                n: preview.commitsBehind,
              })}
            </span>
          </div>
        )}

        {/* Up-to-date info */}
        {preview && isUpToDate && (
          <div className="wp-merge-note">
            <Icon name="check" size={13} />
            <span>
              {direction === 'into-current' && strategy === 'rebase'
                ? tx('mergePreviewRebaseUpToDate', { target: anchorBranch, source: sourceBranch })
                : tx('mergePreviewAlreadyUpToDate', { source: sourceBranch, target: targetBranch })}
            </span>
          </div>
        )}

        {/* Blocking dirty warnings */}
        {direction === 'into-target' && targetDirtyCount > 0 && (
          <div className="wp-merge-callout warn" role="alert">
            <div className="wp-merge-callout-head">
              <Icon name="alert" size={14} />
              <span>{tx('mergeTargetDirtyBlock', { target: otherBranch, n: targetDirtyCount })}</span>
            </div>
          </div>
        )}
        {fallbackMainDirty && targetDirtyCount === 0 && (
          <div className="wp-merge-callout warn" role="alert">
            <div className="wp-merge-callout-head">
              <Icon name="alert" size={14} />
              <span>{tx('mergeMainDirtyFallbackBlock')}</span>
            </div>
          </div>
        )}
        {direction === 'into-current' && targetDirtyCount > 0 && (
          <div className="wp-merge-callout warn" role="alert">
            <div className="wp-merge-callout-head">
              <Icon name="alert" size={14} />
              <span>{tx('mergeCurrentDirtyBlock', { n: targetDirtyCount })}</span>
            </div>
          </div>
        )}

        {/* Forward non-blocking source dirty notice */}
        {direction === 'into-target' && sourceDirtyCount > 0 && (
          <div className="wp-merge-note">
            <Icon name="alert" size={13} />
            <span>{tx('mergeSourceDirtyNote', { n: sourceDirtyCount })}</span>
          </div>
        )}

        {/* Forward conflict pre-check / runtime conflict callout + 1-click AI resolution guidance */}
        {hasForwardConflict && !isUpToDate && (
          <div className="wp-merge-callout warn" role="alert">
            <div className="wp-merge-callout-head">
              <Icon name="alert" size={14} />
              <strong>
                {runtimeConflict
                  ? tx('mergeConflictRuntimeTitle', { target: otherBranch })
                  : tx('mergeConflictPreviewTitle', {
                      count: conflictFiles.length || 1,
                      target: otherBranch,
                    })}
              </strong>
            </div>
            {conflictFiles.length > 0 && (
              <div className="wp-merge-conflict-files mono small">
                {conflictFiles.slice(0, 5).join(', ')}
                {conflictFiles.length > 5 ? ` +${conflictFiles.length - 5}` : ''}
              </div>
            )}
            <div className="wp-merge-callout-acts">
              <button
                type="button"
                className="btn small"
                disabled={busy || resolvingReverse || reverseResolveBlockedByDirty || !previewReady}
                title={
                  reverseResolveBlockedByDirty
                    ? tx('mergeResolveReverseDirtyHint', { source: anchorBranch })
                    : undefined
                }
                onClick={() => void resolveConflictsViaReverseMerge()}
              >
                {resolvingReverse ? <span className="spinner mini" /> : <Icon name="bolt" size={12} />}
                <span>{tx('mergeResolveViaReverseBtn', { target: otherBranch, source: anchorBranch })}</span>
              </button>
              {reverseResolveBlockedByDirty && (
                <span className="wp-merge-inline-hint">
                  {tx('mergeResolveReverseDirtyHint', { source: anchorBranch })}
                </span>
              )}
            </div>
          </div>
        )}

        {/* Reverse conflict info notice (non-blocking: reverse merge/rebase keeps conflicts in working tree for AI) */}
        {direction === 'into-current' && preview?.hasConflicts && !isUpToDate && targetDirtyCount === 0 && (
          <div className="wp-merge-callout warn">
            <div className="wp-merge-callout-head">
              <Icon name="alert" size={14} />
              <span>{tx('mergeReverseConflictPreviewNote', { count: conflictFiles.length || 1 })}</span>
            </div>
            {conflictFiles.length > 0 && (
              <div className="wp-merge-conflict-files mono small">
                {conflictFiles.slice(0, 5).join(', ')}
                {conflictFiles.length > 5 ? ` +${conflictFiles.length - 5}` : ''}
              </div>
            )}
          </div>
        )}

        {/* Post-merge follow-up checkboxes (forward mode only) */}
        {direction === 'into-target' && (canOfferPushTarget || showCleanupOption) && (
          <div className="wp-merge-checks">
            {canOfferPushTarget && (
              <label className="wp-commit-push-toggle">
                <input
                  type="checkbox"
                  checked={pushAfter}
                  disabled={busy || resolvingReverse || isUpToDate}
                  onChange={(e) => setPushAfter(e.target.checked)}
                />
                <span>
                  {targetUpstream
                    ? tx('mergePushTargetAfterUpstream', { target: otherBranch, upstream: targetUpstream })
                    : tx('mergePushTargetAfter', { target: otherBranch })}
                </span>
              </label>
            )}
            {showCleanupOption && (
              <label
                className={`wp-commit-push-toggle ${cleanupDisabledReason ? 'disabled' : ''}`}
                title={cleanupDisabledReason ?? undefined}
              >
                <input
                  type="checkbox"
                  checked={cleanupAfter}
                  disabled={busy || resolvingReverse || isUpToDate || !!cleanupDisabledReason}
                  onChange={(e) => setCleanupAfter(e.target.checked)}
                />
                <span className="wp-merge-check-col">
                  <span>{tx('mergeCleanupWorktreeAfter', { source: anchorBranch })}</span>
                  {cleanupDisabledReason && <span className="wp-merge-check-sub">{cleanupDisabledReason}</span>}
                </span>
              </label>
            )}
          </div>
        )}

        {/* Footer: preview summary + Cancel / Primary CTA */}
        <div className="wp-merge-foot">
          <div className="wp-merge-foot-meta">
            {(previewLoading || (!previewReady && !!previewFullKey)) ? (
              <>
                <span className="spinner mini" />
                <span>{tx('mergePreviewChecking')}</span>
              </>
            ) : preview && !isUpToDate ? (
              <>
                <span>{tx('mergePreviewCommitsCount', { n: preview.commitsAhead })}</span>
                {preview.canFastForward && strategy === 'merge' ? (
                  <>
                    <span className="wp-merge-meta-sep" aria-hidden="true">
                      ·
                    </span>
                    <span className="wp-merge-meta-ok">{tx('mergePreviewFastForward')}</span>
                  </>
                ) : (
                  preview.conflictCheckSupported &&
                  !preview.hasConflicts &&
                  !runtimeConflict && (
                    <>
                      <span className="wp-merge-meta-sep" aria-hidden="true">
                        ·
                      </span>
                      <span className="wp-merge-meta-ok">{tx('mergePreviewNoConflicts')}</span>
                    </>
                  )
                )}
              </>
            ) : null}
          </div>
          <div className="row end">
            <button type="button" className="btn" onClick={handleClose} disabled={busy || resolvingReverse}>
              {tx('cancel')}
            </button>
            <button type="button" className="btn primary" disabled={!canSubmit} onClick={() => void submit()}>
              {busy && <span className="spinner mini" />}
              <span>{submitLabel}</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
