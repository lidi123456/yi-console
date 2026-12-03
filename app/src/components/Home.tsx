import { memo, useMemo, useRef, useState } from 'react';
import { getT, trErr, useLang } from '../i18n';
import { fmtAt, fmtLeft, limitName, limitResumeAt } from '../limit';
import { findSideChatParent, markSeen, needsAttention, projKey, relPath, unseenTurn, useNow, useSeenVersion } from '../overview';
import { permLabel } from '../perm';
import { sideChatTitle } from '../sideChat';
import { errorToast, navigate, openNewSession, useStore } from '../store';
import { rpc } from '../transport';
import type { HostEntry } from '../store';
import { isHostSession, sessionProjectDir, supportsAccountsTool, TOOL_LABEL, type SessionInfo, type ToolKind } from '../types';
import { basename, fmtTokens, lsGet, lsSet, shortPath, timeAgo } from '../util';
import { openAccountManager } from './AccountManagerModal';
import { Icon, ToolBadge } from './Icon';
import {
  buildOverviewProjects,
  FeedPanel,
  ProjectPanel,
  QuotaDialog,
  UsageRibbonCell,
  useVisibleFeedCount,
  WeekPanel,
} from './OverviewPanels';
import { openMenu } from './Overlay';
import { sessionMenu, showChanges, sideSessionMenu } from './SessionActions';
import { BotBoard } from './BotBoard';
import { useBots } from '../bots';

const t = getT('home');

/** One session on the overview worklist */
export interface Item {
  hostId: string;
  hostName: string;
  home?: string;
  s: SessionInfo;
  /** Present when `s` is a hidden side chat / AI review child session */
  parent?: SessionInfo;
}

type Bucket = 'attn' | 'run' | 'review' | 'rest';
type WorkspaceTab = 'projects' | 'rest' | 'feed' | 'usage';

const WS_TAB_LS_KEY = 'ov-ws-tab';
/** Compact rows shown in the Idle / Ended tab before "Show all" */
const REST_SHOWN = 10;

function loadWsTab(): WorkspaceTab {
  const saved = lsGet<string>(WS_TAB_LS_KEY, 'projects');
  if (saved === 'projects' || saved === 'rest' || saved === 'feed' || saved === 'usage') return saved;
  return 'projects';
}

function bucketOf(x: Item): Bucket | null {
  const s = x.s;
  if (s.tool === 'files' || s.tool === 'browser') return x.parent ? null : 'rest';
  if (needsAttention(s)) return 'attn';
  // Terminal sessions stay "running" as long as their process lives, so they don't get a running row
  if (s.mode !== 'structured') return x.parent ? null : 'rest';
  if (s.status === 'running' || s.status === 'starting' || s.autoResume) return 'run';
  if (unseenTurn(x.hostId, s)) return 'review';
  // Idle / already-seen side chats stay out of the "Idle / Ended" list
  return x.parent ? null : 'rest';
}

const open = (x: Item) => navigate({ kind: 'session', hostId: x.hostId, sessionId: x.s.id });

function minutes(ms: number) {
  return Math.floor(ms / 60000);
}

/** What kind of tool call an activity is, from the tool name the adapter reports */
function actKind(name: string) {
  const n = name.toLowerCase();
  if (n.includes('todo')) return 'plan';
  if (/web|fetch|http|browser|url/.test(n)) return 'web';
  if (/bash|shell|exec|command|terminal/.test(n)) return 'command';
  if (/edit|write|patch|notebook|delete|move|create/.test(n)) return 'edit';
  if (/read|view|cat/.test(n)) return 'read';
  if (/grep|glob|search|find|list|ls/.test(n)) return 'search';
  if (/task|agent/.test(n)) return 'agent';
  return 'other';
}

function actLabel(name: string) {
  switch (actKind(name)) {
    case 'plan':
      return t('actPlan');
    case 'web':
      return t('actWeb');
    case 'command':
      return t('actCommand');
    case 'edit':
      return t('actEdit');
    case 'read':
      return t('actRead');
    case 'search':
      return t('actSearch');
    case 'agent':
      return t('actAgent');
    default:
      return name;
  }
}

async function answer(x: Item, requestId: string, optionId: string) {
  try {
    await rpc(x.hostId, 'session.permission', { sessionId: x.s.id, requestId, optionId });
  } catch (e) {
    errorToast(e);
  }
}

async function interrupted(x: Item, action: 'continue' | 'dismiss') {
  try {
    await rpc(x.hostId, 'session.interrupted', { sessionId: x.s.id, action });
  } catch (e) {
    errorToast(e);
  }
}

async function autoResumeAct(x: Item, action: 'restore' | 'dismiss') {
  try {
    await rpc(x.hostId, 'session.autoResume', { sessionId: x.s.id, action });
  } catch (e) {
    errorToast(e);
  }
}

