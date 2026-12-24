import { useMemo, type ReactNode } from 'react';
import { getT, useLang } from '../../i18n';
import { navigate, openNewSession, setState, useStore } from '../../store';
import { useBots } from '../../bots';
import {
  HighlightText,
  buildCrossHostMessageMatches,
  useSessionContentSearch,
} from '../../sessionContentSearch';
import { isHostSession, isSideChatSession, resolveSessionBadge, sessionProjectDir } from '../../types';
import { basename, clock, fuzzyScore } from '../../util';
import { openMenu } from '../Overlay';
import { sessionMenu, sideSessionMenu } from '../SessionActions';
import { sideChatTitle } from '../../sideChat';
import { Icon, StatusSpinner, ToolBadge } from '../Icon';
import { MOD } from '../Palette';
import { botDot, botMenu, needsYouCount } from '../BotsSection';
import { BotAvatar } from '../BotAvatar';
import { unseenTurn, useSeenVersion } from '../../overview';
import {
  collectAccountStats,
  openQuickAccounts,
  openQuickUsageStats,
  openQuotaDialog,
} from '../../homeQuick';
import { resolveMainStatus } from '../../sidebarStatus';
import {
  buildHostMonograms,
  buildInboxBuckets,
  hostMonogram,
  hostToneIndex,
  type InboxBotCandidate,
  type InboxItem,
} from '../../sidebarRail';
import { shortAgo } from './helpers';
import { useSlowClock } from './prefs';

const tx = getT('sidebar');
const th = getT('home');

/** Option A Home / Inbox drawer: quick Accounts · Quota · Usage strip + cross-host live triage queue. */
export function HomeInboxPane({
  filter,
  onFilterChange,
  onSearchMessages,
  onOpenFromInbox,
  activeInboxKey,
  searchMessagesRow,
}: {
  filter: string;
  onFilterChange: (v: string) => void;
  onSearchMessages: () => void;
  onOpenFromInbox: (item: InboxItem, seq?: number) => void;
  activeInboxKey: string | null;
  searchMessagesRow: ReactNode;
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

      {searchMessagesRow}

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
