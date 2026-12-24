import { getT } from '../../i18n';
import { hubCall } from '../../transport';
import {
  errorToast,
  getState,
  navigate,
  openCliImportModal,
  openNewSession,
  openSettings,
  toast,
  updateSidebarOrder,
  type HostEntry,
} from '../../store';
import { type SessionInfo } from '../../types';
import { type MenuItem } from '../Overlay';
import { writeClipboard } from '../../clipboard';
import { openWorktreeSpaceModal } from '../WorktreeSpaceModal';
import { openDirBatchDelete, openTerminal } from '../SessionActions';
import { selectDeletable } from '../../sessionBatchDelete';
import { MOD } from '../Palette';
import { unseenTurn } from '../../overview';
import { isSidebarOrderEmpty } from '../../sidebarOrder';
import { sidePrefs, type SideSort } from './prefs';

const tx = getT('sidebar');

export function dirMenu(
  hostId: string,
  cwd: string,
  connected: boolean,
  opts: {
    sessions: readonly SessionInfo[];
    staleDays: number;
    now: number;
    activeSessionId: string | null;
    onEnterBatch: () => void;
    hasCustomOrder?: boolean;
    onResetOrder?: () => void;
    reorderItems?: MenuItem[];
  },
): (MenuItem | '-')[] {
  const ctx = {
    staleDays: opts.staleDays,
    now: opts.now,
    isUnseen: (s: SessionInfo) => unseenTurn(hostId, s),
    activeSessionId: opts.activeSessionId,
  };
  const exitedSel = selectDeletable(opts.sessions, cwd, 'exited', ctx);
  const foldedOldSel = opts.staleDays > 0 ? selectDeletable(opts.sessions, cwd, 'foldedOld', ctx) : null;
  const allSel = selectDeletable(opts.sessions, cwd, 'all', ctx);
  return [
    { label: tx('searchHistoryInDirectory'), icon: 'history', disabled: !connected, run: () => openCliImportModal(hostId, cwd) },
    { label: tx('newSessionInDirectory'), icon: 'plus', disabled: !connected, run: () => openNewSession({ hostId, cwd }) },
    { label: tx('browseDirectory'), icon: 'folder', disabled: !connected, run: () => navigate({ kind: 'files', hostId, path: cwd }) },
    { label: tx('openTerminalInDirectory'), icon: 'terminal', disabled: !connected, run: () => openTerminal(hostId, cwd) },
    { label: tx('manageWorktreeSpace'), icon: 'git-worktree', disabled: !connected, run: () => openWorktreeSpaceModal(hostId) },
    { label: tx('copyPath'), icon: 'copy', run: () => writeClipboard(cwd).then(() => toast(tx('pathCopied'))) },
    ...(opts?.reorderItems?.length ? ['-' as const, ...opts.reorderItems] : []),
    ...(opts?.onResetOrder
      ? [
          '-' as const,
          {
            label: tx('resetDirOrder'),
            icon: 'undo',
            disabled: !connected || !opts.hasCustomOrder,
            run: opts.onResetOrder,
          },
        ]
      : []),
    '-',
    {
      label: tx('selectSessionsInDirectory'),
      icon: 'check-sq',
      disabled: !connected || allSel.dirTotal === 0,
      run: opts.onEnterBatch,
    },
    {
      label: tx('cleanExitedSessions'),
      icon: 'trash',
      hint: String(exitedSel.candidates.length),
      disabled: !connected || exitedSel.candidates.length === 0,
      run: () => openDirBatchDelete(hostId, cwd, 'exited', opts.staleDays, opts.now),
    },
    ...(foldedOldSel
      ? [
          {
            label: tx('cleanFoldedOldSessions'),
            icon: 'clock',
            hint: String(foldedOldSel.candidates.length),
            disabled: !connected || foldedOldSel.candidates.length === 0,
            run: () => openDirBatchDelete(hostId, cwd, 'foldedOld', opts.staleDays, opts.now),
          },
        ]
      : []),
    {
      label: tx('cleanAllSessionsInDirectory'),
      icon: 'trash',
      hint: String(allSel.dirTotal),
      danger: true,
      disabled: !connected || allSel.dirTotal === 0,
      run: () => openDirBatchDelete(hostId, cwd, 'all', opts.staleDays, opts.now),
    },
  ];
}

export function hostMenu(h: HostEntry, connect: () => void, sort: SideSort = sidePrefs().sort): (MenuItem | '-')[] {
  const id = h.config.id;
  const connected = h.status.status === 'connected';
  if (!connected) {
    return [
      { label: tx('connect'), icon: 'power', run: connect },
      { label: tx('editHost'), icon: 'edit', run: () => openSettings({ section: 'connect', hostId: id }) },
    ];
  }
  const hasCustomOrder = !isSidebarOrderEmpty(getState().sidebarOrder[id]);
  return [
    { label: tx('newSession2'), icon: 'plus', hint: `${MOD}+N`, run: () => openNewSession({ hostId: id }) },
    { label: tx('newWebBrowser'), icon: 'globe', run: () => openNewSession({ hostId: id, tool: 'browser' }) },
    { label: tx('sessionHistory'), icon: 'history', run: () => navigate({ kind: 'history', hostId: id }) },
    { label: tx('browseFiles'), icon: 'folder', run: () => navigate({ kind: 'files', hostId: id }) },
    { label: tx('openTerminal'), icon: 'terminal', run: () => openTerminal(id) },
    { label: tx('usageStats'), icon: 'chart', run: () => navigate({ kind: 'stats', hostId: id }) },
    { label: tx('portForwarding'), icon: 'external', run: () => navigate({ kind: 'ports', hostId: id }) },
    { label: tx('memory'), icon: 'book', run: () => navigate({ kind: 'memory', hostId: id }) },
    { label: tx('manageWorktreeSpace'), icon: 'git-worktree', run: () => openWorktreeSpaceModal(id) },
    ...(sort === 'custom'
      ? [
          '-' as const,
          {
            label: tx('resetAllOrder'),
            icon: 'undo',
            disabled: !hasCustomOrder,
            run: () => {
              void updateSidebarOrder(id, { scope: 'all', reset: true }).then((ok) => {
                if (ok) toast(tx('orderResetDone'));
              });
            },
          },
        ]
      : []),
    '-',
    { label: tx('hostSettings'), icon: 'settings', run: () => openSettings({ section: 'sessions', hostId: id }) },
    ...(h.config.kind !== 'local'
      ? [{ label: tx('disconnect'), icon: 'power', run: () => hubCall('hosts.disconnect', { id }).catch(errorToast) }]
      : []),
  ];
}
