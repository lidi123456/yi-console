import { useEffect, useMemo, useRef, useState, type DragEvent } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, trErr, useLang } from '../i18n';
import { hubCall, rpc } from '../transport';
import {
  errorToast,
  getState,
  hasLoadedSessions,
  hasLoadedSidebarOrder,
  isSettingsView,
  leaveSettings,
  navigate,
  openCliImportModal,
  openNewSession,
  openSettings,
  setState,
  stripSessionJump,
  toast,
  updateSidebarOrder,
  useStore,
  type HostEntry,
  type View,
} from '../store';
import { useNotesState } from '../notes';
import { useBots } from '../bots';
import {
  HighlightText,
  buildCrossHostMessageMatches,
  buildHostMessageMatches,
  useSessionContentSearch,
} from '../sessionContentSearch';
import { isHostSession, isSideChatSession, normDirPath, resolveSessionBadge, sessionProjectDir, type SessionInfo, type SessionSearchHit } from '../types';
import { basename, clock, fuzzyScore, isMobile, lsGet, lsSet } from '../util';
import { openMenu, type MenuItem } from './Overlay';
import { writeClipboard } from '../clipboard';
import { isLocalBrowserHost, resolveBrowserEngine } from '../browserEngine';
import { openBrowserProfileModal } from './BrowserProfileModal';
import { openWorktreeSpaceModal } from './WorktreeSpaceModal';
import { NATIVE_WEB } from './NativeWeb';
import { openDirBatchDelete, openTerminal, renameSession, sessionMenu, sideSessionMenu } from './SessionActions';
import { dirWorkspaceSessions, isFoldedOldSession, selectDeletable, type BatchDeleteRule } from '../sessionBatchDelete';
import { SidebarBatchPane } from './SidebarBatchPane';
import { sideChatTitle } from '../sideChat';
import { Icon, StatusSpinner, ToolBadge } from './Icon';
import { MOD } from './Palette';
import { botDot, botMenu, BotsDrawerPane, needsYouCount } from './BotsSection';
import { BotAvatar } from './BotAvatar';
import { SettingsSidebarPane } from './settings/SettingsSidebar';
import { countAttentionSessions, sideActiveStatus, unseenTurn, useSeenVersion } from '../overview';
import {
  collectAccountStats,
  consumeHomeInboxTriage,
  exitHomeInboxTriage,
  markHomeInboxTriage,
  openQuickAccounts,
  openQuickUsageStats,
  openQuotaDialog,
  useHomeTriage,
} from '../homeQuick';
import {
  GROUP_SUMMARY_PRIO,
  isSessionUnread,
  isTerminalLiveSession,
  pickGroupSummary,
  resolveMainStatus,
  sessionStatusClass,
  type GroupSummaryKind,
  type SidebarSideKind,
} from '../sidebarStatus';
import {
  buildHostMonograms,
  buildInboxBuckets,
  hostMonogram,
  hostToneIndex,
  matchesHostStatusFilter,
  pickHostDefaultSession,
  resolveHostRailIndicator,
  summarizeHostForRail,
  type HostStatusFilter,
  type InboxBotCandidate,
  type InboxItem,
  type RailScope,
} from '../sidebarRail';
import {
  EMPTY_SIDEBAR_ORDER,
  buildDirectoryVisualItems,
  buildFullDirOrderKeys,
  buildOrderedDirGroups,
  buildRecentDirGroups,
  buildRecentOrderSnapshot,
  compareRecentDesc,
  hasCustomDirOrder,
  isSidebarOrderEmpty,
  moveDirectorySubsetByStep,
  moveDirectoryVisualItemByStep,
  moveIdByStep,
  reorderDirectorySubset,
  reorderDirectoryVisualItems,
  reorderFlatIds,
  reorderSubsequenceSlots,
  sortSessionsByOrder,
} from '../sidebarOrder';

export { sessionStatusClass };

const tx = getT('sidebar');
const th = getT('home');

const SIDE_DEFAULT = 248;
const SIDE_MIN = 228;
const SIDE_MAX = 480;
const clampSide = (w: number) => Math.round(Math.max(SIDE_MIN, Math.min(SIDE_MAX, Number(w) || SIDE_DEFAULT)));

function hostStatusLabel(s?: string) {
  switch (s) {
    case 'connected':
      return tx('connected');
    case 'connecting':
      return tx('connecting');
    case 'error':
      return tx('connectionFailed');
    default:
      return tx('disconnected');
  }
}

function hostMetaSubtitle(h: HostEntry): string {
  const st = h.status.status;
  if (st !== 'connected') return hostStatusLabel(st);
  if (h.config.kind === 'local') {
    return h.status.hello ? `${h.status.hello.os}/${h.status.hello.arch}` : tx('connected');
  }
  if (h.config.kind === 'ssh' && h.config.ssh?.host) {
    const user = h.config.ssh.user ? `${h.config.ssh.user}@` : '';
    return `ssh · ${user}${h.config.ssh.host}`;
  }
  if (h.config.kind === 'relay' || h.config.kind === 'proxy') {
    return h.status.hello ? `relay · ${h.status.hello.os}` : 'relay';
  }
  return hostStatusLabel(st);
}

function statusText(cls: string) {
  switch (cls) {
    case 'attn':
      return tx('waitingForApproval');
    case 'busy':
      return tx('running');
    case 'err':
      return tx('error');
    case 'off':
      return tx('exited');
    default:
      return tx('activeWaitingForInput');
  }
}

function pin(hostId: string, s: SessionInfo) {
  rpc(hostId, 'session.pin', { sessionId: s.id, pinned: !s.pinned }).catch(errorToast);
}

/** Time on the right of the sidebar: just now / 5 min / 3 h / yesterday / 4 days / 10/12 */
function shortAgo(ms: number): string {
  if (!ms) return '';
  const d = (Date.now() - ms) / 1000;
  if (d < 60) return tx('now');
  if (d < 3600) return tx('shortMinutes', { n: Math.floor(d / 60) });
  if (d < 86400) return tx('shortHours', { n: Math.floor(d / 3600) });
  if (d < 2 * 86400) return tx('yesterday');
  if (d < 7 * 86400) return tx('shortDays', { n: Math.floor(d / 86400) });
  const t = new Date(ms);
  return `${t.getMonth() + 1}/${t.getDate()}`;
}

interface SideSummary {
  cls: SidebarSideKind | null;
  pending: number;
  waitAt?: number;
  active: { s: SessionInfo; kind: SidebarSideKind }[];
}

function sideKindOf(hostId: string, s: SessionInfo, now: number): SidebarSideKind | null {
  const active = sideActiveStatus(s, now);
  if (active) return active;
  if (isSessionUnread(s, { unseen: unseenTurn(hostId, s), active: false })) return 'unread';
  return null;
}

function summarizeActiveSides(hostId: string, sides: readonly SessionInfo[] | undefined, now: number): SideSummary {
  if (!sides?.length) return { cls: null, pending: 0, active: [] };
  const active: { s: SessionInfo; kind: SidebarSideKind }[] = [];
  let pending = 0;
  let waitAt: number | undefined;
  for (const s of sides) {
    const kind = sideKindOf(hostId, s, now);
    if (!kind) continue;
    active.push({ s, kind });
    pending += s.pendingPermissions;
    if (s.autoResume && (waitAt === undefined || s.autoResume.at < waitAt)) waitAt = s.autoResume.at;
  }
  if (!active.length) return { cls: null, pending: 0, active: [] };
  active.sort((a, b) => GROUP_SUMMARY_PRIO[a.kind] - GROUP_SUMMARY_PRIO[b.kind] || b.s.updatedAt - a.s.updatedAt);
  return { cls: active[0].kind, pending, waitAt, active };
}

function sideStatusLabel(s: SessionInfo, kind: SidebarSideKind): string {
  switch (kind) {
    case 'attn':
      return s.pendingPermissions > 0 || s.status === 'waiting-permission'
        ? tx('waitingForApproval')
        : s.restartInterrupted
          ? tx('sideChatRestartInterrupted')
          : s.autoResumePaused
            ? tx('sideChatAutoResumePaused')
            : tx('waitingForApproval');
    case 'busy':
      return tx('running');
    case 'err':
      return tx('error');
    case 'wait':
      return tx('sideChatWaitingLimit', { v: clock(s.autoResume!.at) });
    case 'unread':
      return tx('completedUnread');
  }
}

function groupSummaryTitle(kind: GroupSummaryKind): string {
  switch (kind) {
    case 'attn':
      return tx('sessionWaitingForApproval');
    case 'busy':
      return tx('sessionRunning');
    case 'err':
      return tx('sessionError');
    case 'wait':
      return tx('sessionWaitingLimit');
    case 'unread':
      return tx('sessionUnread');
  }
}

function GroupSummaryMark({ kind }: { kind: GroupSummaryKind }) {
  if (kind === 'busy') {
    return <StatusSpinner size={11} title={groupSummaryTitle(kind)} />;
  }
  if (kind === 'wait') {
    return (
      <span className="row-wait" title={groupSummaryTitle(kind)}>
        <Icon name="clock" size={11} />
      </span>
    );
  }
  return <span className={`sdot sdot-${kind}`} title={groupSummaryTitle(kind)} />;
}

const SIDEBAR_DRAG_MIME = 'application/x-yi-sidebar-order';

type SidebarDrag =
  | { kind: 'pinned'; id: string }
  | { kind: 'browsers'; id: string }
  | { kind: 'dir'; dirKey: string }
  | { kind: 'dir-item'; dirKey: string; key: string }
  | { kind: 'wt-member'; dirKey: string; wtKey: string; id: string }
  | { kind: 'old-item'; dirKey: string; id: string }
  | { kind: 'flat-recent'; id: string }
  | { kind: 'flat-old'; id: string };

interface SidebarDropTarget {
  scopeKey: string;
  targetKey: string;
  position: 'before' | 'after';
}

interface RowDragBind {
  draggable?: boolean;
  dragging?: boolean;
  dropPos?: 'before' | 'after' | null;
  onDragStart?: (e: DragEvent<HTMLDivElement>) => void;
  onDragOver?: (e: DragEvent<HTMLDivElement>) => void;
  onDragLeave?: (e: DragEvent<HTMLDivElement>) => void;
  onDrop?: (e: DragEvent<HTMLDivElement>) => void;
  onDragEnd?: () => void;
  shouldSuppressClick?: () => boolean;
}

function isTouchReorderUi(): boolean {
  if (typeof window === 'undefined') return false;
  return window.matchMedia('(pointer: coarse)').matches || isMobile();
}

function buildTouchReorderItems(
  index: number,
  total: number,
  onMove: (dir: 'up' | 'down' | 'top') => void,
): MenuItem[] {
  if (!isTouchReorderUi() || total <= 1 || index < 0) return [];
  const items: MenuItem[] = [];
  if (index > 0) {
    items.push({ label: tx('moveToTop'), icon: 'arrowUp', run: () => onMove('top') });
    items.push({ label: tx('moveUp'), icon: 'up', run: () => onMove('up') });
  }
  if (index < total - 1) {
    items.push({ label: tx('moveDown'), icon: 'down', run: () => onMove('down') });
  }
  return items;
}

