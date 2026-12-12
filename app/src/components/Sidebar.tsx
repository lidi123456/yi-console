import { useEffect, useMemo, useState } from 'react';
import { useBack } from '../back';
import { getT, trErr, useLang } from '../i18n';
import { hubCall, rpc } from '../transport';
import { errorToast, isSettingsView, leaveSettings, navigate, openCliImportModal, openNewSession, openSettings, setState, toast, useStore, type HostEntry } from '../store';
import { setNotesFocusRail, useNotesState } from '../notes';
import { isHostSession, isSideChatSession, normDirPath, sessionAcpAgent, sessionProjectDir, type SessionInfo } from '../types';
import { basename, clock, fuzzyScore, lsGet, lsSet } from '../util';
import { openMenu, type MenuItem } from './Overlay';
import { writeClipboard } from '../clipboard';
import { isLocalBrowserHost, resolveBrowserEngine } from '../browserEngine';
import { openBrowserProfileModal } from './BrowserProfileModal';
import { openWorktreeSpaceModal } from './WorktreeSpaceModal';
import { NATIVE_WEB } from './NativeWeb';
import { deleteDirSessions, openTerminal, renameSession, sessionMenu } from './SessionActions';
import { sideChatTitle } from '../sideChat';
import { Icon, StatusSpinner, ToolBadge } from './Icon';
import { MOD } from './Palette';
import { BotsSections } from './BotsSection';
import { SettingsSidebarPane } from './settings/SettingsSidebar';
import { countAttentionSessions, sideActiveStatus, unseenTurn, useSeenVersion } from '../overview';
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

export { sessionStatusClass };

const tx = getT('sidebar');

const SIDE_MIN = 244;
const SIDE_MAX = 480;
const clampSide = (w: number) => Math.round(Math.max(SIDE_MIN, Math.min(SIDE_MAX, Number(w) || SIDE_MIN)));

function StatusDot({ s }: { s?: string }) {
  return <span className={`dot dot-${s ?? 'disconnected'}`} />;
}

function hostIcon(kind: string) {
  return kind === 'local' ? 'laptop' : kind === 'relay' || kind === 'proxy' ? 'cloud' : 'server';
}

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

