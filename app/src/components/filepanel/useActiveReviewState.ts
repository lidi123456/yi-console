import { useCallback, useEffect, useMemo } from 'react';
import {
  computeFileIssueBadges,
  extractFindingThreads,
  extractReviewSnapshot,
  getActiveFindingStream,
  getAllDispositions,
  mergeReviewSnapshot,
  syncReviewFromBackend,
  type FileIssueBadge,
} from '../../reviewState';
import { errorToast, loadSession } from '../../store';
import { rpc } from '../../transport';
import type { HubEvent, QuestionAnswer, ReviewSessionMeta, SessionInfo } from '../../types';

export function useActiveReviewState(opts: {
  hostId: string;
  cwd: string;
  root: string | null;
  connected: boolean;
  changed: string[];
  activeReviewId: string | null;
  activeReviewInfo: SessionInfo | undefined;
  activeReviewMeta: ReviewSessionMeta | null;
  activeReviewBusy: boolean;
  activeReviewData: {
    loaded: boolean;
    subscribed: boolean;
    maxSeq: number;
    contiguousSeq: number;
    events: HubEvent[];
    live: Map<string, string>;
    version: number;
  };
  reviewVer: number;
}) {
  const {
    hostId,
    cwd,
    root,
    connected,
    changed,
    activeReviewId,
    activeReviewInfo,
    activeReviewMeta,
    activeReviewBusy,
    activeReviewData,
    reviewVer,
  } = opts;

  useEffect(() => {
    if (
      connected &&
      activeReviewId &&
      (!activeReviewData.loaded || !activeReviewData.subscribed || activeReviewData.maxSeq > activeReviewData.contiguousSeq)
    ) {
      loadSession(hostId, activeReviewId).catch(() => {});
    }
  }, [connected, hostId, activeReviewId, activeReviewData.loaded, activeReviewData.subscribed, activeReviewData.maxSeq, activeReviewData.contiguousSeq]);

  const normRootSlash = root ? root.replace(/\\/g, '/').replace(/\/+$/, '') : '';
  const reviewRelOf = useCallback(
    (p: string) => {
      const ps = p.replace(/\\/g, '/');
      if (normRootSlash && ps.toLowerCase().startsWith((normRootSlash + '/').toLowerCase())) {
        return ps.slice(normRootSlash.length + 1);
      }
      if (root && ps.startsWith(root.replace(/\\/g, '/'))) {
        return ps.slice(root.length).replace(/^[\\/]/, '') || '.';
      }
      return ps;
    },
    [normRootSlash, root],
  );

  const knownReviewFiles = useMemo(() => {
    const s = new Set<string>(changed);
    for (const p of activeReviewMeta?.includedFiles ?? []) s.add(p);
    return s;
  }, [changed, activeReviewMeta?.includedFiles]);

  const activeReviewLive = useMemo(
    () => (activeReviewId ? [...activeReviewData.live.values()].join('\n').trim() : ''),
    [activeReviewData.live, activeReviewData.version, activeReviewId],
  );

  useEffect(() => {
    if (activeReviewId && activeReviewInfo) {
      syncReviewFromBackend(hostId, activeReviewId).catch(() => {});
    }
  }, [hostId, activeReviewId, activeReviewInfo?.id, activeReviewBusy]);

  const activeReviewSnapshot = useMemo(
    () =>
      activeReviewId
        ? mergeReviewSnapshot(
            extractReviewSnapshot(activeReviewData.events, activeReviewLive, activeReviewBusy, {
              knownFiles: knownReviewFiles,
              cwd: activeReviewInfo?.cwd ?? cwd,
            }),
            hostId,
            activeReviewId,
          )
        : { issues: [], prose: '', latestText: '', hasStructuredBlock: false, round: 0, messageSeq: 0 },
    [
      activeReviewId,
      activeReviewData.events,
      activeReviewData.events.length,
      activeReviewLive,
      activeReviewBusy,
      knownReviewFiles,
      activeReviewInfo?.cwd,
      cwd,
      hostId,
      reviewVer,
    ],
  );

  const activeReviewThreads = useMemo(
    () => (activeReviewId ? extractFindingThreads(activeReviewData.events) : new Map()),
    [activeReviewId, activeReviewData.events, activeReviewData.events.length],
  );

  const activeReviewStream = useMemo(
    () => (activeReviewId ? getActiveFindingStream(activeReviewData.events, activeReviewLive, activeReviewBusy) : null),
    [activeReviewId, activeReviewData.events, activeReviewData.events.length, activeReviewLive, activeReviewBusy],
  );

  const activeReviewPendingPerms = useMemo(() => {
    if (!activeReviewId) return [];
    const open = new Map<string, Extract<HubEvent, { kind: 'permission_request' }>>();
    for (const e of activeReviewData.events) {
      if (e.kind === 'permission_request') open.set(e.requestId, e);
      if (e.kind === 'permission_resolved') open.delete(e.requestId);
    }
    return [...open.values()];
  }, [activeReviewId, activeReviewData.events, activeReviewData.events.length]);

  const answerActiveReviewPerm = (requestId: string, optionId: string, answers?: QuestionAnswer[]) => {
    if (!activeReviewId) return;
    rpc(hostId, 'session.permission', {
      sessionId: activeReviewId,
      requestId,
      optionId,
      answers,
    }).catch(errorToast);
  };

  const activeDispositions = useMemo(
    () => (activeReviewId ? getAllDispositions(hostId, activeReviewId) : {}),
    [hostId, activeReviewId, reviewVer],
  );

  const fileIssueBadges = useMemo(
    () =>
      activeReviewId
        ? computeFileIssueBadges(activeReviewSnapshot.issues, activeDispositions, knownReviewFiles, activeReviewInfo?.cwd ?? cwd)
        : new Map<string, FileIssueBadge>(),
    [activeReviewId, activeReviewSnapshot.issues, activeDispositions, knownReviewFiles, activeReviewInfo?.cwd, cwd],
  );

  const activeReviewTotals = useMemo(() => {
    let high = 0,
      medium = 0,
      low = 0,
      open = 0;
    for (const it of activeReviewSnapshot.issues) {
      const d = activeDispositions[it.id] ?? 'open';
      if (d === 'dismissed') continue;
      if (it.severity === 'high') high += 1;
      else if (it.severity === 'medium') medium += 1;
      else low += 1;
      if (d === 'open') open += 1;
    }
    return { high, medium, low, total: high + medium + low, open };
  }, [activeReviewSnapshot.issues, activeDispositions]);

  const reviewIncludedSet = useMemo(
    () => (activeReviewMeta?.includedFiles?.length ? new Set(activeReviewMeta.includedFiles) : null),
    [activeReviewMeta?.includedFiles],
  );

  const reviewCleanCheck = useCallback(
    (relPath: string) => {
      if (!activeReviewId || activeReviewBusy || !activeReviewSnapshot.hasStructuredBlock) return false;
      if (reviewIncludedSet && !reviewIncludedSet.has(relPath)) return false;
      return true;
    },
    [activeReviewId, activeReviewBusy, activeReviewSnapshot.hasStructuredBlock, reviewIncludedSet],
  );

  return {
    reviewRelOf,
    knownReviewFiles,
    activeReviewSnapshot,
    activeReviewThreads,
    activeReviewStream,
    activeReviewPendingPerms,
    answerActiveReviewPerm,
    activeDispositions,
    fileIssueBadges,
    activeReviewTotals,
    reviewCleanCheck,
  };
}