function SessionRow({
  hostId,
  s,
  active,
  showDir,
  hideWorktreeSub,
  sides,
  now,
  drag,
  reorderItems,
  onSelectMultiple,
  highlightQuery,
}: {
  hostId: string;
  s: SessionInfo;
  active: boolean;
  showDir?: boolean;
  hideWorktreeSub?: boolean;
  sides?: SessionInfo[];
  now: number;
  drag?: RowDragBind;
  reorderItems?: MenuItem[];
  onSelectMultiple?: () => void;
  highlightQuery?: string;
}) {
  const cls = sessionStatusClass(s);
  const hostKind = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.config.kind);
  const hostAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const badge = resolveSessionBadge(s, hostAgents, acpAgents);
  const browserEngine =
    s.tool === 'browser' && s.browser
      ? resolveBrowserEngine(
          NATIVE_WEB,
          isLocalBrowserHost(hostKind ? { config: { kind: hostKind } } : undefined, hostId),
          s.browser.engine,
        )
      : null;
  const wt = s.worktree;
  const showWtLine = !!wt && !hideWorktreeSub;
  const wtBranch = wt ? wt.branch.replace(/^yi\//, '') : '';
  const termLive = isTerminalLiveSession(s);
  const main = resolveMainStatus(s, { unseen: unseenTurn(hostId, s), active });
  const unread = main.kind === 'unread';
  const side = summarizeActiveSides(hostId, sides, now);

  const mainStatus =
    main.kind === 'attn-count' ? (
      <span className="pill pill-attn">{main.count}</span>
    ) : main.kind === 'busy' ? (
      <StatusSpinner size={13} />
    ) : main.kind === 'attn' || main.kind === 'err' || main.kind === 'unread' ? (
      <span className={`sdot sdot-${main.kind}`} />
    ) : main.kind === 'wait' ? (
      <span className="row-time row-wait">
        <Icon name="clock" size={11} />
        {clock(main.at)}
      </span>
    ) : main.kind === 'paused' ? (
      <span className="row-time row-wait row-paused">
        <Icon name="pause" size={11} />
        {tx('autoResumePausedShort')}
      </span>
    ) : null;

  const sideStatus =
    side.pending > 0 ? (
      <span className="pill pill-attn pill-side">{side.pending}</span>
    ) : side.cls === 'busy' ? (
      <span className="side-spin-halo">
        <StatusSpinner size={11} />
      </span>
    ) : side.cls === 'attn' || side.cls === 'err' || side.cls === 'unread' ? (
      <span className={`sdot sdot-${side.cls} sdot-side`} />
    ) : side.cls === 'wait' && side.waitAt ? (
      <span className="row-time row-wait row-wait-side">
        <Icon name="clock" size={11} />
        {clock(side.waitAt)}
      </span>
    ) : null;

  const sideTip = side.active
    .map(({ s: sc, kind }) =>
      sc.review
        ? tx('reviewSideTooltipLine', { title: sideChatTitle(sc), status: sideStatusLabel(sc, kind) })
        : tx('sideChatTooltipLine', { title: sideChatTitle(sc), status: sideStatusLabel(sc, kind) }),
    )
    .join('\n');

  const mainLine = (
    <>
      <span className="row-badge">
        <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
        {s.mode === 'terminal' && s.tool !== 'shell' && (
          <span className={`row-badge-term ${termLive ? 'is-live' : ''}`}>
            <Icon name="terminal" size={9} />
          </span>
        )}
        {s.tool === 'shell' && termLive && <span className="row-badge-live" aria-hidden="true" />}
      </span>
      <span className="session-title">
        {s.tool === 'browser' && s.browser && (
          <span className={`bs-dot bs-bg-${s.browser.color || 'blue'}`} aria-hidden="true" />
        )}
        {highlightQuery ? <HighlightText text={s.title || tx('newSession')} query={highlightQuery} /> : s.title || tx('newSession')}
        {showDir && (
          <span className="row-dir">
            {' '}
            · {s.tool === 'browser' ? s.browser?.profileName || '' : basename(sessionProjectDir(s))}
          </span>
        )}
      </span>
      <span className="row-end">
        {(s.activeScheduleCount ?? 0) > 0 && (
          <span
            className="row-sched"
            title={tx('activeSchedulesTooltip', { count: s.activeScheduleCount! })}
            aria-label={tx('activeSchedulesTooltip', { count: s.activeScheduleCount! })}
          >
            <Icon name="clock" size={11} />
          </span>
        )}
        {(s.queued?.length ?? 0) > 0 && (
          <span className="row-queued" title={tx('queuedMessages')}>
            +{s.queued!.length}
          </span>
        )}
        {mainStatus}
        {sideStatus}
        {!mainStatus && !sideStatus && <span className="row-time">{shortAgo(s.updatedAt)}</span>}
      </span>
    </>
  );

  const mainStateLabel =
    s.tool === 'files'
      ? tx('files')
      : s.restartInterrupted
        ? tx('interruptedByRestart')
        : s.autoResume
          ? tx('usageLimitReachedContinuesAt', { v: clock(s.autoResume.at) })
          : s.autoResumePaused
            ? tx('autoResumePausedTooltip')
            : unread
              ? tx('completedUnread')
              : termLive
                ? tx('terminalActive')
                : statusText(cls);

  const rowTitle =
    s.tool === 'browser' && s.browser
      ? `${s.title || tx('newSession')}\n${s.browser.profileName} · ${browserEngine === 'cdp' ? 'Chrome (CDP)' : tx('nativeWebviewEngine')}${s.browser.tabs?.length ? ` · ${tx('tabsCount', { count: s.browser.tabs.length })}` : ''}${sideTip ? `\n${sideTip}` : ''}`
      : `${s.title || tx('newSession')}\n${s.cwd}\n${mainStateLabel}${(s.activeScheduleCount ?? 0) > 0 ? `\n${tx('activeSchedulesTooltip', { count: s.activeScheduleCount! })}` : ''}${s.mode === 'terminal' ? tx('terminalMode') : ''}${s.mode === 'terminal' && cls !== 'off' && cls !== 'err' ? tx('notStoppedAutomaticallyStopThe') : ''}${sideTip ? `\n${sideTip}` : ''}`;

  const menuOpts =
    reorderItems?.length || onSelectMultiple
      ? {
          ...(reorderItems?.length ? { reorderItems } : {}),
          ...(onSelectMultiple ? { onSelectMultiple } : {}),
        }
      : undefined;
  const wrapClass = [
    'session-row-wrap',
    active ? 'active' : '',
    showWtLine ? 'has-wt' : '',
    drag?.dragging ? 'is-dragging' : '',
    drag?.dropPos === 'before' ? 'is-drop-before' : '',
    drag?.dropPos === 'after' ? 'is-drop-after' : '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <div
      className={wrapClass}
      onDragOver={drag?.onDragOver}
      onDragLeave={drag?.onDragLeave}
      onDrop={drag?.onDrop}
    >
      <div
        role="button"
        tabIndex={0}
        className={`session-row s-${cls} ${active ? 'active' : ''} ${unread ? 'is-unread' : ''} ${showWtLine ? 'row-wt' : ''}`}
        draggable={drag?.draggable || undefined}
        onDragStart={drag?.onDragStart}
        onDragEnd={drag?.onDragEnd}
        onClick={() => {
          if (drag?.shouldSuppressClick?.()) return;
          navigate({ kind: 'session', hostId, sessionId: s.id });
        }}
        onContextMenu={(e) => openMenu(e, sessionMenu(hostId, s, menuOpts))}
        onKeyDown={(e) => {
          if (e.key === 'F2') {
            e.preventDefault();
            renameSession(hostId, s);
          } else if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            navigate({ kind: 'session', hostId, sessionId: s.id });
          }
        }}
        title={rowTitle}
      >
        {showWtLine && wt ? (
          <>
            <span className="row-main">{mainLine}</span>
            <span className="row-wt-line">
              <span
                className={`row-wt-sub ${wt.temporaryBranch ? 'is-temp' : ''}`}
                title={`${wt.branch}${wt.temporaryBranch ? ` (${tx('worktreePendingRename')})` : ''} · ${s.cwd}`}
              >
                <Icon name="git-branch" size={10} />
                <span>{wtBranch}</span>
              </span>
            </span>
          </>
        ) : (
          mainLine
        )}
      </div>
      <div className="row-actions">
        <button
          className={`row-act ${s.pinned ? 'on' : ''}`}
          draggable={false}
          title={s.pinned ? tx('unpin') : tx('pin')}
          onClick={() => pin(hostId, s)}
        >
          <Icon name="pin" size={13} />
        </button>
        <button
          className="row-act"
          draggable={false}
          title={tx('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, sessionMenu(hostId, s, menuOpts));
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
    </div>
  );
}

/** Plan B lower-section row for a session matched via user-message content inside a single host drawer. */
function MessageMatchSessionRow({
  hostId,
  s,
  hit,
  query,
  active,
  sides,
  now,
  onSelectMultiple,
}: {
  hostId: string;
  s: SessionInfo;
  hit: SessionSearchHit;
  query: string;
  active: boolean;
  sides?: SessionInfo[];
  now: number;
  onSelectMultiple?: () => void;
}) {
  const cls = sessionStatusClass(s);
  const hostAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const badge = resolveSessionBadge(s, hostAgents, acpAgents);
  const termLive = isTerminalLiveSession(s);
  const main = resolveMainStatus(s, { unseen: unseenTurn(hostId, s), active });
  const unread = main.kind === 'unread';
  const side = summarizeActiveSides(hostId, sides, now);
  const dirLabel = s.tool === 'browser' ? s.browser?.profileName || '' : basename(sessionProjectDir(s));
  const extraMatches = hit.matchCount > 1 ? hit.matchCount - 1 : 0;

  const mainStatus =
    main.kind === 'attn-count' ? (
      <span className="pill pill-attn">{main.count}</span>
    ) : main.kind === 'busy' ? (
      <StatusSpinner size={13} />
    ) : main.kind === 'attn' || main.kind === 'err' || main.kind === 'unread' ? (
      <span className={`sdot sdot-${main.kind}`} />
    ) : main.kind === 'wait' ? (
      <span className="row-time row-wait">
        <Icon name="clock" size={11} />
        {clock(main.at)}
      </span>
    ) : main.kind === 'paused' ? (
      <span className="row-time row-wait row-paused">
        <Icon name="pause" size={11} />
        {tx('autoResumePausedShort')}
      </span>
    ) : null;

  const sideStatus =
    side.pending > 0 ? (
      <span className="pill pill-attn pill-side">{side.pending}</span>
    ) : side.cls === 'busy' ? (
      <span className="side-spin-halo">
        <StatusSpinner size={11} />
      </span>
    ) : side.cls === 'attn' || side.cls === 'err' || side.cls === 'unread' ? (
      <span className={`sdot sdot-${side.cls} sdot-side`} />
    ) : side.cls === 'wait' && side.waitAt ? (
      <span className="row-time row-wait row-wait-side">
        <Icon name="clock" size={11} />
        {clock(side.waitAt)}
      </span>
    ) : null;

  const menuOpts = onSelectMultiple ? { onSelectMultiple } : undefined;
  const openTarget = () => navigate({ kind: 'session', hostId, sessionId: s.id, seq: hit.seq });

  return (
    <div className={`session-row-wrap has-match ${active ? 'active' : ''}`}>
      <div
        role="button"
        tabIndex={0}
        className={`session-row s-${cls} row-match ${active ? 'active' : ''} ${unread ? 'is-unread' : ''}`}
        onClick={openTarget}
        onContextMenu={(e) => openMenu(e, sessionMenu(hostId, s, menuOpts))}
        onKeyDown={(e) => {
          if (e.key === 'F2') {
            e.preventDefault();
            renameSession(hostId, s);
          } else if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            openTarget();
          }
        }}
        title={`${s.title || tx('newSession')}\n${s.cwd}\n${hit.snippet}`}
      >
        <span className="row-main">
          <span className="row-badge">
            <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
            {s.mode === 'terminal' && s.tool !== 'shell' && (
              <span className={`row-badge-term ${termLive ? 'is-live' : ''}`}>
                <Icon name="terminal" size={9} />
              </span>
            )}
            {s.tool === 'shell' && termLive && <span className="row-badge-live" aria-hidden="true" />}
          </span>
          <span className="session-title">
            {s.title || tx('newSession')}
            {dirLabel && <span className="row-dir"> · {dirLabel}</span>}
          </span>
          <span className="row-end">
            {mainStatus}
            {sideStatus}
            {!mainStatus && !sideStatus && <span className="row-time">{shortAgo(hit.ts || s.updatedAt)}</span>}
          </span>
        </span>
        <span className="row-match-line">
          <span className="row-match-icon" aria-hidden="true">↳</span>
          <span className="row-match-text">
            <HighlightText text={hit.snippet} query={query} />
          </span>
          {extraMatches > 0 && (
            <span className="row-match-cnt" title={tx('matchCountTooltip', { count: hit.matchCount })}>
              +{extraMatches}
            </span>
          )}
        </span>
      </div>
      <div className="row-actions">
        <button
          className={`row-act ${s.pinned ? 'on' : ''}`}
          draggable={false}
          title={s.pinned ? tx('unpin') : tx('pin')}
          onClick={() => pin(hostId, s)}
        >
          <Icon name="pin" size={13} />
        </button>
        <button
          className="row-act"
          draggable={false}
          title={tx('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, sessionMenu(hostId, s, menuOpts));
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
    </div>
  );
}

/** Sidebar preferences (this device only): grouping layout, sort mode, and idle-session fold window */
export type SideLayout = 'project' | 'time';
export type SideSort = 'recent' | 'custom';
export type SidePrefs = { layout: SideLayout; sort: SideSort; staleDays: number };
export const STALE_OPTIONS = [1, 3, 7, 14, 30, 0];
const SIDE_EVENT = 'yi-console:side-prefs';

export function sidePrefs(): SidePrefs {
  const p = lsGet<Partial<SidePrefs>>('side-prefs', {});
  return {
    layout: p.layout === 'time' ? 'time' : 'project',
    sort: p.sort === 'custom' ? 'custom' : 'recent',
    staleDays: STALE_OPTIONS.includes(p.staleDays as number) ? (p.staleDays as number) : 3,
  };
}

export function setSidePrefs(patch: Partial<SidePrefs>) {
  lsSet('side-prefs', { ...sidePrefs(), ...patch });
  window.dispatchEvent(new Event(SIDE_EVENT));
}

/**
 * Switch sidebar sort mode (`recent` vs `custom`). When entering `custom` on a connected host whose
 * sessions and order have finished syncing and whose order has never been initialized (`rev === 0`
 * and empty), freeze its current recent-activity visual order as the initial snapshot so switching
 * never causes a sudden list jump. Explicit resets bump `rev >= 1`, so they are never overwritten.
 * When `targetHostId` is provided (from a host drawer menu), only that host is considered.
 */
export function setSideSort(sort: SideSort, targetHostId?: string) {
  if (sidePrefs().sort === sort) return;
  setSidePrefs({ sort });
  if (sort !== 'custom') return;
  const st = getState();
  for (const h of st.hosts) {
    if (h.status.status !== 'connected') continue;
    const hid = h.config.id;
    if (targetHostId && hid !== targetHostId) continue;
    if (!hasLoadedSidebarOrder(hid) || !hasLoadedSessions(hid)) continue;
    const curOrder = st.sidebarOrder[hid];
    if ((curOrder?.rev ?? 0) !== 0 || !isSidebarOrderEmpty(curOrder)) continue;
    const snap = buildRecentOrderSnapshot(st.sessions[hid] ?? []);
    if (!isSidebarOrderEmpty(snap)) {
      void updateSidebarOrder(hid, { scope: 'all', order: snap });
    }
  }
}

export function useSidePrefs() {
  const [v, setV] = useState(sidePrefs);
  useEffect(() => {
    const f = () => setV(sidePrefs());
    window.addEventListener(SIDE_EVENT, f);
    return () => window.removeEventListener(SIDE_EVENT, f);
  }, []);
  return v;
}

function useSlowClock() {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 600_000);
    return () => clearInterval(t);
  }, []);
  return now;
}