function SessionRow({
  hostId,
  s,
  active,
  showDir,
  hideWorktreeSub,
  sides,
  now,
}: {
  hostId: string;
  s: SessionInfo;
  active: boolean;
  showDir?: boolean;
  /** Suppress the green branch subtitle when already nested inside a `.wt-group` branch card. */
  hideWorktreeSub?: boolean;
  sides?: SessionInfo[];
  now: number;
}) {
  const cls = sessionStatusClass(s);
  const hostKind = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.config.kind);
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const acpAgent = s.tool === 'acp' ? sessionAcpAgent(s, acpAgents) : undefined;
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
  // Show actionable states (approval, running, error, auto-resume) and unread completions; otherwise show the time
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
        <ToolBadge tool={s.tool} size={16} label={acpAgent?.name || s.acpAgentName} color={acpAgent?.color} />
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
        {s.title || tx('newSession')}
        {showDir && (
          <span className="row-dir">
            {' '}
            · {s.tool === 'browser' ? s.browser?.profileName || '' : basename(sessionProjectDir(s))}
          </span>
        )}
      </span>
      <span className="row-end">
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
      : `${s.title || tx('newSession')}\n${s.cwd}\n${mainStateLabel}${s.mode === 'terminal' ? tx('terminalMode') : ''}${s.mode === 'terminal' && cls !== 'off' && cls !== 'err' ? tx('notStoppedAutomaticallyStopThe') : ''}${sideTip ? `\n${sideTip}` : ''}`;
  return (
    <div className={`session-row-wrap ${active ? 'active' : ''} ${showWtLine ? 'has-wt' : ''}`}>
      <button
        className={`session-row s-${cls} ${active ? 'active' : ''} ${unread ? 'is-unread' : ''} ${showWtLine ? 'row-wt' : ''}`}
        onClick={() => navigate({ kind: 'session', hostId, sessionId: s.id })}
        onContextMenu={(e) => openMenu(e, sessionMenu(hostId, s))}
        onKeyDown={(e) => {
          if (e.key === 'F2') {
            e.preventDefault();
            renameSession(hostId, s);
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
      </button>
      <div className="row-actions">
        <button className={`row-act ${s.pinned ? 'on' : ''}`} title={s.pinned ? tx('unpin') : tx('pin')} onClick={() => pin(hostId, s)}>
          <Icon name="pin" size={13} />
        </button>
        <button
          className="row-act"
          title={tx('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, sessionMenu(hostId, s));
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
    </div>
  );
}

/** Sidebar preferences (this device only): layout and how many idle days before a session goes under "Earlier" */
export type SideLayout = 'project' | 'time';
export type SidePrefs = { layout: SideLayout; staleDays: number };
/** 0 = never collapse */
export const STALE_OPTIONS = [1, 3, 7, 14, 30, 0];
const SIDE_EVENT = 'yi-console:side-prefs';

export function sidePrefs(): SidePrefs {
  const p = lsGet<Partial<SidePrefs>>('side-prefs', {});
  return {
    layout: p.layout === 'time' ? 'time' : 'project',
    staleDays: STALE_OPTIONS.includes(p.staleDays as number) ? (p.staleDays as number) : 3,
  };
}

export function setSidePrefs(patch: Partial<SidePrefs>) {
  lsSet('side-prefs', { ...sidePrefs(), ...patch });
  window.dispatchEvent(new Event(SIDE_EVENT));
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

/** Re-evaluate "Earlier" every 10 minutes, so sessions cross the threshold even when the list doesn't change */
function useSlowClock() {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 600_000);
    return () => clearInterval(t);
  }, []);
  return now;
}

/** Context menu for directory rows in the sidebar */
function dirMenu(hostId: string, cwd: string, connected: boolean): (MenuItem | '-')[] {
  return [
    { label: tx('searchHistoryInDirectory'), icon: 'history', disabled: !connected, run: () => openCliImportModal(hostId, cwd) },
    { label: tx('newSessionInDirectory'), icon: 'plus', disabled: !connected, run: () => openNewSession({ hostId, cwd }) },
    { label: tx('browseDirectory'), icon: 'folder', disabled: !connected, run: () => navigate({ kind: 'files', hostId, path: cwd }) },
    { label: tx('openTerminalInDirectory'), icon: 'terminal', disabled: !connected, run: () => openTerminal(hostId, cwd) },
    { label: tx('manageWorktreeSpace'), icon: 'git-worktree', disabled: !connected, run: () => openWorktreeSpaceModal(hostId) },
    { label: tx('copyPath'), icon: 'copy', run: () => writeClipboard(cwd).then(() => toast(tx('pathCopied'))) },
    '-',
    { label: tx('deleteAllSessionsInDirectory'), icon: 'trash', danger: true, disabled: !connected, run: () => deleteDirSessions(hostId, cwd) },
  ];
}

/** The "…" menu and context menu of host rows: the buttons that used to sit under the host are all here now */
function hostMenu(h: HostEntry, connect: () => void): (MenuItem | '-')[] {
  const id = h.config.id;
  const connected = h.status.status === 'connected';
  if (!connected) {
    return [
      { label: tx('connect'), icon: 'power', run: connect },
      { label: tx('editHost'), icon: 'edit', run: () => openSettings({ section: 'connect', hostId: id }) },
    ];
  }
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
    '-',
    { label: tx('hostSettings'), icon: 'settings', run: () => openSettings({ section: 'sessions', hostId: id }) },
    ...(h.config.kind !== 'local'
      ? [{ label: tx('disconnect'), icon: 'power', run: () => hubCall('hosts.disconnect', { id }).catch(errorToast) }]
      : []),
  ];
}

/** Sessions idle past the threshold at the end of a directory (or of the flat time list): folded behind a muted
 *  "Show more (N)" row aligned with the titles, which turns into "Show less" at the end once expanded (as in Codex / ChatGPT).
 *  The open session always stays visible */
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
}) {
  if (old.length === 0) return null;
  const rows = open ? old : old.filter(isActive);
  return (
    <>
      {rows.map((s) => (
        <SessionRow key={s.id} hostId={hostId} s={s} active={isActive(s)} showDir={showDir} sides={sideByParent.get(s.id)} now={now} />
      ))}
      <button
        className="old-toggle"
        title={
          open
            ? tx('hideSessionsIdleForA')
            : tx('moreSessionsIdleForA', { length: old.length })
        }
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

/** Sessions listed under a host: ordinary top-level sessions (not sub-agents/terminals, not Bot or task sessions) */
const listed = isHostSession;

function HostBlock({ h, filter }: { h: HostEntry; filter: string }) {
  const id = h.config.id;
  const sessions = useStore((s) => s.sessions[id]);
  const view = useStore((s) => s.view);
  const seenV = useSeenVersion();
  const [collapsed, setCollapsed] = useState<boolean>(() => lsGet(`collapse-${id}`, false));
  // Directories whose "Earlier" list is expanded ('' = the flat list in time layout); not remembered
  const [showOld, setShowOld] = useState<string[]>([]);
  const toggleOld = (k: string) => setShowOld((v) => (v.includes(k) ? v.filter((x) => x !== k) : [...v, k]));
  const { layout, staleDays } = useSidePrefs();
  const now = useSlowClock();
  // Collapsed project directories and Web Browser group, remembered locally per host
  const [folded, setFolded] = useState<string[]>(() => lsGet(`fold-dirs-${id}`, []));
  const [foldedWt, setFoldedWt] = useState<string[]>(() => lsGet(`fold-wt-${id}`, []));
  const toggleWtFold = (k: string) => {
    const next = foldedWt.includes(k) ? foldedWt.filter((x) => x !== k) : [...foldedWt, k];
    lsSet(`fold-wt-${id}`, next);
    setFoldedWt(next);
  };
  const [foldWeb, setFoldWeb] = useState<boolean>(() => lsGet(`fold-web-${id}`, false));
  const toggleFoldWeb = () => {
    const next = !foldWeb;
    lsSet(`fold-web-${id}`, next);
    setFoldWeb(next);
  };
  const fold = (cwd: string) => {
    const next = folded.includes(cwd) ? folded.filter((x) => x !== cwd) : [...folded, cwd];
    lsSet(`fold-dirs-${id}`, next);
    setFolded(next);
  };
  const setAllFolded = (next: string[]) => {
    lsSet(`fold-dirs-${id}`, next);
    setFolded(next);
  };
  const connected = h.status.status === 'connected';

  const q = filter.trim();
  const { pinned, browsers, groups, flat, matched, sideByParent } = useMemo(() => {
    const sideByParent = new Map<string, SessionInfo[]>();
    for (const s of sessions ?? []) {
      if (!isSideChatSession(s)) continue;
      let list = sideByParent.get(s.parentId!);
      if (!list) sideByParent.set(s.parentId!, (list = []));
      list.push(s);
    }
    const all = (sessions ?? []).filter(
      (s) =>
        listed(s) &&
        (!q ||
          fuzzyScore(
            `${s.title} ${sessionProjectDir(s)} ${s.worktree?.branch ?? ''} ${s.browser?.profileName ?? ''} ${(s.browser?.tabs ?? []).map((t) => `${t.title} ${t.url}`).join(' ')}`,
            q,
          ) >= 0),
    );
    const pinned = all.filter((s) => s.pinned);
    const rest = all.filter((s) => !s.pinned);
    const browsers = rest.filter((s) => s.tool === 'browser');
    const nonBrowserRest = rest.filter((s) => s.tool !== 'browser');
    // Only ended sessions idle past the threshold; never while searching, unread, or while a side chat is active/unread
    const staleMs = staleDays * 86400_000;
    const isOld = (s: SessionInfo) =>
      !q &&
      staleMs > 0 &&
      (s.status === 'exited' || s.status === 'error') &&
      now - s.updatedAt > staleMs &&
      !isSessionUnread(s, { unseen: unseenTurn(id, s), active: false }) &&
      summarizeActiveSides(id, sideByParent.get(s.id), now).cls === null;
    const split = (list: SessionInfo[]) => ({ recent: list.filter((s) => !isOld(s)), old: list.filter(isOld) });
    // Sessions arrive newest first, so directories with only old sessions naturally end up at the bottom
    const m = new Map<string, SessionInfo[]>();
    for (const s of nonBrowserRest) {
      const dir = sessionProjectDir(s);
      if (!m.has(dir)) m.set(dir, []);
      m.get(dir)!.push(s);
    }
    const groups = [...m.entries()].map(([cwd, list]) => ({ cwd, list, ...split(list) }));
    return { pinned, browsers, groups, flat: split(rest), matched: all.length, sideByParent };
    // seenV: summarizeActiveSides reads unseen turn state for side chats
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id, sessions, q, staleDays, now, seenV]);

  const isActive = (s: SessionInfo) => view.kind === 'session' && view.hostId === id && view.sessionId === s.id;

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

  const allFolded = groups.length > 0 && groups.every((g) => folded.includes(g.cwd));
  const hostSessions = (sessions ?? []).filter(listed);
  const total = hostSessions.length;
  const hostSum = summarizeGroup(hostSessions);

  const toggle = () => {
    lsSet(`collapse-${id}`, !collapsed);
    setCollapsed(!collapsed);
  };

  const connect = async () => {
    try {
      await hubCall('hosts.connect', { id });
    } catch (e) {
      errorToast(e);
      navigate({ kind: 'hosts', editId: id });
    }
  };

  if (q && matched === 0) return null;
  return (
    <div className="host-block">
      <div
        className={`host-head ${connected ? '' : 'off'}`}
        onContextMenu={(e) => openMenu(e, hostMenu(h, connect))}
      >
        <button
          className="host-name"
          onClick={toggle}
          title={
            collapsed
              ? tx('hostTooltipExpand', { name: h.config.name, status: hostStatusLabel(h.status.status) })
              : tx('hostTooltipCollapse', { name: h.config.name, status: hostStatusLabel(h.status.status) })
          }
        >
          <span className="host-icon">
            <Icon name={hostIcon(h.config.kind)} size={13} />
            <StatusDot s={h.status.status} />
          </span>
          <span className="truncate">{h.config.name}</span>
          {collapsed && !q && (
            <span className="project-count">
              {total}
              {hostSum && <GroupSummaryMark kind={hostSum} />}
            </span>
          )}
          <span className={`chev ${collapsed ? '' : 'open'}`}>
            <Icon name="chevron" size={12} />
          </span>
        </button>
        {/* Fold / unfold every directory at once (by-directory layout only): folds all while any is open */}
        {layout === 'project' && !collapsed && !q && groups.length > 1 && (
          <button
            className="host-act"
            title={allFolded ? tx('expandAllDirectories') : tx('collapseAllDirectories')}
            onClick={() => setAllFolded(allFolded ? [] : groups.map((g) => g.cwd))}
          >
            <Icon name={allFolded ? 'unfold-all' : 'fold-all'} size={14} />
          </button>
        )}
        {/* Layout switch sits in the header for one-click toggling; the icon shows the layout a click switches to */}
        <button
          className="host-act"
          title={layout === 'time' ? tx('groupByDirectory') : tx('sortByTime')}
          onClick={() => setSidePrefs({ layout: layout === 'time' ? 'project' : 'time' })}
        >
          <Icon name={layout === 'time' ? 'folder' : 'clock'} size={14} />
        </button>
        {connected ? (
          <button className="host-act" title={tx('newSession2')} onClick={() => openNewSession({ hostId: id })}>
            <Icon name="plus" size={15} />
          </button>
        ) : (
          <button className="host-connect" onClick={connect}>
            {tx('connect')}
          </button>
        )}
        <button
          className="host-act"
          title={tx('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, hostMenu(h, connect));
          }}
        >
          <Icon name="more" size={15} />
        </button>
      </div>
      {(!collapsed || q) && (
        <div className="host-body">
          {!connected && h.status.status === 'error' && (
            <div className="host-error" onClick={() => navigate({ kind: 'hosts', editId: id })}>
              {trErr(h.status.error?.replace(/^[A-Z_]+:/, '') ?? '', h.status.errorDetail)}
            </div>
          )}
          {pinned.length > 0 && (
            <div className="project">
              <div className="project-name">{tx('pinned')}</div>
              {pinned.map((s) => (
                <SessionRow key={s.id} hostId={id} s={s} active={isActive(s)} showDir sides={sideByParent.get(s.id)} now={now} />
              ))}
            </div>
          )}
          {layout === 'time' ? (
            <div className="project">
              {pinned.length > 0 && flat.recent.length + flat.old.length > 0 && <div className="project-name">{tx('recent')}</div>}
              {flat.recent.map((s) => (
                <SessionRow key={s.id} hostId={id} s={s} active={isActive(s)} showDir sides={sideByParent.get(s.id)} now={now} />
              ))}
              <OldList k="" old={flat.old} open={showOld.includes('')} onToggle={toggleOld} showDir hostId={id} isActive={isActive} sideByParent={sideByParent} now={now} />
            </div>
          ) : (
            <>
              {(q ? browsers.length > 0 : connected || browsers.length > 0) && (() => {
                const isWebFolded = !q && foldWeb;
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
                        {browsers.length > 0 && (
                          <span className="project-count">{browsers.length}</span>
                        )}
                      </button>
                    </div>
                    {isWebFolded
                      ? browsers.filter(isActive).map((s) => (
                          <SessionRow key={s.id} hostId={id} s={s} active sides={sideByParent.get(s.id)} now={now} />
                        ))
                      : browsers.map((s) => (
                          <SessionRow key={s.id} hostId={id} s={s} active={isActive(s)} sides={sideByParent.get(s.id)} now={now} />
                        ))}
                  </div>
                );
              })()}
              {groups.map(({ cwd, list, recent, old }) => {
              // Expand everything while searching; when collapsed, still show the currently open session
              const isFolded = !q && folded.includes(cwd);
              const sum = summarizeGroup(list);
              return (
                <div className="project dir-group" key={cwd}>
                  <div className="project-head">
                    <button
                      className={`project-add ${connected ? '' : 'hidden'}`}
                      title={tx('newSessionIn', { v: basename(cwd) })}
                      onClick={() => openNewSession({ hostId: id, cwd })}
                    >
                      <Icon name="plus" size={13} />
                    </button>
                    <button
                      className="project-name project-toggle"
                      title={isFolded ? tx('dirTooltipExpand', { cwd }) : tx('dirTooltipCollapse', { cwd })}
                      onClick={() => fold(cwd)}
                      onContextMenu={(e) => openMenu(e, dirMenu(id, cwd, connected))}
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
                    </button>
                  </div>
                  {isFolded ? (
                    list.filter(isActive).map((s) => <SessionRow key={s.id} hostId={id} s={s} active sides={sideByParent.get(s.id)} now={now} />)
                  ) : (
                    <>
                      {(() => {
                        // Auto-group >=2 sessions sharing the same managed worktree branch & cwd into a collapsible worktree card
                        const wtCounts = new Map<string, SessionInfo[]>();
                        for (const s of recent) {
                          if (!s.worktree?.branch) continue;
                          const wk = `${normDirPath(s.cwd)}::${s.worktree.branch}`;
                          const arr = wtCounts.get(wk) ?? [];
                          arr.push(s);
                          wtCounts.set(wk, arr);
                        }
                        const renderedWt = new Set<string>();
                        return recent.map((s) => {
                          const wk = s.worktree?.branch ? `${normDirPath(s.cwd)}::${s.worktree.branch}` : '';
                          const members = wk ? wtCounts.get(wk) : undefined;
                          if (!members || members.length < 2) {
                            return <SessionRow key={s.id} hostId={id} s={s} active={isActive(s)} sides={sideByParent.get(s.id)} now={now} />;
                          }
                          if (renderedWt.has(wk)) return null;
                          renderedWt.add(wk);
                          const wtCollapsed = !q && foldedWt.includes(wk);
                          const wtSum = summarizeGroup(members);
                          const wtKeyNorm = normDirPath(s.cwd);
                          const liveTerms = (sessions ?? []).filter(
                            (x) =>
                              x.tool === 'shell' &&
                              x.status !== 'exited' &&
                              !!x.workspaceDir &&
                              normDirPath(x.workspaceDir) === wtKeyNorm,
                          ).length;
                          return (
                            <div className="wt-group" key={`wt-${wk}`}>
                              <div className="wt-group-head">
                                <button
                                  type="button"
                                  className="wt-group-toggle"
                                  onClick={() => toggleWtFold(wk)}
                                  onContextMenu={(e) =>
                                    openMenu(e, [
                                      {
                                        label: tx('newSessionInBranch', { branch: s.worktree!.branch }),
                                        icon: 'plus',
                                        disabled: !connected,
                                        run: () => openNewSession({ hostId: id, cwd: s.cwd }),
                                      },
                                      {
                                        label: tx('manageWorktreeSpace'),
                                        icon: 'git-worktree',
                                        disabled: !connected,
                                        run: () => openWorktreeSpaceModal(id),
                                      },
                                    ])
                                  }
                                  title={`${s.worktree!.branch} · ${s.cwd}`}
                                >
                                  <span className={`chev ${wtCollapsed ? '' : 'open'}`}>
                                    <Icon name="chevron" size={10} />
                                  </span>
                                  <Icon name="git-branch" size={11} />
                                  <span className="wt-group-branch truncate">{s.worktree!.branch}</span>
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
                                </button>
                                <button
                                  type="button"
                                  className={`wt-group-add ${connected ? '' : 'hidden'}`}
                                  title={tx('newSessionInBranch', { branch: s.worktree!.branch })}
                                  onClick={() => openNewSession({ hostId: id, cwd: s.cwd })}
                                >
                                  <Icon name="plus" size={11} />
                                </button>
                              </div>
                              <div className="wt-group-body">
                                {(wtCollapsed ? members.filter(isActive) : members).map((m) => (
                                  <SessionRow
                                    key={m.id}
                                    hostId={id}
                                    s={m}
                                    active={isActive(m)}
                                    hideWorktreeSub
                                    sides={sideByParent.get(m.id)}
                                    now={now}
                                  />
                                ))}
                              </div>
                            </div>
                          );
                        });
                      })()}
                      <OldList k={cwd} old={old} open={showOld.includes(cwd)} onToggle={toggleOld} hostId={id} isActive={isActive} sideByParent={sideByParent} now={now} />
                    </>
                  )}
                </div>
              );
            })}
            </>
          )}
          {connected && sessions && !sessions.some(listed) && (
            <div className="muted small pad-x">
              {tx('noSessionsYetClickTo')}{' '}
              <button type="button" className="link-btn" onClick={() => navigate({ kind: 'history', hostId: id })}>
                {tx('importExternalHistoryLink')}
              </button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

function SidebarNotesNav({ active }: { active: boolean }) {
  useLang();
  const tn = getT('notes');
  const activeTodos = useNotesState((s) => s.bootstrap?.activeTodos ?? 0);
  return (
    <button
      className={`nav-item ${active ? 'active' : ''}`}
      onClick={() => navigate({ kind: 'notes' })}
    >
      <Icon name="note" size={15} /> <span className="nav-label">{tn('notes')}</span>
      {activeTodos > 0 && <span className="pill nav-count">{activeTodos}</span>}
    </button>
  );
}

export function Sidebar() {
  const hosts = useStore((s) => s.hosts);
  const view = useStore((s) => s.view);
  const inSettings = isSettingsView(view);
  const open = useStore((s) => s.sidebarOpen);
  const notesFocusRail = useNotesState((s) => s.focusRail);
  const activeTodos = useNotesState((s) => s.bootstrap?.activeTodos ?? 0);
  const tn = getT('notes');
  const railActive = view.kind === 'notes' && notesFocusRail && !inSettings;
  useBack(open, () => setState({ sidebarOpen: false }));
  // Same rule as the overview's "Needs you" column: top-level host sessions plus valid side chats
  const attn = useStore((s) =>
    countAttentionSessions(
      s.sessions,
      s.hosts.map((h) => h.config.id),
    ),
  );
  const transport = useStore((s) => s.transport);
  const [filter, setFilter] = useState('');
  // The filter box is also the entry to message search: Enter or clicking the row below goes to "Search messages"
  const searchMessages = () => navigate({ kind: 'search', q: filter.trim() || undefined });
  // Width is adjustable by dragging the right edge: default is also the minimum 244px, max 480px, double-click the edge to reset; remembered per device
  const [sideW, setSideW] = useState(() => clampSide(lsGet<number>('side-w', SIDE_MIN)));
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
  return (
    <>
      <div className={`scrim ${open ? 'show' : ''}`} onClick={() => setState({ sidebarOpen: false })} />
      <aside
        className={`sidebar ${inSettings ? 'ss-sidebar' : ''} ${railActive ? 'is-focus-rail' : ''} ${open ? 'open' : ''}`}
        style={{ '--side-w': `${sideW}px` } as React.CSSProperties}
      >
        {railActive && (
          <div className="side-rail hide-mobile" aria-label={tn('notes')}>
            <div className="side-rail-top">
              <button
                type="button"
                className="side-rail-btn"
                title={attn > 0 ? tx('sessionsNeedYou', { n: attn }) : tx('overview')}
                aria-label={tx('overview')}
                onClick={() => navigate({ kind: 'home' })}
              >
                <Icon name="home" size={17} />
                {attn > 0 && <span className="side-rail-dot" />}
              </button>
              <button
                type="button"
                className="side-rail-btn active"
                title={tn('notes')}
                aria-label={tn('notes')}
                onClick={() => navigate({ kind: 'notes' })}
              >
                <Icon name="note" size={17} />
                {activeTodos > 0 && <span className="side-rail-badge">{activeTodos > 9 ? '9+' : activeTodos}</span>}
              </button>
              <button
                type="button"
                className="side-rail-btn"
                title={tx('newSession3')}
                aria-label={tx('newSession3')}
                onClick={() => openNewSession({})}
              >
                <Icon name="edit" size={16} />
              </button>
              <button
                type="button"
                className="side-rail-btn"
                title={tx('commandPaletteJumpToSession')}
                aria-label={tx('commandPaletteJumpToSession')}
                onClick={() => setState({ palette: true })}
              >
                <Icon name="search" size={16} />
              </button>
            </div>
            <div className="side-rail-foot">
              <button
                type="button"
                className="side-rail-btn"
                title={tn('focusRailExpand')}
                aria-label={tn('focusRailExpand')}
                onClick={() => setNotesFocusRail(false)}
              >
                <Icon name="sidebar" size={16} />
              </button>
              <button
                type="button"
                className="side-rail-btn"
                title={tx('preferencesAppearanceLanguageNotificationsProxy')}
                aria-label={tx('preferencesAppearanceLanguageNotificationsProxy')}
                onClick={() => openSettings({ section: 'appearance' })}
              >
                <Icon name="settings" size={16} />
              </button>
            </div>
          </div>
        )}
        <div
          className="side-resizer hide-mobile"
          title={tx('dragToResizeDoubleClick')}
          onPointerDown={dragSide}
          onDoubleClick={() => (setSideW(SIDE_MIN), lsSet('side-w', SIDE_MIN))}
        />
        <div className={`side-stage ${inSettings ? 'is-settings' : ''}`}>
          <div className="side-pane side-pane-main" aria-hidden={inSettings} inert={inSettings}>
            <div className="side-top">
              <button
                className={`nav-item ${view.kind === 'new' ? 'active' : ''}`}
                onClick={() => openNewSession({})}
              >
                <Icon name="edit" size={15} /> {tx('newSession3')}
              </button>
              <button
                className={`nav-item ${view.kind === 'home' ? 'active' : ''}`}
                title={attn > 0 ? tx('sessionsNeedYou', { n: attn }) : ''}
                onClick={() => navigate({ kind: 'home' })}
              >
                <Icon name="home" size={15} /> <span className="nav-label">{tx('overview')}</span>
                {attn > 0 && <span className="pill pill-attn nav-count">{attn}</span>}
              </button>
              <SidebarNotesNav active={view.kind === 'notes'} />
            </div>
            <div className="side-search">
              <Icon name="search" size={14} />
              <input
                value={filter}
                placeholder={tx('searchSessionsMessages')}
                onChange={(e) => setFilter(e.target.value)}
                onKeyDown={(e) => {
                  if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                  if (e.key === 'Escape') setFilter('');
                  if (e.key === 'Enter' && filter.trim()) searchMessages();
                }}
              />
              {filter ? (
                <button className="icon-btn" title={tx('clear')} onClick={() => setFilter('')}>
                  <Icon name="x" size={13} />
                </button>
              ) : (
                <button
                  className="kbd-btn hide-mobile"
                  title={tx('commandPaletteJumpToSession')}
                  onClick={() => setState({ palette: true })}
                >
                  {MOD === '⌘' ? '⌘K' : `${MOD}+K`}
                </button>
              )}
            </div>
            {filter.trim() && (
              <button className={`nav-item search-msgs ${view.kind === 'search' ? 'active' : ''}`} onClick={searchMessages}>
                <Icon name="search" size={14} />
                <span className="truncate">{tx('searchMessagesFor', { v: filter.trim() })}</span>
                <span className="kbd-hint">Enter</span>
              </button>
            )}
            <div className="hosts-scroll">
              <BotsSections filter={filter} />
              {hosts.map((h) => (
                <HostBlock key={h.config.id} h={h} filter={filter} />
              ))}
              {!filter && (
                <button
                  className={`add-host ${inSettings ? 'active' : ''}`}
                  onClick={() => openSettings({ section: 'connect', addKind: 'ssh' })}
                >
                  <Icon name="plus" size={13} /> {tx('addManageHosts')}
                </button>
              )}
            </div>
          </div>
          <div className="side-pane side-pane-settings" aria-hidden={!inSettings} inert={!inSettings}>
            <SettingsSidebarPane active={inSettings} attn={attn} />
          </div>
        </div>
        <div className="sidebar-foot">
          <div className="brand">
            <img src="/icon.svg" alt="" width={20} height={20} />
            <span className="truncate">Yi Console</span>
            {transport === 'closed' && <span className="pill pill-err">{tx('offline')}</span>}
          </div>
          <button
            className={`icon-btn ${inSettings ? 'active' : ''}`}
            title={tx('preferencesAppearanceLanguageNotificationsProxy')}
            onClick={() => (inSettings ? leaveSettings() : openSettings({ section: 'appearance' }))}
          >
            <Icon name="settings" size={16} />
          </button>
        </div>
      </aside>
    </>
  );
}
