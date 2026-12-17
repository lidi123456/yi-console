import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../i18n';
import { findSideChatParent, markSeen, needsAttention, projKey, unseenTurn, useNow, useSeenVersion } from '../overview';
import { errorToast, navigate, onConsoleConfirmUpdated, openNewSession, useStore } from '../store';
import { rpc } from '../transport';
import { isHostSession, resolveSessionBadge, sessionProjectDir, type PendingConsoleConfirm, type SessionInfo } from '../types';
import { basename, lsGet, lsSet, shortPath, timeAgo } from '../util';
import { collectAccountStats, markHomeInboxTriage, openQuickAccounts, openQuickUsageStats, openQuotaDialog } from '../homeQuick';
import { Icon, ToolBadge } from './Icon';
import { FeedPanel, ProjectPanel, WeekPanel } from './OverviewPanels';
import { openMenu } from './Overlay';
import { sessionMenu, sideSessionMenu } from './SessionActions';
import { BotBoard } from './BotBoard';
import { mergeExternalConfirms, resolveExternalConfirmFlow, type ExtConfirmItem } from './extConfirmState';
import { sideChatTitle } from '../sideChat';
import { useBots } from '../bots';

const t = getT('home');

/** One session referenced by the overview page and its panels */
export interface Item {
  hostId: string;
  hostName: string;
  home?: string;
  s: SessionInfo;
  /** Present when `s` is a hidden side chat / AI review child session */
  parent?: SessionInfo;
}

type Bucket = 'attn' | 'run' | 'review' | 'rest';

function bucketOf(x: Item): Bucket | null {
  const s = x.s;
  if (s.tool === 'files' || s.tool === 'browser') return x.parent ? null : 'rest';
  if (needsAttention(s)) return 'attn';
  if (s.mode !== 'structured') return x.parent ? null : 'rest';
  if (s.status === 'running' || s.status === 'starting' || s.autoResume) return 'run';
  if (unseenTurn(x.hostId, s)) return 'review';
  return x.parent ? null : 'rest';
}

const openItem = (x: Item) => navigate({ kind: 'session', hostId: x.hostId, sessionId: x.s.id });
const openTriageItem = (x: Item) => {
  markHomeInboxTriage(`${x.hostId}::${x.s.id}`);
  openItem(x);
};

