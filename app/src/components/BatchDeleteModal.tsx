import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { unseenTurn, useSeenVersion } from '../overview';
import { isUnknownMethod } from '../rpcError';
import {
  buildSideByParentMap,
  createModalReqStore,
  executeBatchDeleteWithFallback,
  findOrphanedWorkspaceTerminals,
  formatSessionUsageBadge,
  getProtectionReasons,
  hasManagedWorktreeCandidates,
  isSessionBusy,
  recheckBeforeDelete,
  resolveWorktreeCleanupStatus,
  summarizeReclaimableWorktrees,
  type BatchDeleteRule,
  type ProtectionReason,
  type SessionBatchDeleteRpcResponse,
  type WorktreeCleanupStatus,
  type WorktreeUsageEntry,
} from '../sessionBatchDelete';
import { errorToast, getState, handleSessionsRemoved, markSessionsDeleting, toast, useStore } from '../store';
import { rpc } from '../transport';
import { resolveSessionBadge, type SessionInfo } from '../types';
import { basename, timeAgo } from '../util';
import { Icon, ToolBadge } from './Icon';

const tx = getT('sessionActions');

export interface BatchDeleteResult {
  deletedIds: string[];
  failedIds: string[];
  skippedBusyIds: string[];
}

export interface BatchDeleteModalReq {
  hostId: string;
  cwd: string;
  rule?: BatchDeleteRule;
  candidates: SessionInfo[];
  defaultSelectedIds: string[];
  protectedCount: number;
  onComplete?: (res: BatchDeleteResult) => void;
}

const modalStore = createModalReqStore<BatchDeleteModalReq>();

/** Open the unified batch-delete confirmation checklist modal from any entry point. */
export function openBatchDeleteModal(req: BatchDeleteModalReq) {
  modalStore.open(req);
}

export function closeBatchDeleteModal() {
  modalStore.close();
}

/** Mounted once at App root so directory quick-clean (Stage 1) and sidebar multi-select (Stage 2) share one modal. */
export function BatchDeleteModalHost() {
  const { version, req } = useSyncExternalStore(modalStore.subscribe, modalStore.getSnapshot);
  if (!req) return null;
  return <BatchDeleteModal key={version} req={req} onClose={closeBatchDeleteModal} />;
}

function fmtBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function protectionLabel(reason: ProtectionReason): string {
  switch (reason) {
    case 'pinned':
      return tx('batchBadgePinned');
    case 'waiting-permission':
      return tx('batchBadgeWaiting');
    case 'running':
      return tx('batchBadgeRunning');
    case 'restart-interrupted':
      return tx('batchBadgeInterrupted');
    case 'auto-resume':
      return tx('batchBadgeAutoResume');
    case 'queued':
      return tx('batchBadgeQueued');
    case 'unread':
      return tx('batchBadgeUnread');
    case 'active-side':
      return tx('batchBadgeActiveSide');
  }
}

function worktreeStatusLabel(st: WorktreeCleanupStatus): string {
  switch (st.kind) {
    case 'will-reclaim':
      return tx('batchWtWillReclaim', { branch: st.branch, size: fmtBytes(st.sizeBytes) });
    case 'unmerged-kept':
      return tx('batchWtUnmergedKept', { branch: st.branch });
    case 'shared-kept':
      return tx('batchWtSharedKept', { branch: st.branch, count: st.remainingCount });
    case 'attached':
      return tx('batchWtAttachedKept', { branch: st.branch });
    case 'loading':
      return tx('batchWtChecking', { branch: st.branch });
    case 'unknown':
      return st.branch;
  }
}

