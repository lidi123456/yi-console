import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { hubCall } from '../transport';
import {
  errorToast,
  isSettingsView,
  leaveSettings,
  navigate,
  openNewSession,
  openSettings,
  setState,
  stripSessionJump,
  useStore,
  type HostEntry,
  type View,
} from '../store';
import { useNotesState } from '../notes';
import { useBots } from '../bots';
import { isHostSession, type SessionInfo } from '../types';
import { lsGet, lsSet } from '../util';
import { openMenu } from './Overlay';
import { openWorktreeSpaceModal } from './WorktreeSpaceModal';
import { Icon, StatusSpinner } from './Icon';
import { MOD } from './Palette';
import { botDot, BotsDrawerPane, needsYouCount } from './BotsSection';
import { SettingsSidebarPane } from './settings/SettingsSidebar';
import { countAttentionSessions, unseenTurn, useSeenVersion } from '../overview';
import {
  consumeHomeInboxTriage,
  exitHomeInboxTriage,
  markHomeInboxTriage,
  useHomeTriage,
} from '../homeQuick';
import { sessionStatusClass } from '../sidebarStatus';
import {
  buildHostMonograms,
  hostMonogram,
  hostToneIndex,
  pickHostDefaultSession,
  resolveHostRailIndicator,
  summarizeHostForRail,
  type HostStatusFilter,
  type InboxItem,
  type RailScope,
} from '../sidebarRail';
import { SIDE_DEFAULT, clampSide, hostMetaSubtitle } from './sidebar/helpers';
import { hostMenu } from './sidebar/menus';
import { useSlowClock } from './sidebar/prefs';
import { SessionRow, type SessionRowProps } from './sidebar/rows';
import { HostScopePane } from './sidebar/HostScopePane';
import { HomeInboxPane } from './sidebar/HomeInboxPane';

export { sessionStatusClass };
export {
  STALE_OPTIONS,
  setSidePrefs,
  setSideSort,
  sidePrefs,
  useSidePrefs,
  type SideLayout,
  type SidePrefs,
  type SideSort,
} from './sidebar/prefs';

const tx = getT('sidebar');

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

function renderWorktreeTermPill(liveTerms: number) {
  return liveTerms > 0 ? (
    <span className="wt-term-pill">
      <Icon name="terminal" size={10} />
      {liveTerms}
    </span>
  ) : null;
}

function renderWorktreeMemberRow(props: Omit<SessionRowProps, 'hideWorktreeSub'>) {
  return <SessionRow key={props.s.id} {...props} hideWorktreeSub />;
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
  const searchMessagesRow = <SearchMessagesRow q={filter.trim()} active={view.kind === 'search'} onClick={searchMessages} />;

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
                  searchMessagesRow={searchMessagesRow}
                  onOpenWorktreeSpace={openWorktreeSpaceModal}
                  renderWorktreeTermPill={renderWorktreeTermPill}
                  renderWorktreeMemberRow={renderWorktreeMemberRow}
                />
              ) : (
                <HomeInboxPane
                  filter={filter}
                  onFilterChange={setFilter}
                  onSearchMessages={searchMessages}
                  onOpenFromInbox={openFromInbox}
                  activeInboxKey={triageState.activeKey ?? inboxActiveKey}
                  searchMessagesRow={searchMessagesRow}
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