const stop = (e: React.SyntheticEvent) => e.stopPropagation();

/** mm:ss until `at`, ticking every second while visible */
function Countdown({ at }: { at: number }) {
  const now = useNow(1000);
  const left = Math.max(0, Math.round((at - now) / 1000));
  const h = Math.floor(left / 3600);
  const m = Math.floor((left % 3600) / 60);
  const sec = String(left % 60).padStart(2, '0');
  return <span className="ov-timer">{h > 0 ? `${h}:${String(m).padStart(2, '0')}:${sec}` : `${m}:${sec}`}</span>;
}

const AttnRow = memo(function AttnRow({ x, multi }: { x: Item; multi: boolean }) {
  const s = x.s;
  const title = x.parent ? sideChatTitle(s) : s.title || t('newSession');
  const parentTitle = x.parent ? x.parent.title || t('newSession') : '';
  const p = s.pending;
  const paused = !s.pendingPermissions && !s.restartInterrupted ? s.autoResumePaused : undefined;
  const err = s.status === 'error' && !s.pendingPermissions && !s.restartInterrupted && !paused;
  const pausedNow = useNow(10_000, !!paused);
  const pausedResumeAt = paused ? limitResumeAt(paused.resetsAt) : null;
  const pausedReady = pausedResumeAt != null && pausedNow >= pausedResumeAt;
  const pausedSub = paused
    ? [
        limitName(paused.limit),
        paused.resetsAt != null
          ? pausedReady
            ? t('pausedShouldBeReady', { v: fmtAt(paused.resetsAt) })
            : t('pausedResetsAtIn', {
                v: fmtAt(paused.resetsAt),
                v2: fmtLeft((pausedNow < paused.resetsAt ? paused.resetsAt : pausedResumeAt!) - pausedNow),
              })
          : '',
      ]
        .filter(Boolean)
        .join(' · ')
    : '';
  const allow = p?.options?.find((o) => o.kind === 'allow_once') ?? p?.options?.find((o) => o.kind.startsWith('allow'));
  const reject = p?.options?.find((o) => o.kind === 'reject_once') ?? p?.options?.find((o) => o.kind.startsWith('reject'));
  // Answer from the row only when this is the only request, a plain approval, and not a read-only AI review side chat
  const inline = !s.review && p && !p.question && s.pendingPermissions === 1 && allow && reject ? { p, allow, reject } : null;
  const more = Math.max(0, s.pendingPermissions - 1);

  return (
    <div
      className={`ov-row ov-row-attn ov-e-${err ? 'err' : 'attn'}${x.parent ? ' ov-row-side' : ''}`}
      role="button"
      tabIndex={0}
      onClick={() => open(x)}
      onContextMenu={(e) => openMenu(e, x.parent ? sideSessionMenu(x.hostId, s, x.parent) : sessionMenu(x.hostId, s))}
      onKeyDown={(e) => e.key === 'Enter' && e.target === e.currentTarget && open(x)}
    >
      <ToolBadge tool={s.tool} size={20} />
      <div className="ov-row-main">
        <div className="ov-row-title truncate" title={title}>
          {x.parent && (
            <span className={`ov-side-tag${s.review ? ' is-review' : ''}`}>
              <Icon name={s.review ? 'sparkles' : 'sideChat'} size={10} />
              {s.review ? t('reviewBadge') : t('sideChatBadge')}
            </span>
          )}
          {title}
        </div>
        <div className="ov-row-meta">
          <span className="ov-row-path truncate" title={s.cwd}>
            {x.parent && `← ${parentTitle} · `}
            {multi && `${x.hostName} · `}
            {shortPath(s.cwd, x.home)}
          </span>
          {s.restartInterrupted && !s.pendingPermissions && <span className="ov-rchip warn">{t('cutOffByRestart')}</span>}
          {paused && (
            <>
              <span className="ov-rchip warn">{t('autoResumePaused')}</span>
              <span className="ov-rchip">{t('consecutiveLimitHits', { n: paused.hits })}</span>
            </>
          )}
          {err && <span className="ov-rchip err">{t('exitedWithError')}</span>}
        </div>
      </div>

      <div className="ov-row-mid">
        {s.pendingPermissions > 0 && (
          <div className="ov-ask-inline">
            <span className="ov-ask-lbl">
              {p?.question
                ? t('asksAQuestion')
                : p?.detailKind === 'command'
                  ? t('wantsToRun')
                  : p?.detailKind === 'file'
                    ? t('wantsToEdit')
                    : t('wantsApproval')}
              {p && ` · ${timeAgo(p.at)}`}
              {more > 0 && ` · ${t('morePending', { n: more })}`}
            </span>
            {p && (
              <code className={p.question ? 'ov-ask-q' : ''} title={p.detail || trErr(p.title, p.titleDetail)}>
                {p.detailKind === 'file' && p.detail ? relPath(p.detail, s.cwd) : p.detail || trErr(p.title, p.titleDetail)}
              </code>
            )}
          </div>
        )}
        {paused && pausedSub && <div className="ov-limit-sub truncate" title={pausedSub}>{pausedSub}</div>}
      </div>

      <div className="ov-row-acts" onClick={stop}>
        {inline ? (
          <>
            <button className="btn small" onClick={() => answer(x, inline.p.requestId, inline.reject.id)}>
              {t('reject')}
            </button>
            <button className="btn small" onClick={() => open(x)}>
              {t('open')}
            </button>
            <button className="btn small primary" onClick={() => answer(x, inline.p.requestId, inline.allow.id)}>
              {t('allow')}
            </button>
          </>
        ) : s.pendingPermissions > 0 ? (
          <button className="btn small primary" onClick={() => open(x)}>
            {p?.question ? t('answer') : t('openApprovals')}
          </button>
        ) : s.restartInterrupted ? (
          <>
            <button className="btn small" onClick={() => interrupted(x, 'dismiss')}>
              {t('dismiss')}
            </button>
            <button className="btn small primary" onClick={() => interrupted(x, 'continue')}>
              {t('continueTurn')}
            </button>
          </>
        ) : paused ? (
          <>
            <button className="btn small" onClick={() => autoResumeAct(x, 'dismiss')}>
              {t('dismiss')}
            </button>
            <button className="btn small primary" onClick={() => autoResumeAct(x, 'restore')}>
              {pausedReady ? t('restoreAndContinue') : t('restoreAutoResume')}
            </button>
          </>
        ) : (
          <button className="btn small primary" onClick={() => open(x)}>
            {t('open')}
          </button>
        )}
      </div>
    </div>
  );
});