function BatchDeleteModal({ req, onClose }: { req: BatchDeleteModalReq; onClose: () => void }) {
  const [, lang] = useLang();
  const hostSessions = useStore((s) => s.sessions[req.hostId]);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === req.hostId)?.status.hello);
  const hostAgentsList = hostHello?.agents;
  const acpAgents = hostHello?.acpAgents;
  const view = useStore((s) => s.view);
  const seenV = useSeenVersion();

  const [candidateIds, setCandidateIds] = useState<string[]>(() => req.candidates.map((s) => s.id));
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set(req.defaultSelectedIds));
  const [deleting, setDeleting] = useState(false);
  const [failedNotice, setFailedNotice] = useState<string | null>(null);
  const [openedAt] = useState(Date.now);
  const [wtEntries, setWtEntries] = useState<WorktreeUsageEntry[] | null>(null);
  const [wtLoading, setWtLoading] = useState(false);
  const [wtProbeGen, setWtProbeGen] = useState(0);

  // Snapshot which candidates were already running/waiting when the modal opened so we only auto-skip
  // sessions that transitioned into a busy state mid-flight.
  const wasBusyAtOpenRef = useRef<Set<string>>(
    new Set(req.candidates.filter((s) => isSessionBusy(s)).map((s) => s.id)),
  );
  const initialByIdRef = useRef<Map<string, SessionInfo>>(
    new Map(req.candidates.map((s) => [s.id, s])),
  );

  const safeClose = () => {
    if (deleting) return;
    onClose();
  };

  useBack(true, safeClose);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !deleting) {
        if (document.querySelector('.dlg-bg')) return;
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [deleting, onClose]);

  const liveById = useMemo(() => {
    const m = new Map<string, SessionInfo>();
    for (const s of hostSessions ?? []) m.set(s.id, s);
    return m;
  }, [hostSessions]);

  const rows = useMemo(() => {
    const out: SessionInfo[] = [];
    for (const id of candidateIds) {
      const live = liveById.get(id);
      if (live) out.push(live);
      else if (deleting) {
        const snap = initialByIdRef.current.get(id);
        if (snap) out.push(snap);
      }
    }
    return out;
  }, [candidateIds, liveById, deleting]);

  const hasManagedWt = useMemo(() => hasManagedWorktreeCandidates(rows), [rows]);

  // Only probe git.worktreeDiskUsage when at least one candidate owns a managed worktree.
  useEffect(() => {
    if (!hasManagedWt) return;
    let alive = true;
    setWtLoading(true);
    rpc<{ entries?: WorktreeUsageEntry[] }>(req.hostId, 'git.worktreeDiskUsage', {})
      .then((res) => {
        if (alive) setWtEntries(Array.isArray(res?.entries) ? res.entries : []);
      })
      .catch(() => {
        if (alive) setWtEntries([]);
      })
      .finally(() => {
        if (alive) setWtLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [req.hostId, hasManagedWt, wtProbeGen]);

  const activeSid = view.kind === 'session' && view.hostId === req.hostId ? view.sessionId : null;
  const sideByParent = useMemo(() => buildSideByParentMap(hostSessions ?? []), [hostSessions]);

  const rowReasons = useMemo(() => {
    void seenV;
    const m = new Map<string, ProtectionReason[]>();
    for (const s of rows) {
      m.set(
        s.id,
        getProtectionReasons(s, {
          now: openedAt,
          isUnseen: (x) => unseenTurn(req.hostId, x),
          activeSessionId: activeSid,
          sides: sideByParent.get(s.id),
        }),
      );
    }
    return m;
  }, [rows, openedAt, req.hostId, activeSid, sideByParent, seenV]);

  const selectedRows = useMemo(() => rows.filter((s) => selectedIds.has(s.id)), [rows, selectedIds]);
  const selectedBusyCount = useMemo(() => selectedRows.filter((s) => isSessionBusy(s)).length, [selectedRows]);
  const selectedPinnedCount = useMemo(() => selectedRows.filter((s) => !!s.pinned).length, [selectedRows]);
  const reclaimSummary = useMemo(
    () => summarizeReclaimableWorktrees(selectedRows, selectedIds, wtEntries, hostSessions ?? []),
    [selectedRows, selectedIds, wtEntries, hostSessions],
  );

  const dirName = basename(req.cwd) || req.cwd;
  const titleText = useMemo(() => {
    void lang;
    switch (req.rule) {
      case 'exited':
        return tx('batchTitleExited', { name: dirName });
      case 'foldedOld':
        return tx('batchTitleFoldedOld', { name: dirName });
      case 'all':
        return tx('batchTitleAll', { name: dirName });
      default:
        return tx('batchTitleSelected', { name: dirName });
    }
  }, [lang, req.rule, dirName]);

  const allChecked = rows.length > 0 && rows.every((s) => selectedIds.has(s.id));
  const toggleRow = (id: string) => {
    if (deleting) return;
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const toggleAll = () => {
    if (deleting) return;
    if (allChecked) {
      setSelectedIds(new Set());
    } else {
      setSelectedIds(new Set(rows.map((s) => s.id)));
    }
  };

  const runDelete = async () => {
    if (deleting || selectedRows.length === 0) return;
    const latest = getState().sessions[req.hostId] ?? [];
    const checkedIds = selectedRows.map((s) => s.id);
    const { toDelete, skippedBusyIds } = recheckBeforeDelete(checkedIds, wasBusyAtOpenRef.current, latest);

    if (toDelete.length === 0) {
      if (skippedBusyIds.length > 0) {
        toast(tx('batchSkippedAllBusy', { count: skippedBusyIds.length }), 'info');
      }
      req.onComplete?.({ deletedIds: [], failedIds: [], skippedBusyIds });
      onClose();
      return;
    }

    setDeleting(true);
    setFailedNotice(null);

    const curView = getState().view;
    const curActiveSid = curView.kind === 'session' && curView.hostId === req.hostId ? curView.sessionId : null;
    const release = markSessionsDeleting(
      req.hostId,
      toDelete.map((s) => s.id),
    );

    try {
      const res = await executeBatchDeleteWithFallback({
        targets: toDelete,
        activeSessionId: curActiveSid,
        batchDelete: (sessionIds) =>
          rpc<SessionBatchDeleteRpcResponse>(req.hostId, 'session.batchDelete', { sessionIds }),
        deleteOne: async (s) => {
          await rpc(req.hostId, 'session.delete', { sessionId: s.id });
        },
        isUnsupported: isUnknownMethod,
      });

      const deletedAllIds = [...res.deletedIds];
      if (res.deletedSessions.length > 0) {
        const wsTerms = findOrphanedWorkspaceTerminals(
          getState().sessions[req.hostId] ?? latest,
          res.deletedSessions,
          req.cwd,
        );
        if (wsTerms.length > 0) {
          try {
            const termRes = await executeBatchDeleteWithFallback({
              targets: wsTerms,
              batchDelete: (sessionIds) =>
                rpc<SessionBatchDeleteRpcResponse>(req.hostId, 'session.batchDelete', { sessionIds }),
              deleteOne: async (term) => {
                await rpc(req.hostId, 'session.delete', { sessionId: term.id });
              },
              isUnsupported: isUnknownMethod,
            });
            deletedAllIds.push(...termRes.deletedIds);
          } catch {
            // Best-effort cleanup for hidden workspace-shared bottom terminals
          }
        }
      }

      if (deletedAllIds.length > 0) {
        handleSessionsRemoved(req.hostId, deletedAllIds);
      }

      const deletedCount = res.deletedIds.length;
      const failedCount = res.failedIds.length;
      const skippedCount = skippedBusyIds.length;

      req.onComplete?.({
        deletedIds: res.deletedIds,
        failedIds: res.failedIds,
        skippedBusyIds,
      });

      if (failedCount > 0) {
        const msg =
          skippedCount > 0
            ? tx('batchResultPartialWithSkipped', { deleted: deletedCount, failed: failedCount, skipped: skippedCount })
            : tx('deletedSessionsFailed', { v: deletedCount, failed: failedCount });
        toast(msg, 'error');
        setFailedNotice(tx('batchFailedKeepCheckedHint', { failed: failedCount }));
        const failedSet = new Set(res.failedIds);
        setCandidateIds((prev) => prev.filter((id) => failedSet.has(id)));
        setSelectedIds(failedSet);
        setWtProbeGen((n) => n + 1);
        return;
      }

      if (skippedCount > 0) {
        toast(tx('batchResultDeletedWithSkipped', { deleted: deletedCount, skipped: skippedCount }), 'info');
      } else {
        toast(tx('deletedSessions', { length: deletedCount }), 'info');
      }
      onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      release();
      setDeleting(false);
    }
  };

  const hasRiskWarning = selectedBusyCount > 0 || selectedPinnedCount > 0;
  const riskMessage =
    selectedBusyCount > 0 && selectedPinnedCount > 0
      ? tx('batchRiskBusyAndPinned', { busy: selectedBusyCount, pinned: selectedPinnedCount })
      : selectedBusyCount > 0
        ? tx('batchRiskBusyOnly', { busy: selectedBusyCount })
        : selectedPinnedCount > 0
          ? tx('batchRiskPinnedOnly', { pinned: selectedPinnedCount })
          : '';

  return (
    <div className="modal-bg" onClick={safeClose}>
      <div
        className="modal bd-modal"
        role="dialog"
        aria-modal="true"
        aria-label={titleText}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="modal-head bd-head">
          <div className="row bd-head-title">
            <Icon name="trash" size={16} />
            <h3 className="truncate">{titleText}</h3>
          </div>
          <button type="button" className="icon-btn" onClick={safeClose} disabled={deleting} title={tx('batchClose')}>
            <Icon name="x" size={15} />
          </button>
        </div>

        <div className={`bd-banner ${hasRiskWarning ? 'warn' : ''}`}>
          <Icon name={hasRiskWarning ? 'alert' : 'shield'} size={14} />
          <div className="bd-banner-text">
            <div>{tx('onlyRemovesTheRecordsIn')}</div>
            {hasRiskWarning ? (
              <div className="bd-banner-sub">{riskMessage}</div>
            ) : (
              req.protectedCount > 0 && (
                <div className="bd-banner-sub">{tx('batchProtectedNotice', { count: req.protectedCount })}</div>
              )
            )}
          </div>
        </div>

        {failedNotice && (
          <div className="bd-banner err">
            <Icon name="alert" size={14} />
            <span>{failedNotice}</span>
          </div>
        )}

        <div className="bd-toolbar">
          <label className="bd-select-all">
            <input type="checkbox" checked={allChecked} disabled={deleting || rows.length === 0} onChange={toggleAll} />
            <span>{allChecked ? tx('batchDeselectAll') : tx('batchSelectAll')}</span>
          </label>
          <span className="bd-count muted small">
            {tx('batchSelectedCount', { selected: selectedRows.length, total: rows.length })}
          </span>
        </div>

        <div className="bd-list">
          {rows.length === 0 ? (
            <div className="muted small pad">{tx('batchEmptyList')}</div>
          ) : (
            rows.map((s) => {
              const checked = selectedIds.has(s.id);
              const badge = resolveSessionBadge(s, hostAgentsList, acpAgents);
              const reasons = rowReasons.get(s.id) ?? [];
              const wtStatus = resolveWorktreeCleanupStatus(s, selectedIds, wtEntries, wtLoading, hostSessions ?? []);
              const usageBadge = formatSessionUsageBadge(s);
              return (
                <label key={s.id} className={`bd-row ${checked ? 'is-checked' : 'is-unchecked'}`}>
                  <input
                    type="checkbox"
                    checked={checked}
                    disabled={deleting}
                    onChange={() => toggleRow(s.id)}
                  />
                  <span className="bd-row-badge">
                    <ToolBadge
                      tool={badge.tool}
                      size={16}
                      label={badge.label}
                      color={badge.color}
                    />
                  </span>
                  <div className="bd-row-main">
                    <div className="bd-row-top">
                      <span className="bd-row-title truncate">{s.title || tx('newSession')}</span>
                      <span className="bd-row-meta">
                        {usageBadge && (
                          <span className="bd-meta-chip mono">
                            {usageBadge.kind === 'tokens'
                              ? tx('batchMetaTokens', { value: usageBadge.value })
                              : tx('batchMetaCredits', { value: usageBadge.value })}
                          </span>
                        )}
                        {s.updatedAt > 0 && <span className="bd-meta-time">{timeAgo(s.updatedAt)}</span>}
                      </span>
                    </div>
                    {(reasons.length > 0 || wtStatus) && (
                      <div className="bd-row-tags">
                        {reasons.map((r) => (
                          <span
                            key={r}
                            className={`bd-tag ${r === 'running' || r === 'waiting-permission' || r === 'pinned' ? 'warn' : 'muted'}`}
                          >
                            {protectionLabel(r)}
                          </span>
                        ))}
                        {wtStatus && (
                          <span
                            className={`bd-tag mono ${
                              wtStatus.kind === 'will-reclaim'
                                ? 'ok'
                                : wtStatus.kind === 'unmerged-kept'
                                  ? 'muted'
                                  : 'muted'
                            }`}
                            title={s.cwd}
                          >
                            <Icon name="git-branch" size={10} />
                            <span>{worktreeStatusLabel(wtStatus)}</span>
                          </span>
                        )}
                      </div>
                    )}
                  </div>
                </label>
              );
            })
          )}
        </div>

        <div className="bd-foot">
          <div className="bd-foot-note muted small truncate">
            {reclaimSummary.count > 0
              ? tx('batchReclaimFooter', { count: reclaimSummary.count, size: fmtBytes(reclaimSummary.bytes) })
              : tx('batchUncheckHint')}
          </div>
          <div className="bd-foot-acts">
            <button type="button" className="btn" disabled={deleting} onClick={safeClose}>
              {tx('batchCancel')}
            </button>
            <button
              type="button"
              className="btn danger"
              disabled={deleting || selectedRows.length === 0}
              onClick={() => void runDelete()}
            >
              {deleting ? tx('batchDeleting') : tx('batchDeleteConfirm', { count: selectedRows.length })}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