function dirMenu(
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

function hostMenu(h: HostEntry, connect: () => void, sort: SideSort = sidePrefs().sort): (MenuItem | '-')[] {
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

function OldList({
  k,
  old,
  open,
  onToggle,
  showDir,
  hostId,
  isActive,
  sideByParent,
  now,
  makeRowDrag,
  makeRowReorderItems,
  onSelectMultipleFor,
  highlightQuery,
}: {
  k: string;
  old: SessionInfo[];
  open: boolean;
  onToggle: (k: string) => void;
  showDir?: boolean;
  hostId: string;
  isActive: (s: SessionInfo) => boolean;
  sideByParent: Map<string, SessionInfo[]>;
  now: number;
  makeRowDrag?: (s: SessionInfo) => RowDragBind | undefined;
  makeRowReorderItems?: (s: SessionInfo, idx: number) => MenuItem[] | undefined;
  onSelectMultipleFor?: (s: SessionInfo) => (() => void) | undefined;
  highlightQuery?: string;
}) {
  if (old.length === 0) return null;
  const rows = open ? old : old.filter(isActive);
  return (
    <>
      {rows.map((s, idx) => (
        <SessionRow
          key={s.id}
          hostId={hostId}
          s={s}
          active={isActive(s)}
          showDir={showDir}
          sides={sideByParent.get(s.id)}
          now={now}
          drag={open ? makeRowDrag?.(s) : undefined}
          reorderItems={open ? makeRowReorderItems?.(s, idx) : undefined}
          onSelectMultiple={onSelectMultipleFor?.(s)}
          highlightQuery={highlightQuery}
        />
      ))}
      <button
        className="old-toggle"
        title={open ? tx('hideSessionsIdleForA') : tx('moreSessionsIdleForA', { length: old.length })}
        onClick={() => onToggle(k)}
      >
        <span className={`old-toggle-icon ${open ? 'up' : ''}`}>
          <Icon name="chevron" size={12} />
        </span>
        {open ? tx('showLess') : tx('showMore', { length: old.length })}
      </button>
    </>
  );
}

const listed = isHostSession;

function SearchMessagesRow({ q, active, onClick }: { q: string; active: boolean; onClick: () => void }) {
  if (!q) return null;
  return (
    <button className={`nav-item search-msgs ${active ? 'active' : ''}`} onClick={onClick}>
      <Icon name="search" size={14} />
      <span className="truncate">{tx('searchMessagesFor', { v: q })}</span>
      <span className="kbd-hint">Enter</span>
    </button>
  );
}

/** Single-host contextual drawer pane: scope header, search, 3-way status filter, and session tree. */
function HostScopePane({
  h,
  filter,
  onFilterChange,
  onSearchMessages,
  statusTab,
  onStatusTabChange,
}: {
  h: HostEntry;
  filter: string;
  onFilterChange: (v: string) => void;
  onSearchMessages: () => void;
  statusTab: HostStatusFilter;
  onStatusTabChange: (t: HostStatusFilter) => void;
}) {
  const id = h.config.id;
  const sessions = useStore((s) => s.sessions[id]);
  const sidebarOrder = useStore((s) => s.sidebarOrder[id]) ?? EMPTY_SIDEBAR_ORDER;
  const view = useStore((s) => s.view);
  const seenV = useSeenVersion();
  const [showOld, setShowOld] = useState<string[]>([]);
  const toggleOld = (k: string) => setShowOld((v) => (v.includes(k) ? v.filter((x) => x !== k) : [...v, k]));
  const { layout, sort, staleDays } = useSidePrefs();
  const isCustomSort = sort === 'custom';
  const now = useSlowClock();
  const [folded, setFolded] = useState<string[]>(() => lsGet(`fold-dirs-${id}`, []));
  const [foldedWt, setFoldedWt] = useState<string[]>(() => lsGet(`fold-wt-${id}`, []));
  const [foldWeb, setFoldWeb] = useState<boolean>(() => lsGet(`fold-web-${id}`, false));
  const [batchCwd, setBatchCwd] = useState<string | null>(null);
  const [batchSelected, setBatchSelected] = useState<Set<string>>(() => new Set());
  const [batchPreset, setBatchPreset] = useState<BatchDeleteRule | 'none' | ''>('');

  const exitBatch = () => {
    setBatchCwd(null);
    setBatchSelected(new Set());
    setBatchPreset('');
  };

  useBack(!!batchCwd, exitBatch);

  // Direct drag-and-drop state (no grip handle; strict per-scope isolation; click-vs-drag guard)
  const dragRef = useRef<SidebarDrag | null>(null);
  const suppressClickUntilRef = useRef(0);
  const [dragging, setDragging] = useState<SidebarDrag | null>(null);
  const [dropTarget, setDropTarget] = useState<SidebarDropTarget | null>(null);

  const clearDrag = () => {
    if (dragRef.current) suppressClickUntilRef.current = Date.now() + 180;
    dragRef.current = null;
    setDragging(null);
    setDropTarget(null);
  };

  const shouldSuppressClick = () => Date.now() < suppressClickUntilRef.current;

  useEffect(() => {
    setFolded(lsGet(`fold-dirs-${id}`, []));
    setFoldedWt(lsGet(`fold-wt-${id}`, []));
    setFoldWeb(lsGet(`fold-web-${id}`, false));
    setShowOld([]);
    dragRef.current = null;
    setDragging(null);
    setDropTarget(null);
    exitBatch();
  }, [id]);

  useEffect(() => {
    if (!batchCwd) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.key !== 'Escape' || e.isComposing || e.keyCode === 229) return;
      if (document.querySelector('.modal-bg, .dlg-bg, .ctx-menu, .palette-scrim, .qo-scrim, .lightbox')) return;
      const el = (e.target instanceof HTMLElement ? e.target : document.activeElement) as HTMLElement | null;
      if (el) {
        if (el.closest('.xterm, .cm-editor, textarea, [contenteditable="true"]')) return;
        const input = el.closest('input');
        if (input && input.type !== 'checkbox' && input.type !== 'radio' && input.type !== 'button') return;
      }
      e.preventDefault();
      exitBatch();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [batchCwd]);

  useEffect(() => {
    if (!batchCwd) return;
    const dirList = dirWorkspaceSessions(sessions ?? [], batchCwd);
    if (dirList.length === 0) {
      exitBatch();
      return;
    }
    const valid = new Set(dirList.map((s) => s.id));
    setBatchSelected((prev) => {
      let changed = false;
      for (const sid of prev) {
        if (!valid.has(sid)) {
          changed = true;
          break;
        }
      }
      if (!changed) return prev;
      const next = new Set<string>();
      for (const sid of prev) if (valid.has(sid)) next.add(sid);
      return next;
    });
  }, [batchCwd, sessions]);

  useEffect(() => {
    dragRef.current = null;
    setDragging(null);
    setDropTarget(null);
  }, [layout, sort]);

  const toggleWtFold = (k: string) => {
    const next = foldedWt.includes(k) ? foldedWt.filter((x) => x !== k) : [...foldedWt, k];
    lsSet(`fold-wt-${id}`, next);
    setFoldedWt(next);
  };
  const toggleFoldWeb = () => {
    const next = !foldWeb;
    lsSet(`fold-web-${id}`, next);
    setFoldWeb(next);
  };
  const isDirFolded = (dirKey: string, cwd: string) => folded.includes(dirKey) || folded.includes(cwd);
  const fold = (dirKey: string, cwd: string) => {
    const currently = isDirFolded(dirKey, cwd);
    const next = currently
      ? folded.filter((x) => x !== dirKey && x !== cwd)
      : [...folded, dirKey];
    lsSet(`fold-dirs-${id}`, next);
    setFolded(next);
  };
  const setAllFolded = (next: string[]) => {
    lsSet(`fold-dirs-${id}`, next);
    setFolded(next);
  };
  const connected = h.status.status === 'connected';
  const enterBatch = (cwd: string, initialIds: readonly string[] = []) => {
    if (!connected) return;
    setBatchCwd(cwd);
    setBatchSelected(new Set(initialIds));
    setBatchPreset('');
  };
  const selectMultipleFor = (s: SessionInfo): (() => void) | undefined => {
    if (!connected || s.tool === 'browser') return undefined;
    return () => enterBatch(sessionProjectDir(s), [s.id]);
  };
  useEffect(() => {
    if (!connected && batchCwd) exitBatch();
  }, [connected, batchCwd]);
  const isActive = (s: SessionInfo) => view.kind === 'session' && view.hostId === id && view.sessionId === s.id;
  const activeSid = view.kind === 'session' && view.hostId === id ? view.sessionId : null;

  const q = filter.trim();
  const { pinned, browsers, fullBrowserIds, groups, fullDirKeys, flat, fullFlatIds, sideByParent, counts, matchedIds } = useMemo(() => {
    const sideByParent = new Map<string, SessionInfo[]>();
    for (const s of sessions ?? []) {
      if (!isSideChatSession(s)) continue;
      let list = sideByParent.get(s.parentId!);
      if (!list) sideByParent.set(s.parentId!, (list = []));
      list.push(s);
    }

    const base = (sessions ?? []).filter(listed);
    let runningCnt = 0;
    let pendingCnt = 0;
    const matched: SessionInfo[] = [];

    for (const s of base) {
      const sideCls = summarizeActiveSides(id, sideByParent.get(s.id), now).cls;
      const unseen = unseenTurn(id, s);
      const act = activeSid === s.id;
      if (matchesHostStatusFilter(s, 'running', { unseen, active: act, sideSummary: sideCls, now })) runningCnt++;
      if (matchesHostStatusFilter(s, 'pending', { unseen, active: act, sideSummary: sideCls, now })) pendingCnt++;

      if (!matchesHostStatusFilter(s, statusTab, { unseen, active: act, sideSummary: sideCls, now })) continue;
      if (
        q &&
        fuzzyScore(
          `${s.title} ${sessionProjectDir(s)} ${s.worktree?.branch ?? ''} ${s.browser?.profileName ?? ''} ${(s.browser?.tabs ?? []).map((t) => `${t.title} ${t.url}`).join(' ')}`,
          q,
        ) < 0
      ) {
        continue;
      }
      matched.push(s);
    }

    // Pinned, browsers, directory groups, and flat list all follow the chosen sort mode (`recent` vs `custom`).
    const pinnedRaw = matched.filter((s) => s.pinned);
    const pinned = isCustomSort
      ? sortSessionsByOrder(pinnedRaw, sidebarOrder.pinned)
      : [...pinnedRaw].sort(compareRecentDesc);
    const rest = matched.filter((s) => !s.pinned);
    const browsersRaw = rest.filter((s) => s.tool === 'browser');
    const browsers = isCustomSort
      ? sortSessionsByOrder(browsersRaw, sidebarOrder.browsers)
      : [...browsersRaw].sort(compareRecentDesc);
    const fullBrowserIds = sortSessionsByOrder(
      base.filter((s) => s.tool === 'browser'),
      sidebarOrder.browsers,
    ).map((s) => s.id);
    const nonBrowserRest = rest.filter((s) => s.tool !== 'browser');

    const isOld = (s: SessionInfo) =>
      !q &&
      statusTab === 'all' &&
      isFoldedOldSession(s, {
        staleDays,
        now,
        unseen: unseenTurn(id, s),
        hasActiveSide: summarizeActiveSides(id, sideByParent.get(s.id), now).cls !== null,
      });
    const split = (list: SessionInfo[]) => ({ recent: list.filter((s) => !isOld(s)), old: list.filter(isOld) });

    const rawGroups = isCustomSort
      ? buildOrderedDirGroups(base, nonBrowserRest, sidebarOrder)
      : buildRecentDirGroups(nonBrowserRest);
    const orderedGroups = rawGroups.map((g) => {
      const parts = split(g.list);
      return {
        ...g,
        ...parts,
        visualItems: buildDirectoryVisualItems(parts.recent),
      };
    });
    const fullDirKeys = buildFullDirOrderKeys(base, sidebarOrder);
    const flatSorted = isCustomSort
      ? sortSessionsByOrder(rest, sidebarOrder.flat)
      : [...rest].sort(compareRecentDesc);
    const fullFlatIds = sortSessionsByOrder(base, sidebarOrder.flat).map((s) => s.id);
    const matchedIds = new Set(matched.map((s) => s.id));
    return {
      pinned,
      browsers,
      fullBrowserIds,
      groups: orderedGroups,
      fullDirKeys,
      flat: split(flatSorted),
      fullFlatIds,
      sideByParent,
      counts: { all: base.length, running: runningCnt, pending: pendingCnt },
      matchedIds,
    };
    // seenV triggers recompute on read/unread toggles
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id, sessions, sidebarOrder, isCustomSort, q, statusTab, staleDays, now, seenV, activeSid]);

  const hostIdsForSearch = useMemo(() => (connected ? [id] : []), [connected, id]);
  const contentSearch = useSessionContentSearch({
    hostIds: hostIdsForSearch,
    query: q,
    scope: 'host',
    limit: 50,
    enabled: connected && !batchCwd,
  });

  const messageHits = useMemo(() => {
    if (!q) return [];
    return buildHostMessageMatches(contentSearch.hitsByHost[id], sessions, matchedIds, (s) => {
      if (!listed(s)) return false;
      const sideCls = summarizeActiveSides(id, sideByParent.get(s.id), now).cls;
      return matchesHostStatusFilter(s, statusTab, {
        unseen: unseenTurn(id, s),
        active: activeSid === s.id,
        sideSummary: sideCls,
        now,
      });
    });
    // seenV refreshes unread status filter
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [q, contentSearch.hitsByHost, id, sessions, matchedIds, sideByParent, statusTab, activeSid, now, seenV]);

  const hasUpperResults =
    pinned.length > 0 ||
    browsers.length > 0 ||
    groups.length > 0 ||
    flat.recent.length > 0 ||
    flat.old.length > 0;

  const summarizeGroup = (list: SessionInfo[]): GroupSummaryKind | null => {
    let best: GroupSummaryKind | null = null;
    for (const s of list) {
      best = pickGroupSummary(best, sideActiveStatus(s, now));
      if (isSessionUnread(s, { unseen: unseenTurn(id, s), active: isActive(s) })) {
        best = pickGroupSummary(best, 'unread');
      }
      best = pickGroupSummary(best, summarizeActiveSides(id, sideByParent.get(s.id), now).cls);
      if (best === 'attn') return 'attn';
    }
    return best;
  };

  const allFolded = groups.length > 0 && groups.every((g) => isDirFolded(g.dirKey, g.cwd));
  const connect = async () => {
    try {
      await hubCall('hosts.connect', { id });
    } catch (e) {
      errorToast(e);
      navigate({ kind: 'hosts', editId: id });
    }
  };

  const filtering = !!q || statusTab !== 'all';

  const startDrag = (e: DragEvent<HTMLElement>, payload: SidebarDrag, dragImageEl?: HTMLElement | null) => {
    e.stopPropagation();
    dragRef.current = payload;
    setDragging(payload);
    setDropTarget(null);
    e.dataTransfer.effectAllowed = 'move';
    try {
      e.dataTransfer.setData(SIDEBAR_DRAG_MIME, JSON.stringify(payload));
      e.dataTransfer.setData('text/plain', payload.kind === 'dir' ? payload.dirKey : 'key' in payload ? payload.key : payload.id);
    } catch {
      /* ignore restricted dataTransfer */
    }
    if (dragImageEl) {
      try {
        e.dataTransfer.setDragImage(dragImageEl, 16, 16);
      } catch {
        /* ignore drag image fallback */
      }
    }
  };

  const computeDropPos = (e: DragEvent<HTMLElement>): 'before' | 'after' => {
    const r = e.currentTarget.getBoundingClientRect();
    return e.clientY - r.top < r.height / 2 ? 'before' : 'after';
  };

  const updateDropHover = (scopeKey: string, targetKey: string, position: 'before' | 'after') => {
    setDropTarget((cur) =>
      cur && cur.scopeKey === scopeKey && cur.targetKey === targetKey && cur.position === position
        ? cur
        : { scopeKey, targetKey, position },
    );
  };

  const clearDropHover = (scopeKey: string, targetKey: string) => {
    setDropTarget((cur) => (cur && cur.scopeKey === scopeKey && cur.targetKey === targetKey ? null : cur));
  };

  const dropPosFor = (scopeKey: string, targetKey: string): 'before' | 'after' | null =>
    dropTarget && dropTarget.scopeKey === scopeKey && dropTarget.targetKey === targetKey ? dropTarget.position : null;

  const pinnedIds = pinned.map((s) => s.id);
  const browserIds = browsers.map((s) => s.id);
  const visibleDirKeys = groups.map((g) => g.dirKey);

  const commitPinned = (nextIds: string[] | null) => {
    if (nextIds) void updateSidebarOrder(id, { scope: 'pinned', ids: nextIds });
  };
  const commitBrowsers = (nextVisible: string[] | null) => {
    if (!nextVisible) return;
    const merged = reorderSubsequenceSlots(fullBrowserIds, browserIds, nextVisible);
    void updateSidebarOrder(id, { scope: 'browsers', ids: merged });
  };
  const commitDirs = (nextVisible: string[] | null) => {
    if (!nextVisible) return;
    const merged = reorderSubsequenceSlots(fullDirKeys, visibleDirKeys, nextVisible);
    void updateSidebarOrder(id, { scope: 'dirs', ids: merged });
  };
  const commitDirSessions = (dirKey: string, nextFullIds: string[] | null) => {
    if (nextFullIds) void updateSidebarOrder(id, { scope: 'dir', dir: dirKey, ids: nextFullIds });
  };
  const commitFlat = (nextFullIds: string[] | null) => {
    if (nextFullIds) void updateSidebarOrder(id, { scope: 'flat', ids: nextFullIds });
  };

  const makeRowDrag = (
    payload: Exclude<SidebarDrag, { kind: 'dir' }>,
    scopeKey: string,
    targetKey: string,
    matches: (cur: SidebarDrag) => string | null,
    onCommit: (draggedKey: string, pos: 'before' | 'after') => void,
    enabled: boolean,
  ): RowDragBind | undefined => {
    if (!enabled) return undefined;
    const isSelfDragging =
      !!dragging &&
      dragging.kind === payload.kind &&
      matches(dragging) === targetKey;
    return {
      draggable: true,
      dragging: isSelfDragging,
      dropPos: dropPosFor(scopeKey, targetKey),
      shouldSuppressClick,
      onDragStart: (e) => startDrag(e, payload),
      onDragOver: (e) => {
        const cur = dragRef.current;
        if (!cur) return;
        const draggedKey = matches(cur);
        if (!draggedKey) return;
        e.stopPropagation();
        if (draggedKey === targetKey) {
          clearDropHover(scopeKey, targetKey);
          return;
        }
        e.preventDefault();
        e.dataTransfer.dropEffect = 'move';
        updateDropHover(scopeKey, targetKey, computeDropPos(e));
      },
      onDragLeave: (e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
          clearDropHover(scopeKey, targetKey);
        }
      },
      onDrop: (e) => {
        const cur = dragRef.current;
        if (!cur) return;
        const draggedKey = matches(cur);
        if (!draggedKey) return;
        e.stopPropagation();
        e.preventDefault();
        const pos = computeDropPos(e);
        clearDrag();
        if (draggedKey !== targetKey) onCommit(draggedKey, pos);
      },
      onDragEnd: clearDrag,
    };
  };

  const canDragPinned = connected && isCustomSort && !filtering && pinned.length > 1;
  const canDragDirs = connected && isCustomSort && layout === 'project' && !filtering && groups.length > 1;
  const flatRecentIds = flat.recent.map((s) => s.id);
  const flatOldIds = flat.old.map((s) => s.id);
  const canDragFlatRecent = connected && isCustomSort && layout === 'time' && !filtering && flat.recent.length > 1;
  const canDragFlatOld = connected && isCustomSort && layout === 'time' && !filtering && flat.old.length > 1;

  return (
    <>
      <div className={`scope-head ${connected ? '' : 'off'}`} onContextMenu={(e) => openMenu(e, hostMenu(h, connect, sort))}>
        <div className="scope-head-main">
          <div className="scope-title">
            <span className={`dot dot-${h.status.status ?? 'disconnected'}`} />
            <span className="truncate">{h.config.name}</span>
          </div>
          <div className="scope-sub truncate">{hostMetaSubtitle(h)}</div>
        </div>
        <div className="scope-acts">
          {layout === 'project' && !filtering && groups.length > 1 && (
            <button
              type="button"
              className="host-act"
              title={allFolded ? tx('expandAllDirectories') : tx('collapseAllDirectories')}
              onClick={() => setAllFolded(allFolded ? [] : groups.map((g) => g.dirKey))}
            >
              <Icon name={allFolded ? 'unfold-all' : 'fold-all'} size={14} />
            </button>
          )}
          <button
            type="button"
            className={`host-act ${isCustomSort ? 'active' : ''}`}
            title={tx('viewAndSortTooltip', {
              layout: layout === 'project' ? tx('layoutShortDir') : tx('layoutShortFlat'),
              sort: isCustomSort ? tx('sortShortFixed') : tx('sortShortRecent'),
            })}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              const hasCustomOrder = !isSidebarOrderEmpty(sidebarOrder);
              openMenu({ clientX: r.left, clientY: r.bottom + 2 }, [
                {
                  label: tx('layoutByDirectory'),
                  icon: 'folder',
                  active: layout === 'project',
                  hint: layout === 'project' ? '✓' : undefined,
                  run: () => setSidePrefs({ layout: 'project' }),
                },
                {
                  label: tx('layoutFlat'),
                  icon: 'list',
                  active: layout === 'time',
                  hint: layout === 'time' ? '✓' : undefined,
                  run: () => setSidePrefs({ layout: 'time' }),
                },
                '-',
                {
                  label: tx('sortRecent'),
                  icon: 'clock',
                  active: !isCustomSort,
                  hint: !isCustomSort ? '✓' : undefined,
                  run: () => setSideSort('recent'),
                },
                {
                  label: tx('sortFixed'),
                  icon: 'pin',
                  active: isCustomSort,
                  hint: isCustomSort ? '✓' : undefined,
                  run: () => setSideSort('custom', id),
                },
                ...(isCustomSort && connected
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
              ]);
            }}
          >
            <Icon name="compare" size={14} />
          </button>
          {connected ? (
            <button type="button" className="host-act" title={tx('newSession2')} onClick={() => openNewSession({ hostId: id })}>
              <Icon name="plus" size={15} />
            </button>
          ) : (
            <button type="button" className="host-connect" onClick={connect}>
              {tx('connect')}
            </button>
          )}
          <button
            type="button"
            className="host-act"
            title={tx('more')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              openMenu({ clientX: r.left, clientY: r.bottom + 2 }, hostMenu(h, connect, sort));
            }}
          >
            <Icon name="more" size={15} />
          </button>
        </div>
      </div>

      {batchCwd ? (
        <SidebarBatchPane
          hostId={id}
          cwd={batchCwd}
          connected={connected}
          sessions={sessions ?? []}
          staleDays={staleDays}
          now={now}
          activeSessionId={activeSid}
          selectedIds={batchSelected}
          activePreset={batchPreset}
          onSelectionChange={(next, preset) => {
            setBatchSelected(next);
            setBatchPreset(preset);
          }}
          onExit={exitBatch}
        />
      ) : (
        <>
      <div className="side-search">
        <Icon name="search" size={14} />
        <input
          value={filter}
          placeholder={tx('searchSessionsMessages')}
          onChange={(e) => onFilterChange(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === 'Escape') onFilterChange('');
            if (e.key === 'Enter' && filter.trim()) onSearchMessages();
          }}
        />
        {filter ? (
          <>
            {contentSearch.loading && (
              <span className="side-search-spin" aria-hidden="true">
                <StatusSpinner size={12} />
              </span>
            )}
            <button type="button" className="icon-btn" title={tx('clear')} onClick={() => onFilterChange('')}>
              <Icon name="x" size={13} />
            </button>
          </>
        ) : (
          <button
            type="button"
            className="kbd-btn hide-mobile"
            title={tx('commandPaletteJumpToSession')}
            onClick={() => setState({ palette: true })}
          >
            {MOD === '⌘' ? '⌘K' : `${MOD}+K`}
          </button>
        )}
      </div>

      <div className="side-status-seg" role="tablist" aria-label={tx('filterStatusAria')}>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'all'}
          className={statusTab === 'all' ? 'active' : ''}
          onClick={() => onStatusTabChange('all')}
        >
          <span>{tx('statusAll')}</span>
          <span className="seg-cnt">{counts.all}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'running'}
          className={statusTab === 'running' ? 'active' : ''}
          onClick={() => onStatusTabChange('running')}
        >
          <span>{tx('statusRunning')}</span>
          <span className="seg-cnt">{counts.running}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'pending'}
          className={statusTab === 'pending' ? 'active' : ''}
          onClick={() => onStatusTabChange('pending')}
        >
          <span>{tx('statusPending')}</span>
          <span className="seg-cnt">{counts.pending}</span>
        </button>
      </div>

      <SearchMessagesRow q={q} active={view.kind === 'search'} onClick={onSearchMessages} />

      <div className="hosts-scroll">
        <div className="host-body">
          {!connected && h.status.status === 'error' && (
            <div className="host-error" onClick={() => navigate({ kind: 'hosts', editId: id })}>
              {trErr(h.status.error?.replace(/^[A-Z_]+:/, '') ?? '', h.status.errorDetail)}
            </div>
          )}
          {pinned.length > 0 && (
            <div className="project">
              <div className="project-name">{tx('pinned')}</div>
              {pinned.map((s, idx) => (
                <SessionRow
                  key={s.id}
                  hostId={id}
                  s={s}
                  active={isActive(s)}
                  showDir
                  sides={sideByParent.get(s.id)}
                  now={now}
                  drag={makeRowDrag(
                    { kind: 'pinned', id: s.id },
                    'pinned',
                    s.id,
                    (cur) => (cur.kind === 'pinned' ? cur.id : null),
                    (draggedId, pos) => commitPinned(reorderFlatIds(pinnedIds, draggedId, s.id, pos)),
                    canDragPinned,
                  )}
                  reorderItems={
                    canDragPinned
                      ? buildTouchReorderItems(idx, pinnedIds.length, (dir) => commitPinned(moveIdByStep(pinnedIds, s.id, dir)))
                      : undefined
                  }
                  onSelectMultiple={selectMultipleFor(s)}
                  highlightQuery={q || undefined}
                />
              ))}
            </div>
          )}
          {layout === 'time' ? (
            <div className="project">
              {pinned.length > 0 && flat.recent.length + flat.old.length > 0 && (
                <div className="project-name">{isCustomSort ? tx('allSessions') : tx('recent')}</div>
              )}
              {flat.recent.map((s, idx) => (
                <SessionRow
                  key={s.id}
                  hostId={id}
                  s={s}
                  active={isActive(s)}
                  showDir
                  sides={sideByParent.get(s.id)}
                  now={now}
                  onSelectMultiple={selectMultipleFor(s)}
                  highlightQuery={q || undefined}
                  drag={makeRowDrag(
                    { kind: 'flat-recent', id: s.id },
                    'flat-recent',
                    s.id,
                    (cur) => (cur.kind === 'flat-recent' ? cur.id : null),
                    (draggedId, pos) =>
                      commitFlat(reorderDirectorySubset(fullFlatIds, flatRecentIds, draggedId, s.id, pos)),
                    canDragFlatRecent,
                  )}
                  reorderItems={
                    canDragFlatRecent
                      ? buildTouchReorderItems(idx, flatRecentIds.length, (dir) =>
                          commitFlat(moveDirectorySubsetByStep(fullFlatIds, flatRecentIds, s.id, dir)),
                        )
                      : undefined
                  }
                />
              ))}
              <OldList
                k=""
                old={flat.old}
                open={showOld.includes('')}
                onToggle={toggleOld}
                showDir
                hostId={id}
                isActive={isActive}
                sideByParent={sideByParent}
                now={now}
                onSelectMultipleFor={selectMultipleFor}
                makeRowDrag={
                  canDragFlatOld
                    ? (s) =>
                        makeRowDrag(
                          { kind: 'flat-old', id: s.id },
                          'flat-old',
                          s.id,
                          (cur) => (cur.kind === 'flat-old' ? cur.id : null),
                          (draggedId, pos) =>
                            commitFlat(reorderDirectorySubset(fullFlatIds, flatOldIds, draggedId, s.id, pos)),
                          true,
                        )
                    : undefined
                }
                makeRowReorderItems={
                  canDragFlatOld
                    ? (s, oIdx) =>
                        buildTouchReorderItems(oIdx, flatOldIds.length, (dir) =>
                          commitFlat(moveDirectorySubsetByStep(fullFlatIds, flatOldIds, s.id, dir)),
                        )
                    : undefined
                }
              />
            </div>
          ) : (
            <>
              {(filtering ? browsers.length > 0 : connected || browsers.length > 0) && (() => {
                const isWebFolded = !filtering && foldWeb;
                const canDragBrowsers = connected && isCustomSort && !filtering && !isWebFolded && browsers.length > 1;
                return (
                  <div className="project dir-group web-group" key="__web_browser__">
                    <div className="project-head">
                      <button
                        className={`project-add ${connected ? '' : 'hidden'}`}
                        title={tx('newWebBrowser')}
                        onClick={() => openNewSession({ hostId: id, tool: 'browser' })}
                      >
                        <Icon name="plus" size={13} />
                      </button>
                      <button
                        className="project-name project-toggle"
                        onClick={toggleFoldWeb}
                        onContextMenu={(e) =>
                          openMenu(e, [
                            { label: tx('newWebBrowser'), icon: 'globe', disabled: !connected, run: () => openNewSession({ hostId: id, tool: 'browser' }) },
                            { label: tx('manageContainers'), icon: 'layers', disabled: !connected, run: () => openBrowserProfileModal(id) },
                          ])
                        }
                      >
                        <Icon name="globe" size={12} />
                        <span className="truncate">{tx('webBrowserGroup')}</span>
                        <span className={`chev ${isWebFolded ? '' : 'open'}`}>
                          <Icon name="chevron" size={11} />
                        </span>
                        {browsers.length > 0 && <span className="project-count">{browsers.length}</span>}
                      </button>
                    </div>
                    {isWebFolded
                      ? browsers.filter(isActive).map((s) => (
                          <SessionRow key={s.id} hostId={id} s={s} active sides={sideByParent.get(s.id)} now={now} />
                        ))
                      : browsers.map((s, idx) => (
                          <SessionRow
                            key={s.id}
                            hostId={id}
                            s={s}
                            active={isActive(s)}
                            sides={sideByParent.get(s.id)}
                            now={now}
                            highlightQuery={q || undefined}
                            drag={makeRowDrag(
                              { kind: 'browsers', id: s.id },
                              'browsers',
                              s.id,
                              (cur) => (cur.kind === 'browsers' ? cur.id : null),
                              (draggedId, pos) => commitBrowsers(reorderFlatIds(browserIds, draggedId, s.id, pos)),
                              canDragBrowsers,
                            )}
                            reorderItems={
                              canDragBrowsers
                                ? buildTouchReorderItems(idx, browserIds.length, (dir) =>
                                    commitBrowsers(moveIdByStep(browserIds, s.id, dir)),
                                  )
                                : undefined
                            }
                          />
                        ))}
                  </div>
                );
              })()}
              {groups.map(({ dirKey, cwd, list, fullIds, old, visualItems }, dirIdx) => {
                const isFolded = !filtering && isDirFolded(dirKey, cwd);
                const sum = summarizeGroup(list);
                const isDirDragging = dragging?.kind === 'dir' && dragging.dirKey === dirKey;
                const dirDropPos = dropPosFor('dirs', dirKey);
                const dirScopeKey = `dir-item:${dirKey}`;
                const oldScopeKey = `old:${dirKey}`;
                const canDragDirItems = connected && isCustomSort && !filtering && !isFolded && visualItems.length > 1;
                const oldIds = old.map((x) => x.id);
                const canDragOldItems = connected && isCustomSort && !filtering && !isFolded && old.length > 1;
                const dirClass = [
                  'project dir-group',
                  isDirDragging ? 'is-dragging' : '',
                  dirDropPos === 'before' ? 'is-drop-before' : '',
                  dirDropPos === 'after' ? 'is-drop-after' : '',
                ]
                  .filter(Boolean)
                  .join(' ');
                const dirReorderItems = canDragDirs
                  ? buildTouchReorderItems(dirIdx, visibleDirKeys.length, (dir) =>
                      commitDirs(moveIdByStep(visibleDirKeys, dirKey, dir)),
                    )
                  : undefined;

                return (
                  <div
                    className={dirClass}
                    key={dirKey}
                    onDragOver={(e) => {
                      const cur = dragRef.current;
                      if (!cur || cur.kind !== 'dir') return;
                      e.stopPropagation();
                      if (cur.dirKey === dirKey) {
                        clearDropHover('dirs', dirKey);
                        return;
                      }
                      e.preventDefault();
                      e.dataTransfer.dropEffect = 'move';
                      updateDropHover('dirs', dirKey, computeDropPos(e));
                    }}
                    onDragLeave={(e) => {
                      if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                        clearDropHover('dirs', dirKey);
                      }
                    }}
                    onDrop={(e) => {
                      const cur = dragRef.current;
                      if (!cur || cur.kind !== 'dir') return;
                      e.stopPropagation();
                      e.preventDefault();
                      const pos = computeDropPos(e);
                      const draggedDir = cur.dirKey;
                      clearDrag();
                      if (draggedDir !== dirKey) {
                        commitDirs(reorderFlatIds(visibleDirKeys, draggedDir, dirKey, pos));
                      }
                    }}
                  >
                    <div className="project-head">
                      <div className={`project-head-acts ${connected ? '' : 'hidden'}`}>
                        <button
                          type="button"
                          className="project-act"
                          draggable={false}
                          title={tx('selectSessionsIn', { v: basename(cwd) })}
                          onClick={() => enterBatch(cwd)}
                        >
                          <Icon name="check-sq" size={13} />
                        </button>
                        <button
                          type="button"
                          className="project-act"
                          draggable={false}
                          title={tx('newSessionIn', { v: basename(cwd) })}
                          onClick={() => openNewSession({ hostId: id, cwd })}
                        >
                          <Icon name="plus" size={13} />
                        </button>
                      </div>
                      <div
                        role="button"
                        tabIndex={0}
                        className="project-name project-toggle"
                        draggable={canDragDirs || undefined}
                        onDragStart={canDragDirs ? (e) => startDrag(e, { kind: 'dir', dirKey }) : undefined}
                        onDragEnd={canDragDirs ? clearDrag : undefined}
                        title={
                          isCustomSort
                            ? isFolded
                              ? tx('dirTooltipExpandDrag', { cwd })
                              : tx('dirTooltipCollapseDrag', { cwd })
                            : isFolded
                              ? tx('dirTooltipExpand', { cwd })
                              : tx('dirTooltipCollapse', { cwd })
                        }
                        onClick={() => {
                          if (shouldSuppressClick()) return;
                          fold(dirKey, cwd);
                        }}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault();
                            fold(dirKey, cwd);
                          }
                        }}
                        onContextMenu={(e) =>
                          openMenu(
                            e,
                            dirMenu(id, cwd, connected, {
                              sessions: sessions ?? [],
                              staleDays,
                              now,
                              activeSessionId: activeSid,
                              onEnterBatch: () => enterBatch(cwd),
                              ...(isCustomSort
                                ? {
                                    hasCustomOrder: hasCustomDirOrder(sidebarOrder, dirKey),
                                    onResetOrder: () => {
                                      void updateSidebarOrder(id, { scope: 'dir', dir: dirKey, reset: true }).then((ok) => {
                                        if (ok) toast(tx('orderResetDone'));
                                      });
                                    },
                                  }
                                : {}),
                              reorderItems: dirReorderItems,
                            }),
                          )
                        }
                      >
                        <span className="truncate">{basename(cwd)}</span>
                        <span className={`chev ${isFolded ? '' : 'open'}`}>
                          <Icon name="chevron" size={11} />
                        </span>
                        {isFolded && (
                          <span className="project-count">
                            {list.length}
                            {sum && <GroupSummaryMark kind={sum} />}
                          </span>
                        )}
                      </div>
                    </div>
                    {isFolded ? (
                      list.filter(isActive).map((s) => (
                        <SessionRow
                          key={s.id}
                          hostId={id}
                          s={s}
                          active
                          sides={sideByParent.get(s.id)}
                          now={now}
                          onSelectMultiple={selectMultipleFor(s)}
                        />
                      ))
                    ) : (
                      <>
                        {visualItems.map((item, itemIdx) => {
                          if (item.kind === 'session') {
                            const s = item.session;
                            return (
                              <SessionRow
                                key={s.id}
                                hostId={id}
                                s={s}
                                active={isActive(s)}
                                sides={sideByParent.get(s.id)}
                                now={now}
                                drag={makeRowDrag(
                                  { kind: 'dir-item', dirKey, key: item.key },
                                  dirScopeKey,
                                  item.key,
                                  (cur) => (cur.kind === 'dir-item' && cur.dirKey === dirKey ? cur.key : null),
                                  (draggedKey, pos) =>
                                    commitDirSessions(
                                      dirKey,
                                      reorderDirectoryVisualItems(fullIds, visualItems, draggedKey, item.key, pos),
                                    ),
                                  canDragDirItems,
                                )}
                                reorderItems={
                                  canDragDirItems
                                    ? buildTouchReorderItems(itemIdx, visualItems.length, (dir) =>
                                        commitDirSessions(
                                          dirKey,
                                          moveDirectoryVisualItemByStep(fullIds, visualItems, item.key, dir),
                                        ),
                                      )
                                    : undefined
                                }
                                onSelectMultiple={selectMultipleFor(s)}
                                highlightQuery={q || undefined}
                              />
                            );
                          }

                          const wk = item.key;
                          const members = item.members;
                          const memberIds = item.memberIds;
                          const wtCollapsed = !filtering && foldedWt.includes(wk);
                          const wtSum = summarizeGroup(members);
                          const wtKeyNorm = normDirPath(item.cwd);
                          const liveTerms = (sessions ?? []).filter(
                            (x) =>
                              x.tool === 'shell' &&
                              x.status !== 'exited' &&
                              !!x.workspaceDir &&
                              normDirPath(x.workspaceDir) === wtKeyNorm,
                          ).length;
                          const wtDragging =
                            dragging?.kind === 'dir-item' && dragging.dirKey === dirKey && dragging.key === wk;
                          const wtDropPos = dropPosFor(dirScopeKey, wk);
                          const wtScopeKey = `wt:${dirKey}:${wk}`;
                          const canDragWtMembers = connected && isCustomSort && !filtering && !wtCollapsed && members.length > 1;
                          const wtClass = [
                            'wt-group',
                            wtDragging ? 'is-dragging' : '',
                            wtDropPos === 'before' ? 'is-drop-before' : '',
                            wtDropPos === 'after' ? 'is-drop-after' : '',
                          ]
                            .filter(Boolean)
                            .join(' ');
                          const wtCardReorderItems = canDragDirItems
                            ? buildTouchReorderItems(itemIdx, visualItems.length, (dir) =>
                                commitDirSessions(
                                  dirKey,
                                  moveDirectoryVisualItemByStep(fullIds, visualItems, wk, dir),
                                ),
                              )
                            : [];

                          return (
                            <div
                              className={wtClass}
                              key={`wt-${wk}`}
                              onDragOver={(e) => {
                                const cur = dragRef.current;
                                if (!cur || cur.kind !== 'dir-item' || cur.dirKey !== dirKey) return;
                                e.stopPropagation();
                                if (cur.key === wk) {
                                  clearDropHover(dirScopeKey, wk);
                                  return;
                                }
                                e.preventDefault();
                                e.dataTransfer.dropEffect = 'move';
                                updateDropHover(dirScopeKey, wk, computeDropPos(e));
                              }}
                              onDragLeave={(e) => {
                                if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                                  clearDropHover(dirScopeKey, wk);
                                }
                              }}
                              onDrop={(e) => {
                                const cur = dragRef.current;
                                if (!cur || cur.kind !== 'dir-item' || cur.dirKey !== dirKey) return;
                                e.stopPropagation();
                                e.preventDefault();
                                const pos = computeDropPos(e);
                                const draggedKey = cur.key;
                                clearDrag();
                                if (draggedKey !== wk) {
                                  commitDirSessions(
                                    dirKey,
                                    reorderDirectoryVisualItems(fullIds, visualItems, draggedKey, wk, pos),
                                  );
                                }
                              }}
                            >
                              <div className="wt-group-head">
                                <div
                                  role="button"
                                  tabIndex={0}
                                  className="wt-group-toggle"
                                  draggable={canDragDirItems || undefined}
                                  onDragStart={
                                    canDragDirItems
                                      ? (e) =>
                                          startDrag(
                                            e,
                                            { kind: 'dir-item', dirKey, key: wk },
                                            e.currentTarget.closest('.wt-group') as HTMLElement | null,
                                          )
                                      : undefined
                                  }
                                  onDragEnd={canDragDirItems ? clearDrag : undefined}
                                  onClick={() => {
                                    if (shouldSuppressClick()) return;
                                    toggleWtFold(wk);
                                  }}
                                  onKeyDown={(e) => {
                                    if (e.key === 'Enter' || e.key === ' ') {
                                      e.preventDefault();
                                      toggleWtFold(wk);
                                    }
                                  }}
                                  onContextMenu={(e) =>
                                    openMenu(e, [
                                      {
                                        label: tx('newSessionInBranch', { branch: item.branch }),
                                        icon: 'plus',
                                        disabled: !connected,
                                        run: () => openNewSession({ hostId: id, cwd: item.cwd }),
                                      },
                                      {
                                        label: tx('selectSessionsInBranch'),
                                        icon: 'check-sq',
                                        disabled: !connected,
                                        run: () => enterBatch(cwd, members.map((m) => m.id)),
                                      },
                                      {
                                        label: tx('manageWorktreeSpace'),
                                        icon: 'git-worktree',
                                        disabled: !connected,
                                        run: () => openWorktreeSpaceModal(id),
                                      },
                                      ...(wtCardReorderItems.length ? ['-' as const, ...wtCardReorderItems] : []),
                                    ])
                                  }
                                  title={`${item.branch} · ${item.cwd}`}
                                >
                                  <span className={`chev ${wtCollapsed ? '' : 'open'}`}>
                                    <Icon name="chevron" size={10} />
                                  </span>
                                  <Icon name="git-branch" size={11} />
                                  <span className="wt-group-branch truncate">{item.branch}</span>
                                  <span
                                    className="wt-group-meta"
                                    title={
                                      liveTerms > 0
                                        ? tx('wtGroupMetaWithTerms', { sessions: members.length, terms: liveTerms })
                                        : tx('wtGroupMetaSessions', { sessions: members.length })
                                    }
                                  >
                                    <span className="wt-count-pill">{members.length}</span>
                                    {liveTerms > 0 && (
                                      <span className="wt-term-pill">
                                        <Icon name="terminal" size={10} />
                                        {liveTerms}
                                      </span>
                                    )}
                                    {wtSum && <GroupSummaryMark kind={wtSum} />}
                                  </span>
                                </div>
                                <button
                                  type="button"
                                  className={`wt-group-add ${connected ? '' : 'hidden'}`}
                                  draggable={false}
                                  title={tx('newSessionInBranch', { branch: item.branch })}
                                  onClick={() => openNewSession({ hostId: id, cwd: item.cwd })}
                                >
                                  <Icon name="plus" size={11} />
                                </button>
                              </div>
                              <div className="wt-group-body">
                                {(wtCollapsed ? members.filter(isActive) : members).map((m, mIdx) => (
                                  <SessionRow
                                    key={m.id}
                                    hostId={id}
                                    s={m}
                                    active={isActive(m)}
                                    hideWorktreeSub
                                    sides={sideByParent.get(m.id)}
                                    now={now}
                                    drag={makeRowDrag(
                                      { kind: 'wt-member', dirKey, wtKey: wk, id: m.id },
                                      wtScopeKey,
                                      m.id,
                                      (cur) =>
                                        cur.kind === 'wt-member' && cur.dirKey === dirKey && cur.wtKey === wk
                                          ? cur.id
                                          : null,
                                      (draggedId, pos) =>
                                        commitDirSessions(
                                          dirKey,
                                          reorderDirectorySubset(fullIds, memberIds, draggedId, m.id, pos),
                                        ),
                                      canDragWtMembers,
                                    )}
                                    reorderItems={
                                      canDragWtMembers
                                        ? buildTouchReorderItems(mIdx, memberIds.length, (dir) =>
                                            commitDirSessions(
                                              dirKey,
                                              moveDirectorySubsetByStep(fullIds, memberIds, m.id, dir),
                                            ),
                                          )
                                        : undefined
                                    }
                                    onSelectMultiple={selectMultipleFor(m)}
                                    highlightQuery={q || undefined}
                                  />
                                ))}
                              </div>
                            </div>
                          );
                        })}
                        <OldList
                          k={dirKey}
                          old={old}
                          open={showOld.includes(dirKey)}
                          onToggle={toggleOld}
                          hostId={id}
                          isActive={isActive}
                          sideByParent={sideByParent}
                          now={now}
                          makeRowDrag={
                            canDragOldItems
                              ? (s) =>
                                  makeRowDrag(
                                    { kind: 'old-item', dirKey, id: s.id },
                                    oldScopeKey,
                                    s.id,
                                    (cur) => (cur.kind === 'old-item' && cur.dirKey === dirKey ? cur.id : null),
                                    (draggedId, pos) =>
                                      commitDirSessions(
                                        dirKey,
                                        reorderDirectorySubset(fullIds, oldIds, draggedId, s.id, pos),
                                      ),
                                    true,
                                  )
                              : undefined
                          }
                          makeRowReorderItems={
                            canDragOldItems
                              ? (s, oIdx) =>
                                  buildTouchReorderItems(oIdx, oldIds.length, (dir) =>
                                    commitDirSessions(
                                      dirKey,
                                      moveDirectorySubsetByStep(fullIds, oldIds, s.id, dir),
                                    ),
                                  )
                              : undefined
                          }
                          onSelectMultipleFor={selectMultipleFor}
                        />
                      </>
                    )}
                  </div>
                );
              })}
            </>
          )}
          {messageHits.length > 0 && (
            <div className="project side-msg-section">
              {hasUpperResults && <div className="side-msg-div" />}
              <div className="side-msg-hd">
                <Icon name="chat" size={12} />
                <span>{tx('userMessageMatches')}</span>
                <span className="side-msg-cnt">{messageHits.length}</span>
              </div>
              {messageHits.map(({ session, hit }) => (
                <MessageMatchSessionRow
                  key={session.id}
                  hostId={id}
                  s={session}
                  hit={hit}
                  query={q}
                  active={isActive(session)}
                  sides={sideByParent.get(session.id)}
                  now={now}
                  onSelectMultiple={selectMultipleFor(session)}
                />
              ))}
            </div>
          )}
          {filtering && !hasUpperResults && messageHits.length === 0 && (
            <div className="muted small pad-x">
              {contentSearch.loading ? tx('searchingUserMessages') : tx('noMatchingSessions')}
            </div>
          )}
          {!filtering && connected && sessions && !sessions.some(listed) && (
            <div className="muted small pad-x">
              {tx('noSessionsYetClickTo')}{' '}
              <button type="button" className="link-btn" onClick={() => navigate({ kind: 'history', hostId: id })}>
                {tx('importExternalHistoryLink')}
              </button>
            </div>
          )}
        </div>
      </div>
        </>
      )}
    </>
  );
}