const RunRow = memo(function RunRow({ x, multi, now }: { x: Item; multi: boolean; now: number }) {
  const s = x.s;
  const title = x.parent ? sideChatTitle(s) : s.title || t('newSession');
  const parentTitle = x.parent ? x.parent.title || t('newSession') : '';
  const turn = s.turn && !s.turn.endedAt ? s.turn : undefined;
  const a = turn?.activity;
  const files = turn?.filesChanged ?? 0;
  const cost = s.usage.costUsd ? `$${s.usage.costUsd.toFixed(2)}` : '';
  const tokens = s.usage.inputTokens + s.usage.outputTokens + s.usage.cacheReadTokens + s.usage.cacheWriteTokens;
  const bg = s.backgroundTasks?.length ?? 0;
  const queued = s.queued?.length ?? 0;
  const elapsed = turn
    ? minutes(now - turn.startedAt)
      ? t('runningFor', { n: minutes(now - turn.startedAt) })
      : t('justStarted')
    : s.status === 'starting'
      ? t('starting')
      : '';
  const fileInfo = turn ? (files ? t('filesChanged', { count: files }) : t('noFilesChanged')) : '';

  return (
    <div
      className={`ov-row ov-row-run ov-e-${s.autoResume ? 'attn' : 'busy'}${x.parent ? ' ov-row-side' : ''}`}
      role="button"
      tabIndex={0}
      onClick={() => open(x)}
      onContextMenu={(e) => openMenu(e, x.parent ? sideSessionMenu(x.hostId, s, x.parent) : sessionMenu(x.hostId, s))}
      onKeyDown={(e) => e.key === 'Enter' && e.target === e.currentTarget && open(x)}
    >
      <ToolBadge tool={s.tool} size={20} />
      <div className="ov-row-main">
        <div className="ov-row-title truncate" title={title}>
          {x.parent && (
            <span className={`ov-side-tag${s.review ? ' is-review' : ''}`}>
              <Icon name={s.review ? 'sparkles' : 'sideChat'} size={10} />
              {s.review ? t('reviewBadge') : t('sideChatBadge')}
            </span>
          )}
          {title}
        </div>
        <div className="ov-row-meta">
          <span className="ov-row-path truncate" title={s.cwd}>
            {x.parent && `← ${parentTitle} · `}
            {multi && `${x.hostName} · `}
            {shortPath(s.cwd, x.home)}
          </span>
          {s.autoResume && <span className="ov-rchip warn">{t('usageLimitReached')}</span>}
          {s.model && <span className="ov-rchip">{s.effort ? `${s.model} · ${s.effort}` : s.model}</span>}
          {s.permissionMode && s.permissionMode !== 'default' && (
            <span className="ov-rchip hide-narrow">{permLabel(s.permissionMode)}</span>
          )}
          {bg > 0 && <span className="ov-rchip busy">{t('backgroundTasks', { n: bg })}</span>}
          {queued > 0 && <span className="ov-rchip">{t('queued', { n: queued })}</span>}
        </div>
      </div>

      <div className="ov-row-mid">
        {s.autoResume ? (
          <div className="ov-row-resume">
            <span className="muted small">{t('continuesIn')}</span>
            <Countdown at={s.autoResume.at} />
          </div>
        ) : a ? (
          <div className="ov-act">
            <span className="ov-act-k">{actLabel(a.name)}</span>
            <code title={a.title}>{actKind(a.name) === 'edit' || actKind(a.name) === 'read' ? relPath(a.title, s.cwd) : a.title}</code>
          </div>
        ) : (
          <span className="muted small truncate">{fileInfo}</span>
        )}
      </div>

      <div className="ov-row-ctx">
        {s.contextPercent != null && !s.autoResume ? (
          <>
            <div className="ov-ctx-lbl">
              <span>{t('context')}</span>
              <b className="num">{Math.round(s.contextPercent)}%</b>
            </div>
            <div className="ov-bar">
              <i style={{ width: `${Math.min(100, Math.max(0, s.contextPercent))}%` }} />
            </div>
          </>
        ) : (
          <span className="muted small num">{cost || (tokens ? `${fmtTokens(tokens)} tok` : '')}</span>
        )}
      </div>

      <div className="ov-row-tm" title={[fileInfo, cost || (tokens ? `${fmtTokens(tokens)} tok` : '')].filter(Boolean).join(' · ')}>
        <span>{elapsed}</span>
        {files > 0 && <span className="ov-row-tm-sub">{t('filesChanged', { count: files })}</span>}
      </div>
    </div>
  );
});