/** External MCP confirmation card (outside any interactive session) */
const ExtConfirmCard = memo(function ExtConfirmCard({
  item,
  multi,
  onResolved,
  onReload,
}: {
  item: ExtConfirmItem;
  multi: boolean;
  onResolved: (hostId: string, confirmId: string) => void;
  onReload: () => Promise<void>;
}) {
  useLang();
  const [busy, setBusy] = useState(false);
  const { c } = item;
  const label = c.clientName || c.principalId || t('extMcpConfirmBadge');
  const resolve = async (approve: boolean) => {
    if (busy) return;
    setBusy(true);
    try {
      await resolveExternalConfirmFlow({
        hostId: item.hostId,
        confirmId: c.confirmId,
        approve,
        sendResolve: (hostId, confirmId, ok) => rpc(hostId, 'console.resolveConfirm', { confirmId, approve: ok }),
        onResolved,
        onError: errorToast,
        onReload,
      });
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="ov-card ov-e-attn">
      <div className="ov-card-top">
        <span className="ov-side-tag">
          <Icon name="plug" size={11} />
          {t('extMcpConfirmBadge')}
        </span>
        <div className="min0 grow">
          <div className="ov-card-title">{label}</div>
          <div className="ov-meta">
            <span>{`${c.domain}.${c.action}`}</span>
            {multi && (
              <>
                <span className="ov-sep">·</span>
                <span className="truncate">{item.hostName}</span>
              </>
            )}
            {c.cwd && (
              <>
                <span className="ov-sep">·</span>
                <span className="truncate" title={c.cwd}>
                  {shortPath(c.cwd, item.home)}
                </span>
              </>
            )}
          </div>
        </div>
      </div>
      <div className="ov-ask">
        <span className="muted small">
          {t('wantsApproval')}
          {` · ${timeAgo(c.createdAt)}`}
        </span>
        <code>{c.summary}</code>
      </div>
      <div className="ov-acts">
        <button type="button" className="btn small primary" disabled={busy} onClick={() => void resolve(true)}>
          {t('extMcpApprove')}
        </button>
        <button type="button" className="btn small" disabled={busy} onClick={() => void resolve(false)}>
          {t('extMcpReject')}
        </button>
      </div>
    </div>
  );
});

/** Compact session list shown only when the user clicks a project row in ProjectPanel to inspect it */
function ProjectFilterList({ items, multi }: { items: readonly Item[]; multi: boolean }) {
  const hosts = useStore((s) => s.hosts);
  if (items.length === 0) return null;
  return (
    <div className="ov-proj-hits">
      {items.map((x) => {
        const hostHello = hosts.find((h) => h.config.id === x.hostId)?.status.hello;
        const badge = resolveSessionBadge(x.s, hostHello?.agents, hostHello?.acpAgents);
        const title = x.parent ? sideChatTitle(x.s) : x.s.title || t('newSession');
        return (
          <button
            key={`${x.hostId}::${x.s.id}`}
            type="button"
            className="ov-proj-hit"
            onClick={() => openItem(x)}
            onContextMenu={(e) => openMenu(e, x.parent ? sideSessionMenu(x.hostId, x.s, x.parent) : sessionMenu(x.hostId, x.s))}
          >
            <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
            <span className="truncate">{title}</span>
            {multi && <span className="muted small">{x.hostName}</span>}
            <span className="ov-proj-hit-time">{timeAgo(x.s.updatedAt)}</span>
          </button>
        );
      })}
    </div>
  );
}

export function Home() {
  const [, lang] = useLang();
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const seenV = useSeenVersion();
  const [filter, setFilter] = useState<string | null>(null);
  const hasBots = useBots((s) => Object.values(s.byHost).some((x) => (x.list?.length ?? 0) > 0));
  const [byBot, setByBot] = useState(() => lsGet('yi-console-ov-bots', false));
  const botView = hasBots && byBot;
  const pickView = (v: boolean) => {
    setByBot(v);
    lsSet('yi-console-ov-bots', v);
  };

  const { hostItems, all } = useMemo(() => {
    const hostItems: Item[] = [];
    const all: Item[] = [];
    for (const h of hosts) {
      const home = h.status.hello?.home;
      const list = sessions[h.config.id] ?? [];
      for (const s of list) {
        if (isHostSession(s)) {
          const item: Item = { hostId: h.config.id, hostName: h.config.name, home, s };
          hostItems.push(item);
          all.push(item);
          continue;
        }
        const parent = findSideChatParent(list, s);
        if (parent) {
          all.push({ hostId: h.config.id, hostName: h.config.name, home, s, parent });
        }
      }
    }
    return { hostItems, all };
  }, [hosts, sessions]);

  const { cols, filteredItems } = useMemo(() => {
    const by: Record<Bucket, Item[]> = { attn: [], run: [], review: [], rest: [] };
    const filteredItems: Item[] = [];
    for (const x of all) {
      const dir = sessionProjectDir(x.parent ?? x.s);
      if (filter && projKey(x.hostId, dir) !== filter) continue;
      filteredItems.push(x);
      const b = bucketOf(x);
      if (b) by[b].push(x);
    }
    by.attn.sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    by.review.sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    by.run.sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    by.rest.sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    filteredItems.sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    return { cols: by, filteredItems };
    // seenV triggers recompute when read/unread state changes
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [all, filter, seenV]);

  const now = useNow(cols.run.length ? 30_000 : 300_000);
  const connected = useMemo(() => hosts.filter((h) => h.status.status === 'connected'), [hosts]);
  const [extConfirms, setExtConfirms] = useState<ExtConfirmItem[]>([]);
  const extConfirmSeqRef = useRef(0);

  const reloadExtConfirms = useCallback(async () => {
    const reqSeq = ++extConfirmSeqRef.current;
    const connectedIds = new Set(connected.map((h) => h.config.id));
    const fetchedByHost = new Map<string, ExtConfirmItem[]>();
    await Promise.all(
      connected.map(async (h) => {
        try {
          const list = await rpc<PendingConsoleConfirm[]>(h.config.id, 'console.pendingConfirms', {});
          const items: ExtConfirmItem[] = [];
          for (const c of list ?? []) {
            if (!c.sessionId && c.principalId?.startsWith('ext:')) {
              items.push({ hostId: h.config.id, hostName: h.config.name, home: h.status.hello?.home, c });
            }
          }
          fetchedByHost.set(h.config.id, items);
        } catch {
          // Keep prior entries on transient RPC error
        }
      }),
    );
    if (reqSeq !== extConfirmSeqRef.current) return;
    setExtConfirms((prev) => mergeExternalConfirms(prev, connectedIds, fetchedByHost));
  }, [connected]);

  useEffect(() => {
    void reloadExtConfirms();
    const unsub = onConsoleConfirmUpdated(() => {
      void reloadExtConfirms();
    });
    return () => {
      extConfirmSeqRef.current += 1;
      unsub();
    };
  }, [reloadExtConfirms]);

  const removeExtConfirm = useCallback((hostId: string, confirmId: string) => {
    extConfirmSeqRef.current += 1;
    setExtConfirms((prev) => prev.filter((x) => !(x.hostId === hostId && x.c.confirmId === confirmId)));
  }, []);

  const multi = hosts.length > 1;
  const limited = all.some((x) => x.s.autoResume || x.s.autoResumePaused || (x.s.limitHits ?? 0) > 0);

  const accountStats = useMemo(() => {
    void lang;
    return collectAccountStats(connected);
  }, [connected, lang]);

  const filterName = useMemo(() => {
    if (!filter) return '';
    const x = hostItems.find((i) => projKey(i.hostId, sessionProjectDir(i.s)) === filter);
    const dir = x ? sessionProjectDir(x.s) : '';
    return x ? (multi ? `${basename(dir)} · ${x.hostName}` : basename(dir)) : '';
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [filter, hostItems, multi, lang]);

  return (
    <div className="page ov-page">
      <div className="ov-head">
        <div className="ov-head-left">
          <div className="ov-head-title-row">
            <h1>{t('overview')}</h1>
          </div>
        </div>
        <div className="ov-head-right">
          {hasBots && (
            <div className="seg">
              <button className={botView ? '' : 'active'} onClick={() => pickView(false)}>
                {t('viewSessions')}
              </button>
              <button className={botView ? 'active' : ''} onClick={() => pickView(true)}>
                {t('viewBots')}
              </button>
            </div>
          )}
          {connected.length > 0 && (
            <button className="btn subtle" onClick={() => openQuickAccounts(connected)} title={accountStats.tip}>
              <Icon name="key" size={13} />
              <span>{t('accounts')}</span>
              {accountStats.total > 0 && <span className="ov-acc-cnt">{accountStats.total}</span>}
            </button>
          )}
          {connected.length > 0 && (
            <button className="btn subtle" onClick={() => openQuotaDialog()} title={limited ? t('aToolHitItsLimit') : t('toolQuota')}>
              {limited && <span className="ov-warn-dot" />}
              <Icon name="bolt" size={13} />
              <span>{t('quota')}</span>
            </button>
          )}
          {connected.length > 0 && (
            <button
              className="btn subtle"
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                openQuickUsageStats(connected, { clientX: r.left, clientY: r.bottom + 4 });
              }}
              title={t('usageStats')}
            >
              <Icon name="chart" size={13} />
              <span>{t('usageStats')}</span>
            </button>
          )}
          {connected.length > 0 && (
            <button className="btn primary" onClick={() => openNewSession({ hostId: connected[0].config.id })}>
              <Icon name="plus" size={14} /> {t('newSession2')}
            </button>
          )}
        </div>
      </div>

      {hosts.length === 0 && <div className="muted">{t('loading')}</div>}
      {hosts.length > 0 && connected.length === 0 && (
        <div className="card">
          <div className="card-title">{t('noHostsConnected')}</div>
          <p className="muted small">{t('addAnSshHostOr')}</p>
          <button className="btn primary" onClick={() => navigate({ kind: 'hosts' })}>
            {t('manageHosts')}
          </button>
        </div>
      )}

      {botView && <BotBoard />}

      {!botView && (connected.length > 0 || all.length > 0) && (
        <>
          {extConfirms.length > 0 && (
            <div className="ov-ext-strip">
              {extConfirms.map((ec) => (
                <ExtConfirmCard
                  key={`${ec.hostId}:${ec.c.confirmId}`}
                  item={ec}
                  multi={multi}
                  onResolved={removeExtConfirm}
                  onReload={reloadExtConfirms}
                />
              ))}
            </div>
          )}

          {/* Sleek single-line action callout banner (full live queue lives in the left Inbox drawer) */}
          {(cols.attn.length > 0 || cols.review.length > 0) && (
            <div className={`ov-triage-strip${cols.attn.length > 0 ? ' has-attn' : ' has-review'}`}>
              <div className="ov-triage-summary">
                <span className={`sdot ${cols.attn.length > 0 ? 'sdot-attn' : 'sdot-unread'}`} />
                <span>
                  {cols.attn.length > 0 && cols.review.length > 0
                    ? t('triageSummaryBoth', { attn: cols.attn.length, review: cols.review.length })
                    : cols.attn.length > 0
                      ? t('triageSummaryAttn', { attn: cols.attn.length })
                      : t('triageSummaryReview', { review: cols.review.length })}
                </span>
              </div>
              <div className="ov-triage-acts">
                {cols.review.length > 0 && (
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => markSeen(cols.review.map((x) => ({ hostId: x.hostId, sessionId: x.s.id, endedAt: x.s.turn?.endedAt })))}
                  >
                    {t('markAllRead')}
                  </button>
                )}
                {cols.attn.length > 0 ? (
                  <button type="button" className="btn small ov-allow-btn" onClick={() => openTriageItem(cols.attn[0])}>
                    {t('startTriaging', { n: cols.attn.length })}
                  </button>
                ) : (
                  <button type="button" className="btn small" onClick={() => openTriageItem(cols.review[0])}>
                    {t('reviewNext')}
                  </button>
                )}
              </div>
            </div>
          )}

          {filter && (
            <div className="ov-proj-scope">
              <div className="ov-filterbar">
                <span>{t('onlyProject', { name: filterName })}</span>
                <button onClick={() => setFilter(null)}>
                  {t('showEverything')} <Icon name="x" size={12} />
                </button>
              </div>
              <ProjectFilterList items={filteredItems.slice(0, 12)} multi={multi} />
            </div>
          )}
        </>
      )}

      {(hostItems.length > 0 || connected.length > 0) && (
        <div className="ov-lower">
          <ProjectPanel items={hostItems} filter={filter} setFilter={setFilter} multi={multi} />
          <div className="ov-lower-r">
            <WeekPanel hosts={connected} />
            <FeedPanel items={all} now={now} />
          </div>
        </div>
      )}
    </div>
  );
}