/** Option A Home / Inbox drawer: quick Accounts · Quota · Usage strip + cross-host live triage queue. */
function HomeInboxPane({
  filter,
  onFilterChange,
  onSearchMessages,
  onOpenFromInbox,
  activeInboxKey,
}: {
  filter: string;
  onFilterChange: (v: string) => void;
  onSearchMessages: () => void;
  onOpenFromInbox: (item: InboxItem, seq?: number) => void;
  activeInboxKey: string | null;
}) {
  const [, lang] = useLang();
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const view = useStore((s) => s.view);
  const botsByHost = useBots((s) => s.byHost);
  const seenV = useSeenVersion();
  const now = useSlowClock();

  const connected = useMemo(() => hosts.filter((h) => h.status.status === 'connected'), [hosts]);
  const accountStats = useMemo(() => {
    void lang;
    return collectAccountStats(connected);
  }, [connected, lang]);

  const anyLimited = useMemo(
    () =>
      Object.values(sessions).some((list) =>
        list.some((s) => isHostSession(s) && (!!s.autoResume || !!s.autoResumePaused || (s.limitHits ?? 0) > 0)),
      ),
    [sessions],
  );

  const botMap = useMemo(() => {
    const m = new Map<string, { hostId: string; bot: NonNullable<(typeof botsByHost)[string]['list']>[number] }>();
    for (const [hid, bh] of Object.entries(botsByHost)) {
      for (const b of bh?.list ?? []) m.set(`bot::${hid}::${b.config.id}`, { hostId: hid, bot: b });
    }
    return m;
  }, [botsByHost]);

  const botCandidates = useMemo<InboxBotCandidate[]>(() => {
    const out: InboxBotCandidate[] = [];
    for (const [hid, bh] of Object.entries(botsByHost)) {
      const h = hosts.find((x) => x.config.id === hid);
      const hName = h?.config.name ?? hid;
      const hKind = h?.config.kind ?? (hid === 'local' ? 'local' : 'ssh');
      for (const b of bh?.list ?? []) {
        const latest = b.tasks.reduce((mx, x) => Math.max(mx, x.lastReport?.at ?? x.endedAt ?? x.startedAt ?? x.createdAt ?? 0), 0);
        out.push({
          hostId: hid,
          hostName: hName,
          hostKind: hKind,
          botId: b.config.id,
          botName: b.config.name,
          sessionId: b.session?.sessionId,
          attnCount: needsYouCount(b),
          dot: botDot(b),
          updatedAt: latest,
        });
      }
    }
    return out;
  }, [botsByHost, hosts]);

  const activeHostId = view.kind === 'session' ? view.hostId : null;
  const activeSessionId = view.kind === 'session' ? view.sessionId : null;
  const q = filter.trim();

  const buckets = useMemo(() => {
    const raw = buildInboxBuckets(
      hosts.map((h) => ({ id: h.config.id, name: h.config.name, kind: h.config.kind })),
      sessions,
      botCandidates,
      {
        activeViewHostId: activeHostId,
        activeViewSessionId: activeSessionId,
        isUnseen: unseenTurn,
        recentLimit: q ? Infinity : 8,
        now,
      },
    );
    if (!q) return raw;
    const matchItem = (it: InboxItem) => {
      if (it.kind === 'bot') return fuzzyScore(`${it.botName} ${it.hostName}`, q) >= 0;
      const title = it.parent ? sideChatTitle(it.s) : it.s.title;
      return fuzzyScore(`${title} ${it.hostName} ${sessionProjectDir(it.s)} ${it.s.worktree?.branch ?? ''}`, q) >= 0;
    };
    return {
      needsYou: raw.needsYou.filter(matchItem),
      running: raw.running.filter(matchItem),
      toReview: raw.toReview.filter(matchItem),
      recent: raw.recent.filter(matchItem),
    };
    // seenV refreshes unread buckets
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hosts, sessions, botCandidates, activeHostId, activeSessionId, now, seenV, q]);

  const multiHost = hosts.length > 1;
  const hasActiveItems = buckets.needsYou.length > 0 || buckets.running.length > 0 || buckets.toReview.length > 0;
  const hasUpperInboxItems = hasActiveItems || buckets.recent.length > 0;

  const connectedIds = useMemo(() => connected.map((h) => h.config.id), [connected]);
  const inboxHostMonos = useMemo(
    () => buildHostMonograms(hosts.map((h) => ({ id: h.config.id, name: h.config.name, kind: h.config.kind }))),
    [hosts],
  );
  const inboxContentSearch = useSessionContentSearch({
    hostIds: connectedIds,
    query: q,
    scope: 'all',
    limit: 30,
    enabled: connectedIds.length > 0,
  });

  const inboxExcludedKeys = useMemo(() => {
    const excluded = new Set<string>();
    const collect = (items: readonly InboxItem[]) => {
      for (const it of items) {
        if (it.kind === 'bot') {
          if (it.sessionId) excluded.add(`${it.hostId}::${it.sessionId}`);
        } else {
          excluded.add(`${it.hostId}::${it.s.id}`);
        }
      }
    };
    collect(buckets.needsYou);
    collect(buckets.running);
    collect(buckets.toReview);
    collect(buckets.recent);
    return excluded;
  }, [buckets]);

  const inboxMessageHits = useMemo(() => {
    if (!q) return [];
    return buildCrossHostMessageMatches(
      inboxContentSearch.hitsByHost,
      sessions,
      inboxExcludedKeys,
      (_hid, s) => !s.parentId && !s.workspaceDir && !s.sideChat && s.bot?.role !== 'task',
      50,
    );
  }, [q, inboxContentSearch.hitsByHost, sessions, inboxExcludedKeys]);

  const activeSideParentKey = useMemo(() => {
    if (!activeInboxKey) return null;
    const sep = activeInboxKey.indexOf('::');
    if (sep <= 0) return null;
    const hid = activeInboxKey.slice(0, sep);
    const sid = activeInboxKey.slice(sep + 2);
    const sc = sessions[hid]?.find((x) => x.id === sid);
    return sc && isSideChatSession(sc) && sc.parentId ? `${hid}::${sc.parentId}` : null;
  }, [activeInboxKey, sessions]);

  const isItemActive = (it: InboxItem) => {
    if (it.kind === 'bot') {
      return (
        (view.kind === 'bot' && view.botId === it.botId && (view.src || 'local') === it.hostId) ||
        (!!it.sessionId && view.kind === 'session' && view.hostId === it.hostId && view.sessionId === it.sessionId)
      );
    }
    if (it.parent) {
      return (
        activeInboxKey === it.key &&
        view.kind === 'session' &&
        view.hostId === it.hostId &&
        view.sessionId === it.parent.id
      );
    }
    if (view.kind !== 'session' || view.hostId !== it.hostId || view.sessionId !== it.s.id) {
      return false;
    }
    // Keep highlight on the side chat row rather than its parent when a side chat was opened from Inbox
    if (activeSideParentKey === it.key) return false;
    return true;
  };

  const renderInboxRow = (it: InboxItem) => {
    const act = isItemActive(it);
    if (it.kind === 'bot') {
      const entry = botMap.get(it.key);
      return (
        <div key={it.key} className={`session-row-wrap ${act ? 'active' : ''}`}>
          <button
            type="button"
            className={`session-row inbox-row is-two-line ${act ? 'active' : ''}`}
            onClick={() => onOpenFromInbox(it)}
            onContextMenu={(e) => entry && openMenu(e, botMenu(entry.bot, entry.hostId))}
            title={`${it.botName} · ${it.hostName}`}
          >
            <div className="inbox-row-main">
              <span className="row-badge">
                <BotAvatar avatar={entry?.bot.config.avatar} botId={it.botId} name={it.botName} size={18} />
              </span>
              <span className="session-title">
                {q ? <HighlightText text={it.botName} query={q} /> : it.botName}
              </span>
              {multiHost && <span className={`inbox-host-pill tone-${it.hostTone}`}>{it.hostMono}</span>}
              <span className="row-end">
                {it.attnCount > 0 ? (
                  <span className="pill pill-attn">{it.attnCount}</span>
                ) : it.dot === 'busy' ? (
                  <StatusSpinner size={13} />
                ) : it.dot ? (
                  <span className={`sdot sdot-${it.dot}`} />
                ) : null}
              </span>
            </div>
            <div className="inbox-row-sub">{it.hostName}</div>
          </button>
        </div>
      );
    }

    const s = it.s;
    const hostEntry = hosts.find((h) => h.config.id === it.hostId);
    const inboxBadge = resolveSessionBadge(s, hostEntry?.status.hello?.agents, hostEntry?.status.hello?.acpAgents);
    const main = resolveMainStatus(s, { unseen: unseenTurn(it.hostId, s), active: act });
    const title = it.parent ? sideChatTitle(s) : s.title || tx('newSession');
    const contextSession = it.parent ?? s;
    const repoName = basename(sessionProjectDir(contextSession));
    const wtBranch = contextSession.worktree?.branch.replace(/^yi\//, '');
    const subLine = wtBranch ? `${repoName} · ${wtBranch}` : repoName;

    return (
      <div key={it.key} className={`session-row-wrap ${act ? 'active' : ''}`}>
        <button
          type="button"
          className={`session-row inbox-row is-two-line ${act ? 'active' : ''} ${main.kind === 'unread' ? 'is-unread' : ''}`}
          onClick={() => onOpenFromInbox(it)}
          onContextMenu={(e) =>
            openMenu(e, it.parent ? sideSessionMenu(it.hostId, s, it.parent) : sessionMenu(it.hostId, s))
          }
          title={`${title}\n${it.hostName} · ${s.cwd}`}
        >
          <div className="inbox-row-main">
            <span className="row-badge">
              <ToolBadge tool={inboxBadge.tool} size={16} label={inboxBadge.label} color={inboxBadge.color} />
            </span>
            <span className="session-title">
              {q ? <HighlightText text={title} query={q} /> : title}
            </span>
            {multiHost && <span className={`inbox-host-pill tone-${it.hostTone}`}>{it.hostMono}</span>}
            <span className="row-end">
              {main.kind === 'attn-count' ? (
                <span className="pill pill-attn">{main.count}</span>
              ) : main.kind === 'busy' ? (
                <StatusSpinner size={13} />
              ) : main.kind === 'attn' || main.kind === 'err' || main.kind === 'unread' ? (
                <span className={`sdot sdot-${main.kind}`} />
              ) : main.kind === 'wait' ? (
                <span className="row-time row-wait">
                  <Icon name="clock" size={11} />
                  {clock(main.at)}
                </span>
              ) : main.kind === 'paused' ? (
                <span className="row-time row-wait row-paused">
                  <Icon name="pause" size={11} />
                  {tx('autoResumePausedShort')}
                </span>
              ) : (
                <span className="row-time">{shortAgo(s.updatedAt)}</span>
              )}
            </span>
          </div>
          {subLine && <div className="inbox-row-sub">{subLine}</div>}
        </button>
      </div>
    );
  };

  const nextWaiting = (() => {
    const list = buckets.needsYou;
    if (list.length === 0) return undefined;
    const activeIdx = list.findIndex((it) => isItemActive(it) || (activeInboxKey !== null && it.key === activeInboxKey));
    if (activeIdx >= 0) {
      return list.length > 1 ? list[(activeIdx + 1) % list.length] : undefined;
    }
    return list[0];
  })();

  return (
    <>
      <div className="scope-head">
        <div className="scope-head-main">
          <div className="scope-title">
            <span className="truncate">{tx('inboxTitle')}</span>
          </div>
          <div className="scope-sub truncate">
            {tx('hostsOnlineSummary', { connected: connected.length, total: hosts.length })}
          </div>
        </div>
        <div className="scope-acts">
          {view.kind !== 'home' && (
            <button
              type="button"
              className="host-act"
              title={tx('openOverviewDashboard')}
              onClick={() => navigate({ kind: 'home' })}
            >
              <Icon name="kanban" size={14} />
            </button>
          )}
          <button type="button" className="host-act" title={tx('newSession2')} onClick={() => openNewSession({})}>
            <Icon name="plus" size={15} />
          </button>
        </div>
      </div>

      <div className="side-search">
        <Icon name="search" size={14} />
        <input
          value={filter}
          placeholder={tx('searchAllHostsPlaceholder')}
          onChange={(e) => onFilterChange(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === 'Escape') onFilterChange('');
            if (e.key === 'Enter' && filter.trim()) onSearchMessages();
          }}
        />
        {filter ? (
          <>
            {inboxContentSearch.loading && (
              <span className="side-search-spin" aria-hidden="true">
                <StatusSpinner size={12} />
              </span>
            )}
            <button type="button" className="icon-btn" title={tx('clear')} onClick={() => onFilterChange('')}>
              <Icon name="x" size={13} />
            </button>
          </>
        ) : (
          <button
            type="button"
            className="kbd-btn hide-mobile"
            title={tx('commandPaletteJumpToSession')}
            onClick={() => setState({ palette: true })}
          >
            {MOD === '⌘' ? '⌘K' : `${MOD}+K`}
          </button>
        )}
      </div>

      {/* Show contextual Accounts/Quota/Usage quick strip only when right pane is NOT already on Home Overview */}
      {connected.length > 0 && view.kind !== 'home' && (
        <div className="inbox-quick-bar" aria-label={tx('quickToolsAria')}>
          <button
            type="button"
            className="inbox-quick-btn"
            title={accountStats.tip}
            onClick={() => openQuickAccounts(connected)}
          >
            <Icon name="key" size={12} />
            <span className="truncate">{th('accounts')}</span>
            {accountStats.total > 0 && <span className="inbox-quick-cnt">{accountStats.total}</span>}
          </button>
          <button
            type="button"
            className="inbox-quick-btn"
            title={anyLimited ? th('aToolHitItsLimit') : th('toolQuota')}
            onClick={() => openQuotaDialog()}
          >
            <Icon name="bolt" size={12} />
            <span className="truncate">{th('quota')}</span>
            {anyLimited && <span className="inbox-quick-warn" aria-hidden="true" />}
          </button>
          <button
            type="button"
            className="inbox-quick-btn"
            title={tx('usageStats')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              openQuickUsageStats(connected, { clientX: r.left, clientY: r.bottom + 4 });
            }}
          >
            <Icon name="chart" size={12} />
            <span className="truncate">{tx('usageShort')}</span>
          </button>
        </div>
      )}

      <SearchMessagesRow q={q} active={view.kind === 'search'} onClick={onSearchMessages} />

      <div className="hosts-scroll">
        {buckets.needsYou.length > 0 && (
          <div className="inbox-sec is-attn">
            <div className="inbox-sec-hd">
              <span>{tx('inboxNeedsYou', { n: buckets.needsYou.length })}</span>
              {(view.kind === 'session' || view.kind === 'bot') && nextWaiting && (
                <button
                  type="button"
                  className="inbox-next-btn"
                  onClick={() => onOpenFromInbox(nextWaiting)}
                >
                  {tx('inboxNextWaiting')}
                </button>
              )}
            </div>
            {buckets.needsYou.map(renderInboxRow)}
          </div>
        )}

        {buckets.running.length > 0 && (
          <div className="inbox-sec is-busy">
            <div className="inbox-sec-hd">
              <span>{tx('inboxRunning', { n: buckets.running.length })}</span>
            </div>
            {buckets.running.map(renderInboxRow)}
          </div>
        )}

        {buckets.toReview.length > 0 && (
          <div className="inbox-sec is-review">
            <div className="inbox-sec-hd">
              <span>{tx('inboxToReview', { n: buckets.toReview.length })}</span>
            </div>
            {buckets.toReview.map(renderInboxRow)}
          </div>
        )}

        {!hasActiveItems && !q && (
          <>
            <div className="inbox-zero">
              <Icon name="check" size={14} />
              <span>{tx('inboxAllCaughtUp')}</span>
            </div>
            {buckets.recent.length > 0 && (
              <div className="inbox-sec">
                <div className="inbox-sec-hd">
                  <span>{tx('inboxRecent')}</span>
                </div>
                {buckets.recent.map(renderInboxRow)}
              </div>
            )}
          </>
        )}

        {q && buckets.recent.length > 0 && (
          <div className="inbox-sec">
            <div className="inbox-sec-hd">
              <span>{tx('inboxRecent')}</span>
            </div>
            {buckets.recent.map(renderInboxRow)}
          </div>
        )}

        {q && inboxMessageHits.length > 0 && (
          <div className="inbox-sec side-msg-section">
            {hasUpperInboxItems && <div className="side-msg-div" />}
            <div className="side-msg-hd">
              <Icon name="chat" size={12} />
              <span>{tx('userMessageMatches')}</span>
              <span className="side-msg-cnt">{inboxMessageHits.length}</span>
            </div>
            {inboxMessageHits.map(({ hostId: hid, session: s, hit }) => {
              const hostEntry = hosts.find((h) => h.config.id === hid);
              const hostName = hostEntry?.config.name ?? hid;
              const hostKind = hostEntry?.config.kind ?? (hid === 'local' ? 'local' : 'ssh');
              const hostMono = inboxHostMonos.get(hid) ?? hostMonogram(hostName, hostKind);
              const hostTone = hostToneIndex(hid, hostKind);
              const extraMatches = hit.matchCount > 1 ? hit.matchCount - 1 : 0;

              if (s.bot?.role === 'bot') {
                const botId = s.bot.botId;
                const botEntry = botsByHost[hid]?.list?.find((b) => b.config.id === botId);
                const botName = botEntry?.config.name || s.bot.botName || s.title || tx('newSession');
                const botKey = `bot::${hid}::${botId}`;
                const attnCount = botEntry ? needsYouCount(botEntry) : 0;
                const dot = botEntry ? botDot(botEntry) : null;
                const act =
                  (view.kind === 'bot' && view.botId === botId && (view.src || 'local') === hid) ||
                  (view.kind === 'session' && view.hostId === hid && view.sessionId === s.id);
                const inboxBotItem: InboxItem = {
                  kind: 'bot',
                  key: botKey,
                  hostId: hid,
                  hostName,
                  hostMono,
                  hostTone,
                  botId,
                  botName,
                  sessionId: s.id,
                  attnCount,
                  dot,
                  updatedAt: hit.ts || s.updatedAt,
                };
                return (
                  <div key={`${hid}::${s.id}`} className={`session-row-wrap ${act ? 'active' : ''}`}>
                    <button
                      type="button"
                      className={`session-row inbox-row is-two-line ${act ? 'active' : ''}`}
                      onClick={() => onOpenFromInbox(inboxBotItem, hit.seq)}
                      onContextMenu={(e) => botEntry && openMenu(e, botMenu(botEntry, hid))}
                      title={`${botName} · ${hostName}\n${hit.snippet}`}
                    >
                      <div className="inbox-row-main">
                        <span className="row-badge">
                          <BotAvatar avatar={botEntry?.config.avatar} botId={botId} name={botName} size={18} />
                        </span>
                        <span className="session-title">{botName}</span>
                        {multiHost && <span className={`inbox-host-pill tone-${hostTone}`}>{hostMono}</span>}
                        <span className="row-end">
                          {attnCount > 0 ? (
                            <span className="pill pill-attn">{attnCount}</span>
                          ) : dot === 'busy' ? (
                            <StatusSpinner size={13} />
                          ) : dot ? (
                            <span className={`sdot sdot-${dot}`} />
                          ) : (
                            <span className="row-time">{shortAgo(hit.ts || s.updatedAt)}</span>
                          )}
                        </span>
                      </div>
                      <div className="inbox-row-sub">{hostName}</div>
                      <div className="row-match-line">
                        <span className="row-match-icon" aria-hidden="true">↳</span>
                        <span className="row-match-text">
                          <HighlightText text={hit.snippet} query={q} />
                        </span>
                        {extraMatches > 0 && (
                          <span className="row-match-cnt" title={tx('matchCountTooltip', { count: hit.matchCount })}>
                            +{extraMatches}
                          </span>
                        )}
                      </div>
                    </button>
                  </div>
                );
              }

              const inboxBadge = resolveSessionBadge(s, hostEntry?.status.hello?.agents, hostEntry?.status.hello?.acpAgents);
              const act =
                view.kind === 'session' &&
                view.hostId === hid &&
                view.sessionId === s.id &&
                activeSideParentKey !== `${hid}::${s.id}`;
              const main = resolveMainStatus(s, { unseen: unseenTurn(hid, s), active: act });
              const title = s.title || tx('newSession');
              const repoName = basename(sessionProjectDir(s));
              const wtBranch = s.worktree?.branch.replace(/^yi\//, '');
              const subLine = wtBranch ? `${repoName} · ${wtBranch}` : repoName;
              const inboxSessionItem: InboxItem = {
                kind: 'session',
                key: `${hid}::${s.id}`,
                hostId: hid,
                hostName,
                hostMono,
                hostTone,
                s,
                updatedAt: s.updatedAt,
              };
              return (
                <div key={`${hid}::${s.id}`} className={`session-row-wrap ${act ? 'active' : ''}`}>
                  <button
                    type="button"
                    className={`session-row inbox-row is-two-line ${act ? 'active' : ''} ${main.kind === 'unread' ? 'is-unread' : ''}`}
                    onClick={() => onOpenFromInbox(inboxSessionItem, hit.seq)}
                    onContextMenu={(e) => openMenu(e, sessionMenu(hid, s))}
                    title={`${title}\n${hostName} · ${s.cwd}\n${hit.snippet}`}
                  >
                    <div className="inbox-row-main">
                      <span className="row-badge">
                        <ToolBadge tool={inboxBadge.tool} size={16} label={inboxBadge.label} color={inboxBadge.color} />
                      </span>
                      <span className="session-title">{title}</span>
                      {multiHost && <span className={`inbox-host-pill tone-${hostTone}`}>{hostMono}</span>}
                      <span className="row-end">
                        {main.kind === 'attn-count' ? (
                          <span className="pill pill-attn">{main.count}</span>
                        ) : main.kind === 'busy' ? (
                          <StatusSpinner size={13} />
                        ) : main.kind === 'attn' || main.kind === 'err' || main.kind === 'unread' ? (
                          <span className={`sdot sdot-${main.kind}`} />
                        ) : main.kind === 'wait' ? (
                          <span className="row-time row-wait">
                            <Icon name="clock" size={11} />
                            {clock(main.at)}
                          </span>
                        ) : main.kind === 'paused' ? (
                          <span className="row-time row-wait row-paused">
                            <Icon name="pause" size={11} />
                            {tx('autoResumePausedShort')}
                          </span>
                        ) : (
                          <span className="row-time">{shortAgo(hit.ts || s.updatedAt)}</span>
                        )}
                      </span>
                    </div>
                    {subLine && <div className="inbox-row-sub">{subLine}</div>}
                    <div className="row-match-line">
                      <span className="row-match-icon" aria-hidden="true">↳</span>
                      <span className="row-match-text">
                        <HighlightText text={hit.snippet} query={q} />
                      </span>
                      {extraMatches > 0 && (
                        <span className="row-match-cnt" title={tx('matchCountTooltip', { count: hit.matchCount })}>
                          +{extraMatches}
                        </span>
                      )}
                    </div>
                  </button>
                </div>
              );
            })}
          </div>
        )}

        {q && !hasActiveItems && buckets.recent.length === 0 && inboxMessageHits.length === 0 && (
          <div className="muted small pad-x">
            {inboxContentSearch.loading ? tx('searchingUserMessages') : tx('noMatchingSessions')}
          </div>
        )}
      </div>
    </>
  );
}