const ReviewRow = memo(function ReviewRow({ x, multi }: { x: Item; multi: boolean }) {
  const s = x.s;
  const title = x.parent ? sideChatTitle(s) : s.title || t('newSession');
  const parentTitle = x.parent ? x.parent.title || t('newSession') : '';
  const turn = s.turn!;
  const files = turn.filesChanged ?? 0;
  const read = () => markSeen([{ hostId: x.hostId, sessionId: s.id, endedAt: turn.endedAt }]);
  const summary = [
    t('finishedAgo', { v: timeAgo(turn.endedAt!) }),
    minutes(turn.endedAt! - turn.startedAt) ? t('took', { n: minutes(turn.endedAt! - turn.startedAt) }) : t('tookUnderAMinute'),
    files ? t('filesChanged', { count: files }) : t('noFilesChanged'),
  ].join(' · ');

  return (
    <div
      className={`ov-row ov-row-rev ov-e-ok${x.parent ? ' ov-row-side' : ''}`}
      role="button"
      tabIndex={0}
      onClick={() => open(x)}
      onContextMenu={(e) => openMenu(e, x.parent ? sideSessionMenu(x.hostId, s, x.parent) : sessionMenu(x.hostId, s))}
      onKeyDown={(e) => e.key === 'Enter' && e.target === e.currentTarget && open(x)}
    >
      <ToolBadge tool={s.tool} size={20} />
      <div className="ov-row-main">
        <div className="ov-row-title truncate" title={title}>
          {x.parent && (
            <span className={`ov-side-tag${s.review ? ' is-review' : ''}`}>
              <Icon name={s.review ? 'sparkles' : 'sideChat'} size={10} />
              {s.review ? t('reviewBadge') : t('sideChatBadge')}
            </span>
          )}
          {title}
        </div>
        <div className="ov-row-meta">
          <span className="ov-row-path truncate" title={s.cwd}>
            {x.parent && `← ${parentTitle} · `}
            {multi && `${x.hostName} · `}
            {shortPath(s.cwd, x.home)}
          </span>
          {turn.rejected && (
            <span className="ov-rchip err" title={turn.rejected}>
              {t('rejected', { v: relPath(turn.rejected, s.cwd) })}
            </span>
          )}
        </div>
      </div>

      <div className="ov-row-mid">
        <span className="ov-rev-summary truncate" title={summary}>{summary}</span>
      </div>

      <div className="ov-row-acts" onClick={stop}>
        <span className="ov-unread" />
        <button className="btn small" onClick={read}>
          {t('markRead')}
        </button>
        {files > 0 ? (
          <button className="btn small primary" onClick={() => showChanges(x.hostId, x.parent ? x.parent.id : s.id, x.parent ? s.cwd : undefined)}>
            {t('viewChanges')}
          </button>
        ) : (
          <button className="btn small primary" onClick={() => open(x)}>
            {t('open')}
          </button>
        )}
      </div>
    </div>
  );
});

