import { useEffect, useState, useSyncExternalStore } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { rpc } from '../transport';
import { Icon } from './Icon';
import { askConfirm } from './Overlay';

const tx = getT('filePanel');

let spaceHostId: string | null = null;
const spaceSubs = new Set<() => void>();
const setSpaceHostId = (next: string | null) => {
  spaceHostId = next;
  spaceSubs.forEach((f) => f());
};

/** Open the Worktree Disk Space Manager modal for any host from anywhere in the UI. */
export function openWorktreeSpaceModal(hostId: string) {
  setSpaceHostId(hostId);
}

/** Mounted once at App root so Sidebar, SessionView, and BranchWorktreePopover can launch the Space Manager. */
export function WorktreeSpaceModalHost() {
  const hostId = useSyncExternalStore(
    (cb) => {
      spaceSubs.add(cb);
      return () => spaceSubs.delete(cb);
    },
    () => spaceHostId,
  );
  return hostId ? <WorktreeSpaceModal hostId={hostId} onClose={() => setSpaceHostId(null)} /> : null;
}

export interface WorktreeUsageEntry {
  path: string;
  repoRoot?: string | null;
  branch?: string | null;
  sizeBytes: number;
  modifiedAt?: number | null;
  cleanAndMerged: boolean;
  sessionCount: number;
}

export interface WorktreeDiskUsageResult {
  root: string;
  totalBytes: number;
  reclaimableBytes: number;
  entries: WorktreeUsageEntry[];
}

export interface WorktreeConfigResult {
  found: boolean;
  isWorktree?: boolean;
  configPath?: string | null;
  sharedDirectories: string[];
  includePatterns: string[];
  setupHook?: { script: string; sha256: string; trusted: boolean } | null;
  archiveHook?: { script: string; sha256: string; trusted: boolean } | null;
}

function fmtBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

/**
 * Check whether the repository declares an untrusted `scripts.archive` hook; if so, prompt the user
 * to explicitly trust its SHA-256 hash before removing a worktree (returns the approved hash, or
 * undefined if no archive hook exists, it is already trusted, or the user chooses to skip it).
 */
export async function maybeApproveArchiveHook(
  hostId: string,
  cwd: string,
): Promise<string | undefined> {
  if (!hostId || !cwd) return undefined;
  let cfg: WorktreeConfigResult | null = null;
  try {
    cfg = await rpc<WorktreeConfigResult>(hostId, 'git.worktreeConfig', { cwd });
  } catch {
    return undefined;
  }
  const hook = cfg?.archiveHook;
  if (!cfg?.found || !hook || hook.trusted) return undefined;
  const ok = await askConfirm({
    title: tx('worktreeArchiveHookTrustTitle'),
    message: tx('worktreeArchiveHookTrustBody', {
      file: cfg.configPath || '.yi/worktree.yaml',
      sha256: hook.sha256.slice(0, 16),
      script: hook.script.slice(0, 400),
    }),
    okText: tx('worktreeHookTrustAndRun'),
  });
  return ok ? hook.sha256 : undefined;
}

/**
 * Compact worktree hook chip(s) shown when a repository declares `.yi/worktree.yaml`
 * `scripts.setup` / `scripts.archive`; enforces explicit SHA-256 trust confirmation before running
 * arbitrary repo scripts.
 */
