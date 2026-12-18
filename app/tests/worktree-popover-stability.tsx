import '@fontsource-variable/inter';
import { useCallback, useEffect, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { getT, setLangPref, useLang } from '../src/i18n';
import '../src/styles.css';
import type { SessionInfo } from '../src/types';
import type { WorktreeChoice } from '../src/worktreePickerModel';
import type { BranchEntry, WorktreeEntry } from '../src/components/GitOpsDialogs';
import { Icon } from '../src/components/Icon';
import { WorktreePopover } from '../src/components/WorktreePopover';

const tx = getT('newSession');

type ScenarioPreset =
  | 'cold-8-branches'
  | 'existing-details'
  | 'hot-4-branches'
  | 'top-tight'
  | 'short-viewport'
  | 'narrow-wrap';

interface ScenarioState {
  hostId: string;
  cwd: string;
  busy: boolean;
  canUseWorktree: boolean;
  currentBranch: string;
  defaultBranch: string;
  busyInMain: boolean;
  choice: WorktreeChoice;
  branches: BranchEntry[];
  branchesLoading: boolean;
  existingWorktrees: WorktreeEntry[];
  detailsLoading: boolean;
  hostSessions: SessionInfo[];
  statsHeight: number;
  sidebarWidth: number;
  topSpacer: number;
  bottomSpacer: number;
  chipsMaxWidth: number | null;
  branchDelayMs: number;
  detailDelayMs: number;
  pendingBranches: BranchEntry[] | null;
  pendingExisting: WorktreeEntry[] | null;
}

const EIGHT_BRANCHES: BranchEntry[] = [
  { name: 'feature-mr-review', current: true, ahead: 2 },
  { name: 'main', current: false },
  { name: 'master', current: false, behind: 1 },
  { name: 'feat/worktree-stability', current: false, ahead: 1 },
  { name: 'feat/streaming-tables', current: false },
  { name: 'feat/collab-apply', current: false },
  { name: 'fix/session-rewind', current: false },
  { name: 'release/v1.4', current: false },
  { name: 'tmp/amber-fox', current: false },
  { name: 'tmp/coral-comet', current: false },
];

const FOUR_BRANCHES: BranchEntry[] = [
  { name: 'main', current: true },
  { name: 'develop', current: false },
  { name: 'feat/alpha', current: false },
  { name: 'fix/beta', current: false },
];

const TEMP_OCCUPIED_WORKTREES: WorktreeEntry[] = [];

const TEMP_BRANCH_HOLDERS: WorktreeEntry[] = [
  {
    path: '/repo/gitlab-ai-assistant',
    head: 'abc1234',
    branch: 'feature-mr-review',
    detached: false,
    isMain: true,
    isCurrent: true,
    bare: false,
    prunable: false,
  },
  {
    path: '/home/u/.yi-console/worktrees/repo/amber-fox',
    head: 'def2345',
    branch: 'tmp/amber-fox',
    detached: false,
    isMain: false,
    isCurrent: false,
    bare: false,
    prunable: false,
  },
  {
    path: '/home/u/.yi-console/worktrees/repo/coral-comet',
    head: 'ef34567',
    branch: 'tmp/coral-comet',
    detached: false,
    isMain: false,
    isCurrent: false,
    bare: false,
    prunable: false,
  },
];

const EXISTING_COLD: WorktreeEntry[] = [
  {
    path: '/repo/gitlab-ai-assistant',
    head: 'abc1234',
    branch: 'main',
    detached: false,
    isMain: true,
    isCurrent: true,
    bare: false,
    prunable: false,
  },
  {
    path: '/home/u/.yi-console/worktrees/repo/wt-active',
    head: '111aaaa',
    branch: 'feat/active-review',
    detached: false,
    isMain: false,
    isCurrent: false,
    bare: false,
    prunable: false,
  },
  {
    path: '/home/u/.yi-console/worktrees/repo/wt-clean',
    head: '222bbbb',
    branch: 'fix/quick-patch',
    detached: false,
    isMain: false,
    isCurrent: false,
    bare: false,
    prunable: false,
  },
  {
    path: '/home/u/.yi-console/worktrees/repo/wt-merged',
    head: '333cccc',
    branch: 'feat/old-merged',
    detached: false,
    isMain: false,
    isCurrent: false,
    bare: false,
    prunable: false,
  },
];

const EXISTING_DETAILED: WorktreeEntry[] = [
  EXISTING_COLD[0],
  { ...EXISTING_COLD[1], dirtyCount: 3, ahead: 2, merged: false },
  { ...EXISTING_COLD[2], dirtyCount: 0, ahead: 0, merged: false },
  { ...EXISTING_COLD[3], dirtyCount: 0, ahead: 0, merged: true },
];

const BASE_SESSIONS: SessionInfo[] = [
  {
    id: 'sess-1',
    tool: 'claude',
    mode: 'structured',
    cwd: '/home/u/.yi-console/worktrees/repo/wt-active',
    title: 'Active review worker',
    status: 'running',
    externalId: null,
    createdAt: 1000,
    updatedAt: 2000,
  },
];

function buildPreset(preset: ScenarioPreset): ScenarioState {
  switch (preset) {
    case 'cold-8-branches':
      return {
        hostId: 'local',
        cwd: '/repo/gitlab-ai-assistant',
        busy: false,
        canUseWorktree: true,
        currentBranch: 'feature-mr-review',
        defaultBranch: 'main',
        busyInMain: true,
        choice: { kind: 'new', base: 'feature-mr-review' },
        branches: [],
        branchesLoading: false,
        existingWorktrees: TEMP_OCCUPIED_WORKTREES,
        detailsLoading: false,
        hostSessions: [],
        statsHeight: 280,
        sidebarWidth: 0,
        topSpacer: 0,
        bottomSpacer: 0,
        chipsMaxWidth: null,
        branchDelayMs: 280,
        detailDelayMs: 0,
        pendingBranches: EIGHT_BRANCHES.slice(0, 8),
        pendingExisting: null,
      };
    case 'existing-details':
      return {
        hostId: 'local',
        cwd: '/repo/gitlab-ai-assistant',
        busy: false,
        canUseWorktree: true,
        currentBranch: 'main',
        defaultBranch: 'main',
        busyInMain: false,
        choice: { kind: 'new', base: 'main' },
        branches: EIGHT_BRANCHES,
        branchesLoading: false,
        existingWorktrees: EXISTING_COLD,
        detailsLoading: false,
        hostSessions: BASE_SESSIONS,
        statsHeight: 280,
        sidebarWidth: 0,
        topSpacer: 0,
        bottomSpacer: 0,
        chipsMaxWidth: null,
        branchDelayMs: 0,
        detailDelayMs: 160,
        pendingBranches: null,
        pendingExisting: EXISTING_DETAILED,
      };
    case 'hot-4-branches':
      return {
        hostId: 'local',
        cwd: '/repo/small-repo',
        busy: false,
        canUseWorktree: true,
        currentBranch: 'main',
        defaultBranch: 'main',
        busyInMain: false,
        choice: { kind: 'new', base: 'main' },
        branches: FOUR_BRANCHES,
        branchesLoading: false,
        existingWorktrees: TEMP_OCCUPIED_WORKTREES,
        detailsLoading: false,
        hostSessions: [],
        statsHeight: 280,
        sidebarWidth: 0,
        topSpacer: 0,
        bottomSpacer: 0,
        chipsMaxWidth: null,
        branchDelayMs: 0,
        detailDelayMs: 0,
        pendingBranches: null,
        pendingExisting: null,
      };
    case 'top-tight':
      return {
        hostId: 'local',
        cwd: '/repo/gitlab-ai-assistant',
        busy: false,
        canUseWorktree: true,
        currentBranch: 'feature-mr-review',
        defaultBranch: 'main',
        busyInMain: false,
        choice: { kind: 'new', base: 'feature-mr-review' },
        branches: [],
        branchesLoading: false,
        existingWorktrees: TEMP_OCCUPIED_WORKTREES,
        detailsLoading: false,
        hostSessions: [],
        statsHeight: 0,
        sidebarWidth: 0,
        topSpacer: 0,
        bottomSpacer: 620,
        chipsMaxWidth: null,
        branchDelayMs: 160,
        detailDelayMs: 0,
        pendingBranches: EIGHT_BRANCHES.slice(0, 8),
        pendingExisting: null,
      };
    case 'short-viewport':
      return {
        hostId: 'local',
        cwd: '/repo/gitlab-ai-assistant',
        busy: false,
        canUseWorktree: true,
        currentBranch: 'feature-mr-review',
        defaultBranch: 'main',
        busyInMain: false,
        choice: { kind: 'new', base: 'feature-mr-review' },
        branches: [],
        branchesLoading: false,
        existingWorktrees: TEMP_OCCUPIED_WORKTREES,
        detailsLoading: false,
        hostSessions: [],
        statsHeight: 90,
        sidebarWidth: 0,
        topSpacer: 0,
        bottomSpacer: 0,
        chipsMaxWidth: null,
        branchDelayMs: 140,
        detailDelayMs: 0,
        pendingBranches: EIGHT_BRANCHES.slice(0, 8),
        pendingExisting: null,
      };
    case 'narrow-wrap':
      return {
        hostId: 'local',
        cwd: '/repo/wrap-test',
        busy: false,
        canUseWorktree: true,
        currentBranch: 'dev',
        defaultBranch: 'main',
        busyInMain: false,
        choice: { kind: 'new', base: 'dev' },
        branches: EIGHT_BRANCHES.slice(0, 8),
        branchesLoading: false,
        existingWorktrees: TEMP_OCCUPIED_WORKTREES,
        detailsLoading: false,
        hostSessions: [],
        statsHeight: 280,
        sidebarWidth: 0,
        topSpacer: 0,
        bottomSpacer: 0,
        chipsMaxWidth: 420,
        branchDelayMs: 0,
        detailDelayMs: 0,
        pendingBranches: null,
        pendingExisting: null,
      };
  }
}

declare global {
  interface Window {
    __WT_TEST__?: {
      setTheme: (theme: 'light' | 'dark') => void;
      setLang: (lang: 'zh' | 'en') => void;
      loadPreset: (preset: ScenarioPreset) => void;
      setOpen: (open: boolean) => void;
      isOpen: () => boolean;
      enableTempBranches: () => void;
      triggerHotBranchesRefresh: (durationMs?: number) => void;
      triggerHotDetailsRefresh: (durationMs?: number) => void;
      startHeartbeat: (intervalMs?: number) => void;
      stopHeartbeat: () => void;
      setStatsHeight: (h: number) => void;
      setSidebarWidth: (w: number) => void;
      setScrollPadding: (top: number, bottom: number) => void;
      setBusy: (busy: boolean) => void;
      setBranchDelayMs: (ms: number) => void;
      setContext: (hostId: string, cwd: string, choice?: WorktreeChoice) => void;
      pushBackgroundChoiceLabel: (baseBranch: string) => void;
      appendBranch: (name: string) => void;
      getEnsureCount: () => number;
      resetEnsureCount: () => void;
      getSelectedHistory: () => WorktreeChoice[];
      getChipText: () => string;
    };
  }
}

function formatChipLabel(choice: WorktreeChoice): string {
  if (choice.kind === 'new') {
    if (choice.branch) return tx('worktreeChipNewNamed', { branch: choice.branch });
    if (!choice.base || choice.base === 'HEAD') return tx('worktreeChipNewDefault');
    return tx('worktreeChipNew', { base: choice.base });
  }
  if (choice.kind === 'existing') return tx('worktreeChipExisting', { branch: choice.branch });
  return tx('mainDirectory');
}

function Fixture() {
  const [, lang] = useLang();
  const [st, setSt] = useState<ScenarioState>(() => buildPreset('cold-8-branches'));
  const [wtOpen, setWtOpen] = useState(false);
  const wtChipRef = useRef<HTMLButtonElement>(null);
  const ensureCountRef = useRef(0);
  const selectedRef = useRef<WorktreeChoice[]>([]);
  const timersRef = useRef<number[]>([]);
  const heartbeatRef = useRef<number | null>(null);
  const stRef = useRef(st);
  stRef.current = st;
  const openRef = useRef(wtOpen);
  openRef.current = wtOpen;

  const clearTimers = useCallback(() => {
    for (const id of timersRef.current) window.clearTimeout(id);
    timersRef.current = [];
  }, []);

  const stopHeartbeat = useCallback(() => {
    if (heartbeatRef.current !== null) {
      window.clearInterval(heartbeatRef.current);
      heartbeatRef.current = null;
    }
  }, []);

  useEffect(() => () => {
    clearTimers();
    stopHeartbeat();
  }, [clearTimers, stopHeartbeat]);

  const ensureExpandedData = useCallback((tab: 'new' | 'existing') => {
    ensureCountRef.current += 1;
    const cur = stRef.current;
    if (tab === 'new' && cur.pendingBranches && cur.branches.length === 0 && !cur.branchesLoading) {
      setSt((prev) => ({ ...prev, branchesLoading: true }));
      const nextBranches = cur.pendingBranches;
      const delay = cur.branchDelayMs;
      const id = window.setTimeout(() => {
        setSt((prev) => ({
          ...prev,
          branches: nextBranches,
          branchesLoading: false,
          pendingBranches: null,
        }));
      }, delay);
      timersRef.current.push(id);
    }
    if (tab === 'existing' && cur.pendingExisting && !cur.detailsLoading) {
      setSt((prev) => ({ ...prev, detailsLoading: true }));
      const nextExisting = cur.pendingExisting;
      const delay = cur.detailDelayMs;
      const id = window.setTimeout(() => {
        setSt((prev) => ({
          ...prev,
          existingWorktrees: nextExisting,
          detailsLoading: false,
          pendingExisting: null,
        }));
      }, delay);
      timersRef.current.push(id);
    }
  }, []);

  const closeWt = useCallback(() => setWtOpen(false), []);

  // Mirror NewSession.tsx wtChipSnapshotRef exact freeze/unfreeze guard
  const liveChipLabel = formatChipLabel(st.choice);
  const wtChipSnapshotRef = useRef<{ key: string; visible: boolean; active: boolean; label: string }>({
    key: '',
    visible: false,
    active: false,
    label: '',
  });
  if (!st.busy) {
    const nextVisible = st.canUseWorktree;
    const curKey = `${st.hostId}::${st.cwd}::${lang}`;
    const prev = wtChipSnapshotRef.current;
    if (wtOpen && nextVisible && prev.visible && prev.key === curKey) {
      // Freeze trigger chip label and active styling while the popover is open within the same
      // (hostId, cwd, lang) context so background updates cannot wrap `.ns-chips`.
    } else {
      wtChipSnapshotRef.current = {
        key: curKey,
        visible: nextVisible,
        active: st.choice.kind !== 'main',
        label: liveChipLabel,
      };
    }
  }
  const wtChipView = wtChipSnapshotRef.current;

  useEffect(() => {
    window.__WT_TEST__ = {
      setTheme: (theme) => {
        document.documentElement.dataset.theme = theme;
      },
      setLang: (nextLang) => {
        setLangPref(nextLang);
      },
      loadPreset: (preset) => {
        clearTimers();
        stopHeartbeat();
        ensureCountRef.current = 0;
        selectedRef.current = [];
        setWtOpen(false);
        setSt(buildPreset(preset));
      },
      setOpen: (open) => setWtOpen(open),
      isOpen: () => openRef.current,
      enableTempBranches: () => {
        setSt((prev) => ({
          ...prev,
          branches: EIGHT_BRANCHES,
          existingWorktrees: TEMP_BRANCH_HOLDERS,
          branchesLoading: false,
          pendingBranches: null,
        }));
      },
      triggerHotBranchesRefresh: (durationMs = 180) => {
        setSt((prev) => ({ ...prev, branchesLoading: true }));
        const id = window.setTimeout(() => {
          setSt((prev) => ({ ...prev, branchesLoading: false }));
        }, durationMs);
        timersRef.current.push(id);
      },
      triggerHotDetailsRefresh: (durationMs = 180) => {
        setSt((prev) => ({ ...prev, detailsLoading: true }));
        const id = window.setTimeout(() => {
          setSt((prev) => ({ ...prev, detailsLoading: false }));
        }, durationMs);
        timersRef.current.push(id);
      },
      startHeartbeat: (intervalMs = 100) => {
        stopHeartbeat();
        let tick = 0;
        heartbeatRef.current = window.setInterval(() => {
          tick += 1;
          setSt((prev) => ({
            ...prev,
            hostSessions: [
              {
                ...BASE_SESSIONS[0],
                updatedAt: 2000 + tick,
              },
            ],
          }));
        }, intervalMs);
      },
      stopHeartbeat,
      setStatsHeight: (h) => setSt((prev) => ({ ...prev, statsHeight: h })),
      setSidebarWidth: (w) => setSt((prev) => ({ ...prev, sidebarWidth: w })),
      setScrollPadding: (top, bottom) => setSt((prev) => ({ ...prev, topSpacer: top, bottomSpacer: bottom })),
      setBusy: (busy) => setSt((prev) => ({ ...prev, busy })),
      setBranchDelayMs: (ms) => setSt((prev) => ({ ...prev, branchDelayMs: ms })),
      setContext: (hostId, cwd, nextChoice) =>
        setSt((prev) => ({
          ...prev,
          hostId,
          cwd,
          ...(nextChoice
            ? {
                choice: nextChoice,
                ...(nextChoice.kind === 'new' && nextChoice.base ? { currentBranch: nextChoice.base } : {}),
              }
            : {}),
        })),
      pushBackgroundChoiceLabel: (baseBranch) =>
        setSt((prev) => ({
          ...prev,
          currentBranch: baseBranch,
          choice: { kind: 'new', base: baseBranch },
        })),
      appendBranch: (name) =>
        setSt((prev) => ({
          ...prev,
          branches: [...prev.branches, { name, current: false }],
        })),
      getEnsureCount: () => ensureCountRef.current,
      resetEnsureCount: () => {
        ensureCountRef.current = 0;
      },
      getSelectedHistory: () => [...selectedRef.current],
      getChipText: () => wtChipRef.current?.textContent?.trim() ?? '',
    };
    return () => {
      delete window.__WT_TEST__;
    };
  }, [clearTimers, stopHeartbeat]);

  const showStats = st.statsHeight > 0;

  return (
    <div className="app-body" style={{ display: 'flex', height: '100vh', width: '100vw', overflow: 'hidden' }}>
      {st.sidebarWidth > 0 && (
        <aside
          data-testid="mock-sidebar"
          style={{
            width: st.sidebarWidth,
            flex: 'none',
            borderRight: '1px solid var(--border)',
            background: 'var(--bg-2)',
          }}
        />
      )}
      <main className="main" style={{ flex: 1, minWidth: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
        <div className="page ns-page" style={{ flex: 1, overflowY: 'auto' }}>
          {st.topSpacer > 0 && <div style={{ height: st.topSpacer, flex: 'none' }} />}
          <div className={`ns-center${showStats ? ' ns-with-stats' : ''}`}>
            <div className="ns-hero">
              <h2 className="ns-title">{tx('whatShouldItDo')}</h2>
              {showStats && (
                <div
                  data-testid="mock-stats"
                  style={{
                    width: '100%',
                    height: st.statsHeight,
                    borderRadius: 12,
                    border: '1px solid var(--border)',
                    background: 'var(--panel)',
                    padding: 16,
                    display: 'flex',
                    flexDirection: 'column',
                    justifyContent: 'space-between',
                  }}
                >
                  <div style={{ fontSize: 12, color: 'var(--text-3)' }}>Activity Overview</div>
                  <div
                    style={{
                      display: 'grid',
                      gridTemplateColumns: 'repeat(26, 1fr)',
                      gap: 4,
                      flex: 1,
                      alignItems: 'center',
                      padding: '12px 0',
                    }}
                  >
                    {Array.from({ length: 78 }, (_, idx) => (
                      <div
                        key={idx}
                        style={{
                          height: 11,
                          borderRadius: 2,
                          background: idx % 7 === 0 ? 'var(--link)' : 'var(--bg-3)',
                          opacity: idx % 7 === 0 ? 0.55 : 0.7,
                        }}
                      />
                    ))}
                  </div>
                </div>
              )}
            </div>

            <div className="ns-bottom">
              <div className="ns-chips" style={st.chipsMaxWidth ? { maxWidth: st.chipsMaxWidth } : undefined}>
                <button type="button" className="ns-chip">
                  <Icon name="laptop" size={14} />
                  <span className="truncate">Local</span>
                  <Icon name="down" size={11} />
                </button>
                <button type="button" className="ns-chip">
                  <Icon name="folder" size={14} />
                  <span className="truncate">gitlab-ai-assistant</span>
                  <Icon name="down" size={11} />
                </button>
                {wtChipView.visible && (
                  <>
                    <button
                      ref={wtChipRef}
                      type="button"
                      disabled={st.busy}
                      className={`ns-chip ns-wt-chip ${wtChipView.active ? 'active' : ''}`}
                      title={tx('worktreeChipTip')}
                      aria-expanded={!st.busy && wtOpen}
                      aria-haspopup="dialog"
                      onPointerDown={(e) => {
                        if (st.busy || wtOpen || (e.pointerType === 'mouse' && e.button !== 0)) return;
                        ensureExpandedData(st.choice.kind === 'existing' ? 'existing' : 'new');
                      }}
                      onClick={() => setWtOpen((v) => !v)}
                    >
                      <Icon name="git-branch" size={14} />
                      <span className="truncate">{wtChipView.label}</span>
                      <Icon name="down" size={11} />
                    </button>
                    {!st.busy && wtOpen && wtChipRef.current && (
                      <WorktreePopover
                        anchor={wtChipRef.current}
                        home="/home/u"
                        currentBranch={st.currentBranch}
                        defaultBranch={st.defaultBranch}
                        busyInMain={st.busyInMain}
                        choice={st.choice}
                        branches={st.branches}
                        branchesLoading={st.branchesLoading}
                        existingWorktrees={st.existingWorktrees}
                        detailsLoading={st.detailsLoading}
                        hostSessions={st.hostSessions}
                        onOpenTab={ensureExpandedData}
                        onSelect={(nextChoice) => {
                          selectedRef.current.push(nextChoice);
                          setSt((prev) => ({ ...prev, choice: nextChoice }));
                        }}
                        onClose={closeWt}
                      />
                    )}
                  </>
                )}
                <button type="button" className="ns-chip">
                  <span className="truncate">Agent</span>
                  <Icon name="down" size={11} />
                </button>
                <button type="button" className="ns-chip">
                  <span className="truncate">Chat</span>
                  <Icon name="down" size={11} />
                </button>
              </div>

              <div
                className="composer"
                style={{
                  minHeight: 112,
                  padding: 14,
                  border: '1px solid var(--border)',
                  borderRadius: 12,
                  background: 'var(--panel)',
                  color: 'var(--text-3)',
                  fontSize: 13,
                }}
              >
                New session prompt area
              </div>
            </div>
          </div>
          {st.bottomSpacer > 0 && <div style={{ height: st.bottomSpacer, flex: 'none' }} />}
        </div>
      </main>
    </div>
  );
}

createRoot(document.getElementById('root')!).render(<Fixture />);