const IdleRow = memo(function IdleRow({ x, multi }: { x: Item; multi: boolean }) {
  const s = x.s;
  const live = s.tool !== 'files' && s.tool !== 'browser' && (s.status === 'running' || s.status === 'starting');
  const location = s.tool === 'browser' ? s.browser?.profileName || '' : shortPath(s.cwd, x.home);
  return (
    <button
      className="ov-mini ov-mini-wide"
      onClick={() => open(x)}
      onContextMenu={(e) => openMenu(e, sessionMenu(x.hostId, s))}
      title={`${s.title || t('newSession')}\n${s.tool === 'browser' ? s.browser?.profileName || '' : s.cwd}`}
    >
      <ToolBadge tool={s.tool} size={16} />
      <span className="ov-mini-t truncate">
        {s.title || `${t('newSession')} · ${s.tool === 'browser' ? s.browser?.profileName || '' : basename(s.cwd)}`}
      </span>
      <span className="ov-mini-loc truncate">
        {multi && `${x.hostName} · `}
        {location}
      </span>
      {live && <span className="sdot sdot-busy" />}
      <span className="ov-mini-w">{timeAgo(s.updatedAt)}</span>
    </button>
  );
});

function HostLine({ hosts, counts }: { hosts: HostEntry[]; counts: Record<string, number> }) {
  return (
    <div className="ov-hosts">
      {hosts.map((h) => {
        const st = h.status.status;
        return (
          <button
            key={h.config.id}
            className="ov-hchip"
            onClick={() => navigate({ kind: 'settings', section: st === 'connected' ? 'sessions' : 'connect', hostId: h.config.id })}
          >
            <span className={`sdot sdot-${st === 'connected' ? 'ok' : st === 'error' ? 'err' : st === 'connecting' ? 'busy' : 'idle'}`} />
            <b>{h.config.name}</b>
            {st === 'connected'
              ? counts[h.config.id] ?? 0
              : st === 'connecting'
                ? t('connecting')
                : st === 'error'
                  ? t('connectionFailed')
                  : t('disconnected')}
          </button>
        );
      })}
      <button className="ov-hchip ov-hchip-add" onClick={() => navigate({ kind: 'settings', section: 'connect', addKind: 'ssh' })}>
        <Icon name="plus" size={12} /> {t('host')}
      </button>
    </div>
  );
}