export function WorktreeHookBanner({
  hostId,
  cwd,
}: {
  hostId: string;
  cwd: string;
}) {
  useLang();
  const [cfg, setCfg] = useState<WorktreeConfigResult | null>(null);
  const [running, setRunning] = useState(false);

  useEffect(() => {
    if (!hostId || !cwd) return;
    let alive = true;
    rpc<WorktreeConfigResult>(hostId, 'git.worktreeConfig', { cwd })
      .then((res) => {
        if (alive) setCfg(res);
      })
      .catch(() => {
        if (alive) setCfg(null);
      });
    return () => {
      alive = false;
    };
  }, [hostId, cwd]);

  const setupHook = cfg?.found && cfg.isWorktree ? cfg.setupHook ?? null : null;
  const untrustedArchiveHook =
    cfg?.found && cfg.isWorktree && cfg.archiveHook && !cfg.archiveHook.trusted ? cfg.archiveHook : null;
  if (!setupHook && !untrustedArchiveHook) return null;

  const runSetup = async () => {
    if (running || !setupHook || !cfg) return;
    let approveSha256: string | undefined;
    if (!setupHook.trusted) {
      const ok = await askConfirm({
        title: tx('worktreeHookTrustTitle'),
        message: tx('worktreeHookTrustBody', {
          file: cfg.configPath || '.yi/worktree.yaml',
          sha256: setupHook.sha256.slice(0, 16),
          script: setupHook.script.slice(0, 400),
        }),
        okText: tx('worktreeHookTrustAndRun'),
      });
      if (!ok) return;
      approveSha256 = setupHook.sha256;
    }
    setRunning(true);
    try {
      const res = await rpc<{ ok: boolean; exitCode: number; output?: string }>(hostId, 'git.worktreeRunHook', {
        cwd,
        worktreePath: cwd,
        hook: 'setup',
        approveSha256,
      });
      if (res?.ok) {
        toast(tx('worktreeHookSuccess'));
        setCfg((cur) => (cur && cur.setupHook ? { ...cur, setupHook: { ...cur.setupHook, trusted: true } } : cur));
      } else {
        toast(tx('worktreeHookFailed', { code: res?.exitCode ?? 1 }), 'error');
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setRunning(false);
    }
  };

  const trustArchive = async () => {
    if (running || !untrustedArchiveHook || !cfg) return;
    const ok = await askConfirm({
      title: tx('worktreeArchiveHookTrustTitle'),
      message: tx('worktreeArchiveHookTrustBody', {
        file: cfg.configPath || '.yi/worktree.yaml',
        sha256: untrustedArchiveHook.sha256.slice(0, 16),
        script: untrustedArchiveHook.script.slice(0, 400),
      }),
      okText: tx('worktreeArchiveHookTrustOnly'),
    });
    if (!ok) return;
    setRunning(true);
    try {
      const res = await rpc<{ ok: boolean }>(hostId, 'git.worktreeRunHook', {
        cwd,
        worktreePath: cwd,
        hook: 'archive',
        approveSha256: untrustedArchiveHook.sha256,
        trustOnly: true,
      });
      if (res?.ok) {
        toast(tx('worktreeArchiveHookTrusted'));
        setCfg((cur) => (cur && cur.archiveHook ? { ...cur, archiveHook: { ...cur.archiveHook, trusted: true } } : cur));
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setRunning(false);
    }
  };

  return (
    <>
      {setupHook && (
        <button
          type="button"
          className={`wt-hook-chip ${setupHook.trusted ? 'trusted' : 'untrusted'}`}
          disabled={running}
          onClick={() => void runSetup()}
          title={setupHook.script}
        >
          <Icon name={running ? 'refresh' : setupHook.trusted ? 'check' : 'shield'} size={11} />
          <span>
            {running ? tx('worktreeHookRunning') : setupHook.trusted ? tx('worktreeHookReady') : tx('worktreeHookNeedsTrust')}
          </span>
        </button>
      )}
      {untrustedArchiveHook && (
        <button
          type="button"
          className="wt-hook-chip untrusted"
          disabled={running}
          onClick={() => void trustArchive()}
          title={untrustedArchiveHook.script}
        >
          <Icon name="shield" size={11} />
          <span>{tx('worktreeArchiveHookNeedsTrust')}</span>
        </button>
      )}
    </>
  );
}

/**
 * Worktree Disk Space Manager modal: scans managed worktrees on the host, reports total and reclaimable
 * disk space, and lets users remove individual or all clean+merged worktrees in one click.
 */
export function WorktreeSpaceModal({
  hostId,
  onClose,
}: {
  hostId: string;
  onClose: () => void;
}) {
  useLang();
  useBack(true, onClose);
  const [data, setData] = useState<WorktreeDiskUsageResult | null>(null);
  const [loading, setLoading] = useState(true);
  const [busyPath, setBusyPath] = useState<string | null>(null);
  const [cleaningAll, setCleaningAll] = useState(false);

  const load = async () => {
    setLoading(true);
    try {
      const res = await rpc<WorktreeDiskUsageResult>(hostId, 'git.worktreeDiskUsage', {});
      setData(res);
    } catch (e) {
      errorToast(e);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        if (document.querySelector('.dlg-bg')) return;
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const removeOne = async (entry: WorktreeUsageEntry) => {
    if (entry.sessionCount > 0) return;
    const ok = await askConfirm({
      title: tx('removeWorktreeTitle'),
      message: tx('removeWorktreeBody', {
        branch: entry.branch || entry.path,
        size: fmtBytes(entry.sizeBytes),
      }),
      okText: tx('remove'),
      danger: true,
    });
    if (!ok) return;
    setBusyPath(entry.path);
    try {
      const repoCwd = entry.repoRoot || entry.path;
      const approveArchiveSha256 = await maybeApproveArchiveHook(hostId, repoCwd);
      await rpc(hostId, 'git.worktreeRemove', {
        cwd: repoCwd,
        path: entry.path,
        force: !entry.cleanAndMerged,
        deleteBranch: entry.cleanAndMerged,
        approveArchiveSha256,
      });
      toast(tx('worktreeRemovedToast'));
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyPath(null);
    }
  };

  const cleanMerged = async () => {
    const targets = (data?.entries ?? []).filter((e) => e.cleanAndMerged && e.sessionCount === 0);
    if (!targets.length) return;
    const ok = await askConfirm({
      title: tx('cleanMergedWorktreesTitle', { count: targets.length }),
      message: tx('cleanMergedWorktreesBody', { size: fmtBytes(data?.reclaimableBytes ?? 0) }),
      okText: tx('cleanNow'),
      danger: true,
    });
    if (!ok) return;
    setCleaningAll(true);
    let done = 0;
    const approvedByRepo = new Map<string, string | undefined>();
    try {
      for (const entry of targets) {
        try {
          const repoCwd = entry.repoRoot || entry.path;
          if (!approvedByRepo.has(repoCwd)) {
            approvedByRepo.set(repoCwd, await maybeApproveArchiveHook(hostId, repoCwd));
          }
          await rpc(hostId, 'git.worktreeRemove', {
            cwd: repoCwd,
            path: entry.path,
            force: false,
            deleteBranch: true,
            approveArchiveSha256: approvedByRepo.get(repoCwd),
          });
          done++;
        } catch (e) {
          errorToast(e);
        }
      }
      toast(tx('cleanedWorktreesCount', { count: done }));
      await load();
    } finally {
      setCleaningAll(false);
    }
  };

  const reclaimableCount = (data?.entries ?? []).filter((e) => e.cleanAndMerged && e.sessionCount === 0).length;

  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal wt-space-modal" onClick={(e) => e.stopPropagation()} role="dialog" aria-label={tx('worktreeSpaceTitle')}>
        <div className="modal-head">
          <div className="row">
            <Icon name="git-worktree" size={16} />
            <h3>{tx('worktreeSpaceTitle')}</h3>
          </div>
          <button type="button" className="icon-btn" onClick={onClose} title={tx('close')}>
            <Icon name="x" size={15} />
          </button>
        </div>
        <div className="wt-space-summary">
          <div>
            <div className="muted small">{tx('worktreeTotalUsage')}</div>
            <strong className="mono">{data ? fmtBytes(data.totalBytes) : '—'}</strong>
          </div>
          <div>
            <div className="muted small">{tx('worktreeReclaimable')}</div>
            <strong className="mono wt-reclaim">{data ? fmtBytes(data.reclaimableBytes) : '—'}</strong>
          </div>
          <div className="wt-space-summary-acts">
            <button type="button" className="btn small" disabled={loading} onClick={() => void load()}>
              <Icon name="refresh" size={12} />
            </button>
            <button
              type="button"
              className="btn primary small"
              disabled={cleaningAll || reclaimableCount === 0}
              onClick={() => void cleanMerged()}
            >
              {tx('cleanMergedWorktreesBtn', { count: reclaimableCount })}
            </button>
          </div>
        </div>
        <div className="wt-space-list">
          {loading && !data ? (
            <div className="muted small pad">{tx('scanningWorktrees')}</div>
          ) : !data?.entries.length ? (
            <div className="muted small pad">{tx('noManagedWorktrees')}</div>
          ) : (
            data.entries.map((entry) => (
              <div key={entry.path} className="wt-space-row">
                <div className="wt-space-info">
                  <div className="wt-space-branch-line">
                    <Icon name="git-branch" size={12} />
                    <span className="mono truncate">{entry.branch || entry.path}</span>
                    {entry.cleanAndMerged ? (
                      <span className="wt-badge ok">{tx('worktreeMergedBadge')}</span>
                    ) : (
                      <span className="wt-badge warn">{tx('worktreeActiveBadge')}</span>
                    )}
                    {entry.sessionCount > 0 && (
                      <span className="wt-badge muted">{tx('worktreeBoundSessions', { n: entry.sessionCount })}</span>
                    )}
                  </div>
                  <div className="muted small mono truncate" title={entry.path}>
                    {entry.path}
                  </div>
                </div>
                <span className="wt-space-size mono">{fmtBytes(entry.sizeBytes)}</span>
                <button
                  type="button"
                  className="btn small danger-soft"
                  disabled={busyPath === entry.path || cleaningAll || entry.sessionCount > 0}
                  title={entry.sessionCount > 0 ? tx('worktreeActiveRemoveBlocked') : undefined}
                  onClick={() => void removeOne(entry)}
                >
                  {tx('remove')}
                </button>
              </div>
            ))
          )}
        </div>
      </div>
    </div>
  );
}