interface RailTooltipState {
  title: string;
  sub?: string;
  x: number;
  y: number;
}

function resolveScopeFromView(
  view: View,
  hosts: readonly HostEntry[],
  sessions: Record<string, SessionInfo[]>,
): RailScope {
  if (view.kind === 'home') return { kind: 'home' };
  if (view.kind === 'notes') return { kind: 'notes' };
  if (view.kind === 'bot' || view.kind === 'botCreating' || view.kind === 'botEvents' || view.kind === 'connectors') {
    return { kind: 'bots' };
  }
  if (view.kind === 'session') {
    const s = sessions[view.hostId]?.find((x) => x.id === view.sessionId);
    if (s?.bot) return { kind: 'bots' };
    return { kind: 'host', hostId: view.hostId };
  }
  if ('hostId' in view && view.hostId) {
    return { kind: 'host', hostId: view.hostId };
  }
  if (hosts.length > 0) return { kind: 'host', hostId: hosts[0].config.id };
  return { kind: 'home' };
}

export function Sidebar() {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const view = useStore((s) => s.view);
  const inSettings = isSettingsView(view);
  const open = useStore((s) => s.sidebarOpen);
  const transport = useStore((s) => s.transport);
  const botsByHost = useBots((s) => s.byHost);
  const activeTodos = useNotesState((s) => s.bootstrap?.activeTodos ?? 0);
  const tn = getT('notes');
  const seenV = useSeenVersion();
  const now = useSlowClock();

  useBack(open, () => setState({ sidebarOpen: false }));

  const [scope, setScope] = useState<RailScope>(() => resolveScopeFromView(view, hosts, sessions));
  const [filter, setFilter] = useState('');
  const [statusTab, setStatusTab] = useState<HostStatusFilter>('all');
  const triageState = useHomeTriage();
  const [tip, setTip] = useState<RailTooltipState | null>(null);
  const [inboxActiveKey, setInboxActiveKey] = useState<string | null>(null);
  // Keep Home Inbox open when triaging sessions directly from the Inbox drawer
  const keepHomeScopeRef = useRef(false);
  // Skip the one-shot view sync triggered when leaving Settings via a Host/Bots rail click
  const skipNextViewSyncRef = useRef(false);
  const wasInSettingsRef = useRef(isSettingsView(view));
  const lastNonSettingsViewRef = useRef<View | null>(isSettingsView(view) ? null : view);
  const lastSessionByHostRef = useRef<Record<string, string>>(lsGet<Record<string, string>>('rail-last-host-session', {}));
  const lastBotViewRef = useRef<View | null>(null);
  const hadHostsRef = useRef(hosts.length > 0);

  // Purge legacy localStorage key from the removed rail drawer-collapse toggle
  useEffect(() => {
    try {
      if (typeof localStorage !== 'undefined') {
        localStorage.removeItem('side-drawer-collapsed');
      }
    } catch {
      /* ignore */
    }
  }, []);

  // Remember the last active session per host (and last active Bot view) so rail switches restore context
  useEffect(() => {
    if (view.kind === 'session') {
      const s = sessions[view.hostId]?.find((x) => x.id === view.sessionId);
      if (s?.bot) {
        lastBotViewRef.current = view;
      } else if (s && isHostSession(s)) {
        if (lastSessionByHostRef.current[view.hostId] !== view.sessionId) {
          const next = { ...lastSessionByHostRef.current, [view.hostId]: view.sessionId };
          lastSessionByHostRef.current = next;
          lsSet('rail-last-host-session', next);
        }
      }
    } else if (view.kind === 'bot') {
      lastBotViewRef.current = view;
    }
  }, [view, sessions]);

  // Sync rail scope with external navigation (Command Palette, startup restore, ProjectPanel, etc.)
  useEffect(() => {
    if (isSettingsView(view)) {
      wasInSettingsRef.current = true;
      return;
    }
    const returnedFromSettings = wasInSettingsRef.current;
    wasInSettingsRef.current = false;
    const prevView = lastNonSettingsViewRef.current;
    lastNonSettingsViewRef.current = view;

    if (skipNextViewSyncRef.current) {
      skipNextViewSyncRef.current = false;
      return;
    }
    // Returning from Settings back to the same non-settings view (gear toggle, Back, or Esc):
    // preserve active Inbox triage state and the user's current left-drawer scope.
    if (
      returnedFromSettings &&
      prevView &&
      JSON.stringify(stripSessionJump(prevView)) === JSON.stringify(stripSessionJump(view))
    ) {
      return;
    }
    const triage = consumeHomeInboxTriage();
    const keepHome = keepHomeScopeRef.current || triage.active;
    keepHomeScopeRef.current = false;
    if (keepHome && (view.kind === 'session' || view.kind === 'bot')) {
      if (triage.key) setInboxActiveKey(triage.key);
      setScope({ kind: 'home' });
      return;
    }
    exitHomeInboxTriage();
    setInboxActiveKey(null);
    if (view.kind === 'home') {
      setScope({ kind: 'home' });
      return;
    }
    if (view.kind === 'notes') {
      setScope({ kind: 'notes' });
      return;
    }
    if (view.kind === 'bot' || view.kind === 'botCreating' || view.kind === 'botEvents' || view.kind === 'connectors') {
      setScope({ kind: 'bots' });
      return;
    }
    if (view.kind === 'session') {
      const s = sessions[view.hostId]?.find((x) => x.id === view.sessionId);
      if (s?.bot) {
        setScope({ kind: 'bots' });
      } else {
        setScope({ kind: 'host', hostId: view.hostId });
      }
      return;
    }
    if ('hostId' in view && view.hostId) {
      setScope({ kind: 'host', hostId: view.hostId });
      return;
    }
    if (view.kind === 'new' && hosts.length > 0) {
      setScope((cur) => (cur.kind === 'host' && hosts.some((h) => h.config.id === cur.hostId) ? cur : { kind: 'host', hostId: hosts[0].config.id }));
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [view]);

  // Cold start: resolve the initial host scope once hosts finish loading while still on the default New Session view
  useEffect(() => {
    if (!hadHostsRef.current && hosts.length > 0) {
      hadHostsRef.current = true;
      if (!isSettingsView(view) && view.kind === 'new') {
        setScope(resolveScopeFromView(view, hosts, sessions));
      }
    }
  }, [hosts, view, sessions]);

  // If the currently selected host is removed, fall back cleanly
  useEffect(() => {
    if (scope.kind === 'host' && hosts.length > 0 && !hosts.some((h) => h.config.id === scope.hostId)) {
      setScope({ kind: 'host', hostId: hosts[0].config.id });
    }
  }, [hosts, scope]);

  const botHostIds = Object.keys(botsByHost);
  const hasBotHosts = botHostIds.length > 0;
  const botSummary = useMemo(() => {
    let attn = 0;
    let busy = false;
    let count = 0;
    for (const bh of Object.values(botsByHost)) {
      for (const b of bh?.list ?? []) {
        count++;
        const dot = botDot(b);
        if (needsYouCount(b) > 0 || dot === 'err') attn++;
        if (dot === 'busy' || b.tasks.some((x) => x.state === 'working' || x.state === 'reviewing')) {
          busy = true;
        }
      }
    }
    return { attn, busy, count };
  }, [botsByHost]);

  const hostAttn = useMemo(
    () =>
      countAttentionSessions(
        sessions,
        hosts.map((h) => h.config.id),
        now,
      ),
    [sessions, hosts, now],
  );
  const totalAttn = hostAttn + botSummary.attn;

  const hostSummaries = useMemo(() => {
    const activeSid = view.kind === 'session' ? view.sessionId : null;
    const activeHid = view.kind === 'session' ? view.hostId : null;
    const out = new Map<string, ReturnType<typeof summarizeHostForRail>>();
    for (const h of hosts) {
      out.set(
        h.config.id,
        summarizeHostForRail(h.config.id, sessions[h.config.id], {
          activeSessionId: activeHid === h.config.id ? activeSid : null,
          isUnseen: unseenTurn,
          now,
        }),
      );
    }
    return out;
    // seenV keeps unread rollups fresh
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hosts, sessions, view, seenV, now]);

  // Notes provides its own secondary sidebar, so collapse .side-drawer to the 52px App Rail while in Notes
  const inNotesScope = view.kind === 'notes' && scope.kind === 'notes';
  const isRailOnly = !inSettings && inNotesScope;

  const searchMessages = () => navigate({ kind: 'search', q: filter.trim() || undefined });

  const [sideW, setSideW] = useState(() => clampSide(lsGet<number>('side-w', SIDE_DEFAULT)));
  const dragSide = (e: React.PointerEvent) => {
    e.preventDefault();
    const x0 = e.clientX;
    const w0 = sideW;
    let w = w0;
    const move = (ev: PointerEvent) => {
      w = clampSide(w0 + ev.clientX - x0);
      setSideW(w);
    };
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
      document.body.classList.remove('resizing');
      lsSet('side-w', w);
    };
    document.body.classList.add('resizing');
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  };

  const showTip = (el: HTMLElement, title: string, sub?: string) => {
    if (window.matchMedia?.('(hover: none)').matches) return;
    const r = el.getBoundingClientRect();
    setTip({ title, sub, x: r.right + 10, y: r.top + r.height / 2 });
  };
  const hideTip = () => setTip(null);

  const hostMonos = useMemo(
    () => buildHostMonograms(hosts.map((h) => ({ id: h.config.id, name: h.config.name, kind: h.config.kind }))),
    [hosts],
  );

  const openFromInbox = (it: InboxItem, seq?: number) => {
    keepHomeScopeRef.current = true;
    markHomeInboxTriage(it.key);
    setInboxActiveKey(it.key);
    if (it.kind === 'bot') {
      if (it.sessionId) {
        navigate({ kind: 'session', hostId: it.hostId, sessionId: it.sessionId, ...(seq != null ? { seq } : {}) });
      } else {
        navigate({ kind: 'bot', botId: it.botId, src: it.hostId });
      }
      return;
    }
    navigate({ kind: 'session', hostId: it.hostId, sessionId: it.s.id, ...(seq != null ? { seq } : {}) });
  };

  const activeHostEntry =
    scope.kind === 'host'
      ? hosts.find((h) => h.config.id === scope.hostId) ?? hosts[0]
      : hosts[0];

  const selectHome = () => {
    hideTip();
    keepHomeScopeRef.current = false;
    const isMobileDrawerOpen = open && typeof window !== 'undefined' && window.matchMedia('(max-width: 760px)').matches;
    if (isMobileDrawerOpen && !inSettings && scope.kind !== 'home') {
      setScope({ kind: 'home' });
      return;
    }
    exitHomeInboxTriage();
    setScope({ kind: 'home' });
    navigate({ kind: 'home' });
  };

  const selectNotes = () => {
    hideTip();
    keepHomeScopeRef.current = false;
    exitHomeInboxTriage();
    setScope({ kind: 'notes' });
    navigate({ kind: 'notes' });
  };

  const selectHost = (hostId: string) => {
    hideTip();
    keepHomeScopeRef.current = false;
    const isMobileDrawerOpen = open && typeof window !== 'undefined' && window.matchMedia('(max-width: 760px)').matches;
    if (isMobileDrawerOpen && !inSettings && (scope.kind !== 'host' || scope.hostId !== hostId)) {
      setScope({ kind: 'host', hostId });
      setStatusTab('all');
      return;
    }
    exitHomeInboxTriage();
    setScope({ kind: 'host', hostId });
    setStatusTab('all');

    // Keep the current session untouched if we are already viewing a non-bot session on this host
    const curSess = view.kind === 'session' ? sessions[view.hostId]?.find((x) => x.id === view.sessionId) : undefined;
    if (!inSettings && view.kind === 'session' && view.hostId === hostId && !curSess?.bot) {
      return;
    }

    const target = pickHostDefaultSession(sessions[hostId], lastSessionByHostRef.current[hostId]);
    if (target) {
      navigate({ kind: 'session', hostId, sessionId: target.id });
    } else {
      navigate({ kind: 'new', hostId });
    }
  };

  const selectBots = () => {
    hideTip();
    keepHomeScopeRef.current = false;
    const isMobileDrawerOpen = open && typeof window !== 'undefined' && window.matchMedia('(max-width: 760px)').matches;
    if (isMobileDrawerOpen && !inSettings && scope.kind !== 'bots') {
      setScope({ kind: 'bots' });
      return;
    }
    exitHomeInboxTriage();
    setScope({ kind: 'bots' });

    const curSess = view.kind === 'session' ? sessions[view.hostId]?.find((x) => x.id === view.sessionId) : undefined;
    const alreadyInBotView =
      !inSettings &&
      (view.kind === 'bot' ||
        view.kind === 'botCreating' ||
        view.kind === 'botEvents' ||
        view.kind === 'connectors' ||
        (view.kind === 'session' && !!curSess?.bot));
    if (alreadyInBotView) return;

    const remembered = lastBotViewRef.current;
    if (remembered) {
      if (
        remembered.kind === 'bot' &&
        botsByHost[remembered.src || 'local']?.list?.some((b) => b.config.id === remembered.botId)
      ) {
        navigate(remembered);
        return;
      }
      if (
        remembered.kind === 'session' &&
        sessions[remembered.hostId]?.some((s) => s.id === remembered.sessionId && !!s.bot)
      ) {
        navigate(remembered);
        return;
      }
    }
    for (const [hid, bh] of Object.entries(botsByHost)) {
      const first = bh?.list?.[0];
      if (first) {
        if (first.session?.sessionId) {
          navigate({ kind: 'session', hostId: hid, sessionId: first.session.sessionId });
        } else {
          navigate({ kind: 'bot', botId: first.config.id, src: hid });
        }
        return;
      }
    }
    if (inSettings) {
      skipNextViewSyncRef.current = true;
      leaveSettings();
    }
  };

  const openAddMenu = (el: HTMLElement) => {
    hideTip();
    const r = el.getBoundingClientRect();
    const targetHostId = scope.kind === 'host' ? scope.hostId : hosts.find((h) => h.status.status === 'connected')?.config.id;
    openMenu(
      { clientX: r.right + 6, clientY: r.top },
      [
        { label: tx('newSession2'), icon: 'plus', hint: `${MOD}+N`, run: () => openNewSession(targetHostId ? { hostId: targetHostId } : {}) },
        '-',
        { label: tx('addSshHost'), icon: 'server', run: () => openSettings({ section: 'connect', addKind: 'ssh' }) },
        { label: tx('pairRelayHost'), icon: 'cloud', run: () => openSettings({ section: 'connect', addKind: 'relay' }) },
        ...(hasBotHosts ? [{ label: tx('openBotsWorkspace'), icon: 'bot', run: selectBots }] : []),
      ],
    );
  };

  const toggleSettings = () => {
    hideTip();
    if (inSettings) {
      leaveSettings();
    } else {
      openSettings({
        section: 'appearance',
        hostId: scope.kind === 'host' ? scope.hostId : undefined,
      });
    }
  };

  const connectHost = async (id: string) => {
    try {
      await hubCall('hosts.connect', { id });
    } catch (e) {
      errorToast(e);
      navigate({ kind: 'hosts', editId: id });
    }
  };

  return (
    <>
      <div className={`scrim ${open ? 'show' : ''}`} onClick={() => setState({ sidebarOpen: false })} />
      <aside
        className={`sidebar ${inSettings ? 'ss-sidebar' : ''} ${isRailOnly ? 'is-rail-only' : ''} ${open ? 'open' : ''}`}
        style={{ '--side-w': `${sideW}px` } as React.CSSProperties}
      >
        <nav className="nav-rail" aria-label={tx('railNavigationAria')}>
          <div className="nav-rail-top">
            <button
              type="button"
              className="nav-rail-brand"
              aria-label="Yi Console"
              title={transport === 'closed' ? `Yi Console · ${tx('offline')}` : 'Yi Console'}
              onClick={selectHome}
            >
              <img src="/icon.svg" alt="" width={24} height={24} />
              {transport === 'closed' && <span className="rail-offline-dot" />}
            </button>

            <button
              type="button"
              className={`nav-rail-btn is-home ${!inSettings && scope.kind === 'home' ? 'active' : ''}`}
              aria-label={tx('inboxTitle')}
              onClick={selectHome}
              onMouseEnter={(e) =>
                showTip(
                  e.currentTarget,
                  tx('inboxTitle'),
                  totalAttn > 0 ? tx('sessionsNeedYou', { n: totalAttn }) : tx('hostsOnlineSummary', { connected: hosts.filter((h) => h.status.status === 'connected').length, total: hosts.length }),
                )
              }
              onMouseLeave={hideTip}
              onBlur={hideTip}
            >
              <Icon name="home" size={17} />
              {totalAttn > 0 && <span className="rail-badge rail-badge-attn">{totalAttn > 99 ? '99+' : totalAttn}</span>}
            </button>

            <button
              type="button"
              className={`nav-rail-btn is-notes ${!inSettings && scope.kind === 'notes' ? 'active' : ''}`}
              aria-label={tn('notes')}
              onClick={selectNotes}
              onMouseEnter={(e) => showTip(e.currentTarget, tn('notes'), activeTodos > 0 ? tx('railNotesTodos', { n: activeTodos }) : undefined)}
              onMouseLeave={hideTip}
              onBlur={hideTip}
            >
              <Icon name="note" size={17} />
              {activeTodos > 0 && <span className="rail-badge rail-badge-blue">{activeTodos > 9 ? '9+' : activeTodos}</span>}
            </button>

            {hasBotHosts && (
              <button
                type="button"
                className={`nav-rail-btn is-bots ${!inSettings && scope.kind === 'bots' ? 'active' : ''}`}
                aria-label={tx('botsWorkspace')}
                onClick={selectBots}
                onMouseEnter={(e) =>
                  showTip(
                    e.currentTarget,
                    tx('botsWorkspace'),
                    botSummary.attn > 0
                      ? tx('railTipWaiting', { n: botSummary.attn })
                      : tx('botsCountShort', { n: botSummary.count }),
                  )
                }
                onMouseLeave={hideTip}
                onBlur={hideTip}
              >
                <Icon name="bot" size={17} />
                {botSummary.attn > 0 ? (
                  <span className="rail-badge rail-badge-attn">{botSummary.attn > 99 ? '99+' : botSummary.attn}</span>
                ) : botSummary.busy ? (
                  <span className="rail-spin-badge">
                    <StatusSpinner size={11} />
                  </span>
                ) : null}
              </button>
            )}

            <div className="nav-rail-div" />
          </div>

          <div className="nav-rail-scopes" onScroll={hideTip}>
            {hosts.map((h) => {
              const hid = h.config.id;
              const sum = hostSummaries.get(hid);
              const mono = hostMonos.get(hid) ?? hostMonogram(h.config.name, h.config.kind);
              const tone = hostToneIndex(hid, h.config.kind);
              const isSelected = !inSettings && scope.kind === 'host' && scope.hostId === hid;
              const connected = h.status.status === 'connected';
              const indicator = resolveHostRailIndicator(h.status.status, sum);
              const subParts = [hostMetaSubtitle(h)];
              if (connected) {
                if (sum?.running) subParts.push(tx('railTipRunning', { n: sum.running }));
                if (sum?.attn) subParts.push(tx('railTipWaiting', { n: sum.attn }));
                if (sum?.unread) subParts.push(tx('railTipUnread', { n: sum.unread }));
              }

              return (
                <button
                  key={hid}
                  type="button"
                  className={`nav-rail-btn is-host ${isSelected ? 'active' : ''}`}
                  aria-label={h.config.name}
                  onClick={() => selectHost(hid)}
                  onContextMenu={(e) => {
                    hideTip();
                    openMenu(e, hostMenu(h, () => void connectHost(hid)));
                  }}
                  onMouseEnter={(e) => showTip(e.currentTarget, h.config.name, subParts.join(' · '))}
                  onMouseLeave={hideTip}
                  onBlur={hideTip}
                >
                  <span className={`rail-mono tone-${tone} ${connected ? '' : 'is-off'}`}>{mono}</span>
                  {indicator.kind === 'attn' ? (
                    <span className="rail-badge rail-badge-attn">
                      {indicator.count > 99 ? '99+' : indicator.count}
                    </span>
                  ) : indicator.kind === 'loading' ? (
                    <span className={`rail-spin-badge ${indicator.muted ? 'is-muted' : ''}`}>
                      <StatusSpinner size={11} />
                    </span>
                  ) : indicator.kind === 'unread' ? (
                    <span className="rail-unread-dot" />
                  ) : indicator.kind === 'error' ? (
                    <span className="rail-badge rail-badge-err">!</span>
                  ) : null}
                </button>
              );
            })}

            <button
              type="button"
              className="nav-rail-btn is-add"
              aria-label={tx('addHostOrSession')}
              onClick={(e) => openAddMenu(e.currentTarget)}
              onMouseEnter={(e) => showTip(e.currentTarget, tx('addHostOrSession'))}
              onMouseLeave={hideTip}
              onBlur={hideTip}
            >
              <Icon name="plus" size={16} />
            </button>
          </div>

          <div className="nav-rail-foot">
            <button
              type="button"
              className={`nav-rail-btn nav-rail-settings ${inSettings ? 'active' : ''}`}
              aria-label={tx('preferencesAppearanceLanguageNotificationsProxy')}
              onClick={toggleSettings}
              onMouseEnter={(e) => showTip(e.currentTarget, tx('preferencesAppearanceLanguageNotificationsProxy'))}
              onMouseLeave={hideTip}
              onBlur={hideTip}
            >
              <Icon name="settings" size={16} />
            </button>
          </div>
        </nav>

        <div className="side-drawer">
          <div
            className="side-resizer hide-mobile"
            title={tx('dragToResizeDoubleClick')}
            onPointerDown={dragSide}
            onDoubleClick={() => (setSideW(SIDE_DEFAULT), lsSet('side-w', SIDE_DEFAULT))}
          />
          <div className={`side-stage ${inSettings ? 'is-settings' : ''}`}>
            <div className="side-pane side-pane-main" aria-hidden={inSettings} inert={inSettings}>
              {scope.kind === 'bots' ? (
                <BotsDrawerPane
                  filter={filter}
                  onFilterChange={setFilter}
                  onSearchMessages={searchMessages}
                  onOpenPalette={() => setState({ palette: true })}
                  modKey={MOD}
                />
              ) : scope.kind === 'host' && activeHostEntry ? (
                <HostScopePane
                  h={activeHostEntry}
                  filter={filter}
                  onFilterChange={setFilter}
                  onSearchMessages={searchMessages}
                  statusTab={statusTab}
                  onStatusTabChange={setStatusTab}
                />
              ) : (
                <HomeInboxPane
                  filter={filter}
                  onFilterChange={setFilter}
                  onSearchMessages={searchMessages}
                  onOpenFromInbox={openFromInbox}
                  activeInboxKey={triageState.activeKey ?? inboxActiveKey}
                />
              )}
            </div>
            <div className="side-pane side-pane-settings" aria-hidden={!inSettings} inert={!inSettings}>
              <SettingsSidebarPane active={inSettings} attn={totalAttn} />
            </div>
          </div>
        </div>
      </aside>

      {tip &&
        createPortal(
          <div className="rail-tooltip" style={{ left: tip.x, top: tip.y }} role="tooltip">
            <div className="rail-tooltip-title">{tip.title}</div>
            {tip.sub && <div className="rail-tooltip-sub">{tip.sub}</div>}
          </div>,
          document.body,
        )}
    </>
  );
}