export function Home() {
  const [, lang] = useLang();
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const seenV = useSeenVersion();
  const [filter, setFilter] = useState<string | null>(null);
  const [quota, setQuota] = useState(false);
  const [wsTab, setWsTab] = useState<WorkspaceTab>(loadWsTab);
  const [showAllRest, setShowAllRest] = useState(false);
  const [projRefreshSeq, setProjRefreshSeq] = useState(0);
  const attnRef = useRef<HTMLDivElement>(null);
  const runRef = useRef<HTMLDivElement>(null);
  const reviewRef = useRef<HTMLDivElement>(null);
  const wsRef = useRef<HTMLElement>(null);

  // The view by session or by Bot; the Bot view is offered once there is a Bot (here or on a remote desktop)
  const hasBots = useBots((s) => (s.list?.length ?? 0) > 0 || s.remotes.some((r) => (r.list?.length ?? 0) > 0));
  const [byBot, setByBot] = useState(() => lsGet('yi-console-ov-bots', false));
  const botView = hasBots && byBot;
  const pickView = (v: boolean) => {
    setByBot(v);
    lsSet('yi-console-ov-bots', v);
  };
  const pickWsTab = (next: WorkspaceTab) => {
    setWsTab(next);
    lsSet(WS_TAB_LS_KEY, next);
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

  const counts = useMemo(() => {
    const c: Record<string, number> = {};
    for (const x of hostItems) c[x.hostId] = (c[x.hostId] ?? 0) + 1;
    return c;
  }, [hostItems]);

  const buckets = useMemo(() => {
    const by: Record<Bucket, Item[]> = { attn: [], run: [], review: [], rest: [] };
    for (const x of all) {
      const dir = sessionProjectDir(x.parent ?? x.s);
      if (filter && projKey(x.hostId, dir) !== filter) continue;
      const b = bucketOf(x);
      if (b) by[b].push(x);
    }
    // Oldest request first: it has waited longest. The rest newest first
    by.attn.sort((a, b) => (a.s.pending?.at ?? a.s.updatedAt) - (b.s.pending?.at ?? b.s.updatedAt));
    by.review.sort((a, b) => (b.s.turn?.endedAt ?? 0) - (a.s.turn?.endedAt ?? 0));
    by.run.sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    by.rest.sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    return by;
    // seenV: unseenTurn reads the seen marks
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [all, filter, seenV]);

  // Elapsed minutes on running rows and "x ago" texts: every 30 s while something runs, else every 5 minutes
  const now = useNow(buckets.run.length ? 30_000 : 300_000);
  const connected = useMemo(() => hosts.filter((h) => h.status.status === 'connected'), [hosts]);
  const multi = hosts.length > 1;
  const limited = all.some((x) => x.s.autoResume || x.s.autoResumePaused || (x.s.limitHits ?? 0) > 0);
  const projectCount = useMemo(() => buildOverviewProjects(hostItems).length, [hostItems]);
  const feedCount = useVisibleFeedCount(all);

  const longestRunMin = useMemo(() => {
    let oldest = Infinity;
    for (const x of buckets.run) {
      const start = x.s.turn && !x.s.turn.endedAt ? x.s.turn.startedAt : undefined;
      if (start && start < oldest) oldest = start;
    }
    if (!Number.isFinite(oldest)) return null;
    return minutes(Math.max(0, now - oldest));
  }, [buckets.run, now]);

  const accountStats = useMemo(() => {
    void lang;
    let total = 0;
    const lines: string[] = [];
    for (const h of connected) {
      const parts: string[] = [];
      for (const ti of h.status.hello?.tools ?? []) {
        if (!supportsAccountsTool(ti.kind)) continue;
        const cnt = ti.accountCount ?? 0;
        total += cnt;
        if (ti.activeAccountLabel) parts.push(`${TOOL_LABEL[ti.kind]}: ${ti.activeAccountLabel}`);
        else if (cnt > 0) parts.push(`${TOOL_LABEL[ti.kind]} (${cnt})`);
      }
      if (parts.length) lines.push(connected.length > 1 ? `${h.config.name} · ${parts.join(' · ')}` : parts.join(' · '));
    }
    return { total, tip: lines.length ? lines.join('\n') : t('accountsTip') };
  }, [connected, lang]);

  const openAccounts = () => {
    const rememberedHost = lsGet('last-host', '');
    const targetHost =
      connected.find((h) => h.config.id === rememberedHost) ??
      connected.find((h) => (h.status.hello?.tools ?? []).some((ti) => supportsAccountsTool(ti.kind) && (ti.accountCount ?? 0) > 0)) ??
      connected[0];
    if (!targetHost) return;
    const hostTools = targetHost.status.hello?.tools ?? [];
    const lastTool = lsGet<ToolKind>('last-tool', 'claude');
    const pickTool =
      (supportsAccountsTool(lastTool) && hostTools.some((ti) => ti.kind === lastTool && (ti.available || (ti.accountCount ?? 0) > 0))
        ? lastTool
        : undefined) ??
      hostTools.find((ti) => supportsAccountsTool(ti.kind) && (ti.accountCount ?? 0) > 0)?.kind ??
      hostTools.find((ti) => supportsAccountsTool(ti.kind) && ti.available)?.kind;
    openAccountManager({ hostId: targetHost.config.id, tool: pickTool });
  };

  const filterName = useMemo(() => {
    if (!filter) return '';
    const x = hostItems.find((i) => projKey(i.hostId, sessionProjectDir(i.s)) === filter);
    const dir = x ? sessionProjectDir(x.s) : '';
    return x ? (multi ? `${basename(dir)} · ${x.hostName}` : basename(dir)) : '';
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [filter, hostItems, multi, lang]);

  const restList = showAllRest ? buckets.rest : buckets.rest.slice(0, REST_SHOWN);

  const jumpToUsage = () => {
    pickWsTab('usage');
    wsRef.current?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
  };

  const scrollToRef = (ref: React.RefObject<HTMLElement | null>) => {
    ref.current?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
  };

  const headParts: React.ReactNode[] = [];
  if (buckets.run.length > 0) headParts.push(<span key="run">{t('runningCount', { n: buckets.run.length })}</span>);
  if (buckets.attn.length > 0) headParts.push(<b key="attn">{t('attnCount', { n: buckets.attn.length })}</b>);
  if (buckets.review.length > 0) headParts.push(<span key="rev">{t('reviewCount', { n: buckets.review.length })}</span>);

  return (
    <>
      <div className="page ov-page">
        <div className="ov-head">
          <h2>{t('overview')}</h2>
          {headParts.length > 0 && (
            <span className="ov-sub">
              {headParts.map((part, idx) => (
                <span key={idx}>
                  {idx > 0 && ' · '}
                  {part}
                </span>
              ))}
            </span>
          )}
          <span className="grow" />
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
            <button className="btn" onClick={openAccounts} title={accountStats.tip}>
              <Icon name="key" size={13} />
              <span>{t('accounts')}</span>
              {accountStats.total > 0 && <span className="ov-acc-cnt">{accountStats.total}</span>}
            </button>
          )}
          {connected.length > 0 && (
            <button className="btn" onClick={() => setQuota(true)} title={limited ? t('aToolHitItsLimit') : undefined}>
              {limited && <span className="ov-warn-dot" />}
              {t('quota')}
            </button>
          )}
          {connected.length > 0 && (
            <button className="btn primary" onClick={() => openNewSession({ hostId: connected[0].config.id })}>
              <Icon name="plus" size={14} /> {t('newSession2')}
            </button>
          )}
        </div>

        {hosts.length > 0 && <HostLine hosts={hosts} counts={counts} />}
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

        {!botView && connected.length > 0 && (
          <>
            <div className="ov-ribbon">
              {buckets.attn.length > 0 ? (
                <button type="button" className="ov-ribbon-cell is-clickable" onClick={() => scrollToRef(attnRef)}>
                  <div className="ov-ribbon-lbl">
                    <span className="sdot sdot-attn" />
                    <span>{t('colAttn')}</span>
                  </div>
                  <div className="ov-ribbon-val is-warn">{buckets.attn.length}</div>
                  <div className="ov-ribbon-sub truncate">{t('waitingAction')}</div>
                </button>
              ) : (
                <div className="ov-ribbon-cell">
                  <div className="ov-ribbon-lbl">
                    <span className="sdot sdot-attn" />
                    <span>{t('colAttn')}</span>
                  </div>
                  <div className="ov-ribbon-val is-ok">0</div>
                  <div className="ov-ribbon-sub truncate">{t('allClear')}</div>
                </div>
              )}

              {buckets.run.length > 0 ? (
                <button type="button" className="ov-ribbon-cell is-clickable" onClick={() => scrollToRef(runRef)}>
                  <div className="ov-ribbon-lbl">
                    <span className="sdot sdot-busy" />
                    <span>{t('colRun')}</span>
                  </div>
                  <div className="ov-ribbon-val">{buckets.run.length}</div>
                  <div className="ov-ribbon-sub truncate">
                    {longestRunMin != null && longestRunMin > 0
                      ? t('longestRunning', { n: longestRunMin })
                      : t('justStarted')}
                  </div>
                </button>
              ) : (
                <div className="ov-ribbon-cell">
                  <div className="ov-ribbon-lbl">
                    <span className="sdot sdot-busy" />
                    <span>{t('colRun')}</span>
                  </div>
                  <div className="ov-ribbon-val">0</div>
                  <div className="ov-ribbon-sub truncate">{t('emptyRun')}</div>
                </div>
              )}

              {buckets.review.length > 0 ? (
                <button type="button" className="ov-ribbon-cell is-clickable" onClick={() => scrollToRef(reviewRef)}>
                  <div className="ov-ribbon-lbl">
                    <span className="sdot sdot-ok" />
                    <span>{t('colReview')}</span>
                  </div>
                  <div className="ov-ribbon-val">{buckets.review.length}</div>
                  <div className="ov-ribbon-sub truncate">{t('unreadFinished', { count: buckets.review.length })}</div>
                </button>
              ) : (
                <div className="ov-ribbon-cell">
                  <div className="ov-ribbon-lbl">
                    <span className="sdot sdot-ok" />
                    <span>{t('colReview')}</span>
                  </div>
                  <div className="ov-ribbon-val">0</div>
                  <div className="ov-ribbon-sub truncate">{t('emptyReview')}</div>
                </div>
              )}

              <UsageRibbonCell hosts={connected} onClick={jumpToUsage} />
            </div>

            {filter && (
              <div className="ov-filterbar">
                <span>{t('onlyProject', { name: filterName })}</span>
                <button onClick={() => setFilter(null)}>
                  {t('showEverything')} <Icon name="x" size={12} />
                </button>
              </div>
            )}

            <section className="ov-work">
              {buckets.attn.length > 0 && (
                <>
                  <div className="ov-sec-h is-attn" ref={attnRef}>
                    <span className="sdot sdot-attn" />
                    <span>{t('colAttn')}</span>
                    <span className="ov-cnt">{buckets.attn.length}</span>
                  </div>
                  <div className="ov-work-list">
                    {buckets.attn.map((x) => (
                      <AttnRow key={x.hostId + x.s.id} x={x} multi={multi} />
                    ))}
                  </div>
                </>
              )}

              <div className={`ov-sec-h${buckets.attn.length > 0 ? ' is-mid' : ''}`} ref={runRef}>
                <span className="sdot sdot-busy" />
                <span>{t('colRun')}</span>
                <span className="ov-cnt">{buckets.run.length}</span>
                {buckets.attn.length === 0 && <span className="ov-sec-hint">{t('attnPinsHereHint')}</span>}
              </div>
              {buckets.run.length === 0 ? (
                <div className="ov-work-empty">{t('emptyRun')}</div>
              ) : (
                <div className="ov-work-list">
                  {buckets.run.map((x) => (
                    <RunRow key={x.hostId + x.s.id} x={x} multi={multi} now={now} />
                  ))}
                </div>
              )}

              <div className="ov-sec-h is-mid" ref={reviewRef}>
                <span className="sdot sdot-ok" />
                <span>{t('colReview')}</span>
                <span className="ov-cnt">{buckets.review.length}</span>
                {buckets.review.length > 0 && (
                  <button
                    className="ov-col-act"
                    onClick={() =>
                      markSeen(buckets.review.map((x) => ({ hostId: x.hostId, sessionId: x.s.id, endedAt: x.s.turn?.endedAt })))
                    }
                  >
                    {t('markAllRead')}
                  </button>
                )}
              </div>
              {buckets.review.length === 0 ? (
                <div className="ov-work-empty">{t('emptyReview')}</div>
              ) : (
                <div className="ov-work-list">
                  {buckets.review.map((x) => (
                    <ReviewRow key={x.hostId + x.s.id} x={x} multi={multi} />
                  ))}
                </div>
              )}
            </section>
          </>
        )}

        {(hostItems.length > 0 || connected.length > 0) && (
          <section className="ov-panel ov-workspace" ref={wsRef}>
            <div className="ov-panel-h ov-ws-h">
              <div className="ov-ws-tabs" role="tablist">
                <button
                  type="button"
                  role="tab"
                  aria-selected={wsTab === 'projects'}
                  className={`ov-ws-tab${wsTab === 'projects' ? ' active' : ''}`}
                  onClick={() => pickWsTab('projects')}
                >
                  <span>{t('projects')}</span>
                  {projectCount > 0 && <span className="ov-cnt">{projectCount}</span>}
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={wsTab === 'rest'}
                  className={`ov-ws-tab${wsTab === 'rest' ? ' active' : ''}`}
                  onClick={() => pickWsTab('rest')}
                >
                  <span>{t('colRest')}</span>
                  <span className="ov-cnt">{buckets.rest.length}</span>
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={wsTab === 'feed'}
                  className={`ov-ws-tab${wsTab === 'feed' ? ' active' : ''}`}
                  onClick={() => pickWsTab('feed')}
                >
                  <span>{t('activity')}</span>
                  {feedCount > 0 && <span className="ov-cnt">{feedCount}</span>}
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={wsTab === 'usage'}
                  className={`ov-ws-tab${wsTab === 'usage' ? ' active' : ''}`}
                  onClick={() => pickWsTab('usage')}
                >
                  <span>{t('usageStats')}</span>
                </button>
              </div>
              <div className="ov-ws-r">
                {wsTab === 'projects' && (
                  <>
                    <span className="ov-ws-hint muted">{t('clickProjectToFilter')}</span>
                    <button
                      type="button"
                      className="ov-panel-lnk"
                      onClick={() => setProjRefreshSeq(Date.now())}
                      title={t('refresh')}
                      aria-label={t('refresh')}
                    >
                      <Icon name="refresh" size={13} />
                    </button>
                  </>
                )}
                {wsTab === 'rest' && buckets.rest.length > REST_SHOWN && (
                  <button type="button" className="ov-panel-lnk" onClick={() => setShowAllRest(!showAllRest)}>
                    {showAllRest ? t('showLess') : t('showAll', { n: buckets.rest.length })}
                  </button>
                )}
                {wsTab === 'feed' && <span className="ov-ws-hint muted">{t('sinceAppOpened')}</span>}
              </div>
            </div>

            {wsTab === 'projects' && (
              <ProjectPanel
                items={hostItems}
                filter={filter}
                setFilter={setFilter}
                multi={multi}
                embedded
                refreshSeq={projRefreshSeq}
              />
            )}
            {wsTab === 'rest' && (
              <div className="ov-rest-list">
                {restList.length === 0 ? (
                  <div className="ov-feed-empty muted small">{t('emptyRest')}</div>
                ) : (
                  restList.map((x) => <IdleRow key={x.hostId + x.s.id} x={x} multi={multi} />)
                )}
                {buckets.rest.length > REST_SHOWN && (
                  <div className="ov-rest-foot">
                    <button type="button" className="ov-more" onClick={() => setShowAllRest(!showAllRest)}>
                      {showAllRest ? t('showLess') : t('showAll', { n: buckets.rest.length })}
                    </button>
                  </div>
                )}
              </div>
            )}
            {wsTab === 'feed' && <FeedPanel items={all} now={now} embedded />}
            {wsTab === 'usage' && <WeekPanel hosts={connected} embedded />}
          </section>
        )}
      </div>
      {quota && <QuotaDialog hosts={connected} onClose={() => setQuota(false)} />}
    </>
  );
}
