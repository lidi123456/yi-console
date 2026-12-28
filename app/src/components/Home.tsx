import { memo, useCallback, useEffect, useMemo, useRef, useState, type SyntheticEvent } from 'react';
import { getT, trErr, trKey, useLang } from '../i18n';
import { fmtAt, fmtLeft, limitName, limitResumeAt } from '../limit';
import { findSideChatParent, markSeen, needsAttention, projKey, relPath, unseenTurn, useNow, useSeenVersion } from '../overview';
import {
  actKind,
  beginScopedAction,
  finishScopedAction,
  permButtonClass,
  pickCardPermissionOptions,
  resolvePrimaryAllowId,
  triageActionKey,
  type ScopedBusyEntry,
} from '../overviewFleet';
import { errorToast, navigate, onConsoleConfirmUpdated, openNewSession, useStore } from '../store';
import { rpc } from '../transport';
import {
  isHostSession,
  resolveSessionBadge,
  sessionProjectDir,
  type PendingConsoleConfirm,
  type PermissionOption,
  type SessionInfo,
} from '../types';
import { basename, lsGet, lsSet, shortPath, timeAgo } from '../util';
import { collectAccountStats, markHomeInboxTriage, openQuickAccounts, openQuickUsageStats, openQuotaDialog } from '../homeQuick';
import { Icon, sideSessionIcon, StatusSpinner, ToolBadge } from './Icon';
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
const stop = (e: SyntheticEvent) => e.stopPropagation();

function minutes(ms: number) {
  return Math.max(0, Math.floor(ms / 60_000));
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

function resolveOptionLabel(o: PermissionOption): string {
  const localized = o.labelKey ? trKey(o.labelKey, o.label) : o.label;
  if (localized) return localized;
  if (o.kind.startsWith('allow')) return t('allow');
  if (o.kind.startsWith('reject')) return t('reject');
  return o.id;
}

/** mm:ss (or h:mm:ss) until `at`, ticking every second while visible */
function Countdown({ at }: { at: number }) {
  const now = useNow(1000);
  const left = Math.max(0, Math.round((at - now) / 1000));
  const h = Math.floor(left / 3600);
  const m = Math.floor((left % 3600) / 60);
  const sec = String(left % 60).padStart(2, '0');
  return <span className="ov-timer">{h > 0 ? `${h}:${String(m).padStart(2, '0')}:${sec}` : `${m}:${sec}`}</span>;
}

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
    <div className="ov-card ov-triage-card ov-e-attn">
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
        <div className="ov-ask-hd">
          <Icon name="shield" size={12} />
          <span className="truncate">
            {t('wantsApproval')}
            {` · ${timeAgo(c.createdAt)}`}
          </span>
        </div>
        <code>{c.summary}</code>
      </div>
      <div className="ov-acts ov-triage-card-acts">
        <div className="ov-triage-acts-end">
          <button type="button" className="btn small danger-ghost" disabled={busy} onClick={() => void resolve(false)}>
            {t('extMcpReject')}
          </button>
          <button type="button" className="btn small primary" disabled={busy} onClick={() => void resolve(true)}>
            {t('extMcpApprove')}
          </button>
        </div>
      </div>
    </div>
  );
});

/** Actionable attention card for the Triage Deck (pending questions, permission approvals, restart/limit/error states) */
const SessionAttnCard = memo(function SessionAttnCard({
  x,
  multi,
  now,
}: {
  x: Item;
  multi: boolean;
  now: number;
}) {
  useLang();
  const s = x.s;
  const p = s.pending;
  const hostHello = useStore((st) => st.hosts.find((h) => h.config.id === x.hostId)?.status.hello);
  const badge = resolveSessionBadge(s, hostHello?.agents, hostHello?.acpAgents);

  const [busyKey, setBusyKey] = useState<string | null>(null);
  const busyRef = useRef<ScopedBusyEntry | null>(null);
  const seqRef = useRef(0);

  const hasPendingWait = Boolean(p) || s.pendingPermissions > 0 || s.status === 'waiting-permission';
  const paused = !hasPendingWait && !s.restartInterrupted ? s.autoResumePaused : undefined;
  const err = s.status === 'error' && !hasPendingWait && !s.restartInterrupted && !paused;
  const actionKey = triageActionKey({
    pendingRequestId: p?.requestId,
    hasPendingWait,
    restartInterrupted: s.restartInterrupted,
    hasPausedAutoResume: Boolean(paused),
  });
  const busy = busyKey === actionKey;

  const runAction = async (key: string, fn: () => Promise<unknown>) => {
    if (busyRef.current?.key === key) return;
    const seq = ++seqRef.current;
    const entry = beginScopedAction(busyRef.current, key, seq);
    if (!entry) return;
    busyRef.current = entry;
    setBusyKey(key);
    try {
      await fn();
    } catch (e) {
      errorToast(e);
    } finally {
      const next = finishScopedAction(busyRef.current, seq);
      if (next !== busyRef.current) {
        busyRef.current = next;
        setBusyKey(next?.key ?? null);
      }
    }
  };

  const pausedTick = useNow(10_000, !!paused);
  const effectiveNow = paused ? pausedTick : now;
  const pausedResumeAt = paused ? limitResumeAt(paused.resetsAt) : null;
  const pausedReady = pausedResumeAt != null && effectiveNow >= pausedResumeAt;
  const pausedSub = paused
    ? [
        limitName(paused.limit),
        paused.resetsAt != null
          ? pausedReady
            ? t('pausedShouldBeReady', { v: fmtAt(paused.resetsAt) })
            : t('pausedResetsAtIn', {
                v: fmtAt(paused.resetsAt),
                v2: fmtLeft(
                  Math.max(
                    0,
                    (pausedResumeAt != null && effectiveNow >= paused.resetsAt ? pausedResumeAt : paused.resetsAt) - effectiveNow,
                  ),
                ),
              })
          : '',
      ]
        .filter(Boolean)
        .join(' · ')
    : '';

  const contextSession = x.parent ?? s;
  const projectDir = sessionProjectDir(contextSession);
  const worktreeBranch = contextSession.worktree?.branch?.replace(/^yi\//, '') || '';
  const title = x.parent ? sideChatTitle(s) : s.title || t('newSession');
  const parentTitle = x.parent ? x.parent.title || t('newSession') : '';
  const more = Math.max(0, s.pendingPermissions - 1);
  const elapsedTs = p?.at ?? s.updatedAt;
  const elapsed = elapsedTs ? timeAgo(elapsedTs) : '';

  const permOptions = p && !p.question ? pickCardPermissionOptions(p.options) : [];
  const primaryAllowId = resolvePrimaryAllowId(permOptions);
  // Keep read-only AI review approvals opening in the review pane so full arguments stay visible
  const canInlinePerm = Boolean(p && !p.question && !s.review && permOptions.length > 0);

  const permSnippet = p
    ? p.detailKind === 'file' && p.detail
      ? relPath(p.detail, s.cwd)
      : p.detail || trErr(p.title, p.titleDetail) || p.toolName
    : '';
  const permHeadline = p?.question
    ? t('asksAQuestion')
    : p?.detailKind === 'command'
      ? t('wantsToRun')
      : p?.detailKind === 'file'
        ? t('wantsToEdit')
        : t('wantsApproval');

  const answerPermission = (requestId: string, optionId: string) =>
    runAction(`perm:${requestId}`, () => rpc(x.hostId, 'session.permission', { sessionId: s.id, requestId, optionId }));

  const answerInterrupted = (action: 'continue' | 'dismiss') =>
    runAction('interrupted', () => rpc(x.hostId, 'session.interrupted', { sessionId: s.id, action }));

  const answerAutoResume = (action: 'restore' | 'dismiss') =>
    runAction('paused', () => rpc(x.hostId, 'session.autoResume', { sessionId: s.id, action }));

  return (
    <div
      className={`ov-card ov-triage-card ov-e-${err ? 'err' : 'attn'}${x.parent ? ' ov-card-side' : ''}`}
      role="button"
      tabIndex={0}
      onClick={() => openTriageItem(x)}
      onContextMenu={(e) => openMenu(e, x.parent ? sideSessionMenu(x.hostId, s, x.parent) : sessionMenu(x.hostId, s))}
      onKeyDown={(e) => {
        if ((e.key === 'Enter' || e.key === ' ') && e.target === e.currentTarget) {
          e.preventDefault();
          openTriageItem(x);
        }
      }}
    >
      <div className="ov-card-top">
        <ToolBadge tool={badge.tool} size={20} label={badge.label} color={badge.color} />
        <div className="min0 grow">
          <div className="ov-card-title-line">
            <div className="ov-card-title">
              {x.parent && (
                <span className={`ov-side-tag${s.review ? ' is-review' : ''}`}>
                  <Icon name={sideSessionIcon(!!s.review)} size={10} />
                  {s.review ? t('reviewBadge') : t('sideChatBadge')}
                </span>
              )}
              {title}
            </div>
            {elapsed && <span className="ov-card-age">{elapsed}</span>}
          </div>
          <div className="ov-meta">
            {x.parent && (
              <>
                <span className="ov-parent-ref truncate" title={parentTitle}>
                  ← {parentTitle}
                </span>
                <span className="ov-sep">·</span>
              </>
            )}
            {multi && (
              <>
                <span className="truncate">{x.hostName}</span>
                <span className="ov-sep">·</span>
              </>
            )}
            <span className="truncate" title={projectDir}>
              {shortPath(projectDir, x.home)}
            </span>
            {worktreeBranch && (
              <span className="ov-fleet-branch" title={contextSession.worktree?.branch ?? worktreeBranch}>
                <Icon name="git-branch" size={10} />
                <span className="truncate">{worktreeBranch}</span>
              </span>
            )}
          </div>
        </div>
      </div>

      {hasPendingWait && (
        <div className={`ov-ask${p?.question ? ' is-question' : ''}`}>
          <div className="ov-ask-hd">
            <Icon name={p?.question ? 'chat' : 'shield'} size={12} />
            <span className="truncate">{permHeadline}</span>
            {p && !p.question && p.toolName && (
              <span className="ov-ask-tool" title={p.toolName}>
                {p.toolName}
              </span>
            )}
            {more > 0 && <span className="ov-ask-more">{t('morePending', { n: more })}</span>}
          </div>
          {permSnippet && (
            <code className={p?.question ? 'ov-ask-q' : ''} title={permSnippet}>
              {permSnippet}
            </code>
          )}
        </div>
      )}

      {!hasPendingWait && s.restartInterrupted && (
        <div className="ov-tags">
          <span className="ov-chip warn">{t('cutOffByRestart')}</span>
        </div>
      )}

      {paused && (
        <>
          <div className="ov-tags">
            <span className="ov-chip warn">{t('autoResumePaused')}</span>
            {(paused.hits ?? 0) > 0 && <span className="ov-chip">{t('consecutiveLimitHits', { n: paused.hits })}</span>}
          </div>
          {pausedSub && <div className="ov-limit-sub">{pausedSub}</div>}
        </>
      )}

      {!hasPendingWait && !s.restartInterrupted && !paused && (
        <div className="ov-tags">
          <span className="ov-chip err">{t('exitedWithError')}</span>
        </div>
      )}

      <div className="ov-acts ov-triage-card-acts" onClick={stop}>
        {p?.question ? (
          <div className="ov-triage-acts-end">
            <button type="button" className="btn small ov-allow-btn" onClick={() => openTriageItem(x)}>
              {t('answer')}
            </button>
          </div>
        ) : canInlinePerm && p ? (
          <>
            <button type="button" className="btn small subtle" onClick={() => openTriageItem(x)}>
              {t('open')}
            </button>
            <div className="ov-triage-acts-end">
              {permOptions.map((opt) => (
                <button
                  key={opt.id}
                  type="button"
                  disabled={busy}
                  className={permButtonClass(opt, primaryAllowId)}
                  onClick={() => void answerPermission(p.requestId, opt.id)}
                >
                  {resolveOptionLabel(opt)}
                </button>
              ))}
            </div>
          </>
        ) : hasPendingWait ? (
          <div className="ov-triage-acts-end">
            <button type="button" className="btn small ov-allow-btn" onClick={() => openTriageItem(x)}>
              {t('openApprovals')}
            </button>
          </div>
        ) : s.restartInterrupted ? (
          <>
            <button type="button" className="btn small subtle" onClick={() => openTriageItem(x)}>
              {t('open')}
            </button>
            <div className="ov-triage-acts-end">
              <button type="button" className="btn small subtle" disabled={busy} onClick={() => void answerInterrupted('dismiss')}>
                {t('dismiss')}
              </button>
              <button type="button" className="btn small ov-allow-btn" disabled={busy} onClick={() => void answerInterrupted('continue')}>
                {t('continueTurn')}
              </button>
            </div>
          </>
        ) : paused ? (
          <>
            <button type="button" className="btn small subtle" onClick={() => openTriageItem(x)}>
              {t('open')}
            </button>
            <div className="ov-triage-acts-end">
              <button type="button" className="btn small subtle" disabled={busy} onClick={() => void answerAutoResume('dismiss')}>
                {t('dismiss')}
              </button>
              <button type="button" className="btn small ov-allow-btn" disabled={busy} onClick={() => void answerAutoResume('restore')}>
                {pausedReady ? t('restoreAndContinue') : t('restoreAutoResume')}
              </button>
            </div>
          </>
        ) : (
          <div className="ov-triage-acts-end">
            <button type="button" className="btn small primary" onClick={() => openTriageItem(x)}>
              {t('open')}
            </button>
          </div>
        )}
      </div>
    </div>
  );
});

/** Compact live monitor card for an actively running, starting, or auto-resuming session */
const LiveRunCard = memo(function LiveRunCard({
  x,
  multi,
  now,
}: {
  x: Item;
  multi: boolean;
  now: number;
}) {
  useLang();
  const s = x.s;
  const hostHello = useStore((st) => st.hosts.find((h) => h.config.id === x.hostId)?.status.hello);
  const badge = resolveSessionBadge(s, hostHello?.agents, hostHello?.acpAgents);

  const contextSession = x.parent ?? s;
  const projectDir = sessionProjectDir(contextSession);
  const projectName = basename(projectDir) || projectDir;
  const worktreeBranch = contextSession.worktree?.branch?.replace(/^yi\//, '') || '';
  const title = x.parent ? sideChatTitle(s) : s.title || t('newSession');

  const turn = s.turn && !s.turn.endedAt ? s.turn : undefined;
  const act = turn?.activity;
  const bg = s.backgroundTasks?.length ?? 0;
  const queued = s.queued?.length ?? 0;
  const elapsedMin = turn ? minutes(now - turn.startedAt) : 0;
  const updatedAgo = s.updatedAt ? timeAgo(s.updatedAt) : '';

  const statusLine = [
    s.status === 'starting'
      ? t('starting')
      : turn
        ? elapsedMin > 0
          ? t('runningFor', { n: elapsedMin })
          : t('justStarted')
        : '',
    bg > 0 ? t('backgroundTasks', { n: bg }) : '',
    queued > 0 ? t('queued', { n: queued }) : '',
  ]
    .filter(Boolean)
    .join(' · ');

  return (
    <button
      type="button"
      className={`ov-run-card${s.autoResume ? ' is-limit' : ''}${x.parent ? ' ov-card-side' : ''}`}
      onClick={() => openItem(x)}
      onContextMenu={(e) => openMenu(e, x.parent ? sideSessionMenu(x.hostId, s, x.parent) : sessionMenu(x.hostId, s))}
      title={`${title}\n${x.hostName} · ${projectDir}`}
    >
      <span className="ov-run-top">
        <ToolBadge tool={badge.tool} size={18} label={badge.label} color={badge.color} />
        <span className="ov-run-title truncate">
          {x.parent && (
            <span className={`ov-side-tag${s.review ? ' is-review' : ''}`}>
              <Icon name={sideSessionIcon(!!s.review)} size={10} />
              {s.review ? t('reviewBadge') : t('sideChatBadge')}
            </span>
          )}
          {title}
        </span>
        <span className="ov-run-spin">
          {s.autoResume ? <Icon name="clock" size={12} /> : <StatusSpinner size={12} />}
        </span>
      </span>

      <span className="ov-run-meta">
        <span className="ov-run-proj truncate" title={projectDir}>
          {projectName}
        </span>
        {worktreeBranch && (
          <span className="ov-fleet-branch" title={contextSession.worktree?.branch ?? worktreeBranch}>
            <Icon name="git-branch" size={10} />
            <span className="truncate">{worktreeBranch}</span>
          </span>
        )}
        {multi && (
          <>
            <span className="ov-sep">·</span>
            <span className="truncate">{x.hostName}</span>
          </>
        )}
        {s.model && (
          <>
            <span className="ov-sep">·</span>
            <span className="ov-run-model truncate" title={s.model}>
              {s.model}
            </span>
          </>
        )}
        {updatedAgo && <span className="ov-run-age">{updatedAgo}</span>}
      </span>

      {s.autoResume ? (
        <span className="ov-run-hint is-limit">
          <span className="ov-run-act-k is-limit">{t('usageLimitReached')}</span>
          <span className="truncate">{t('continuesIn')}</span>
          <Countdown at={s.autoResume.at} />
        </span>
      ) : act ? (
        <span className="ov-run-hint">
          <span className="ov-run-act-k">{actLabel(act.name)}</span>
          <code className="truncate" title={act.title}>
            {actKind(act.name) === 'edit' || actKind(act.name) === 'read' ? relPath(act.title, s.cwd) : act.title}
          </code>
        </span>
      ) : statusLine ? (
        <span className="ov-run-hint">
          <span className="truncate muted">{statusLine}</span>
        </span>
      ) : null}
    </button>
  );
});

/** Compact session list shown only when the user clicks a project row in ProjectPanel to inspect it */
function ProjectFilterList({ items, multi }: { items: readonly Item[]; multi: boolean }) {
  useLang();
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
  useEffect(() => {
    const onMode = (e: Event) => {
      const next = (e as CustomEvent<{ byBot?: boolean }>).detail?.byBot;
      if (typeof next === 'boolean') setByBot(next);
    };
    window.addEventListener('yi-console:ov-mode', onMode);
    return () => window.removeEventListener('yi-console:ov-mode', onMode);
  }, []);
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

  const now = useNow(cols.run.length > 0 || cols.attn.length > 0 ? 30_000 : 300_000);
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
  const triageTotal = extConfirms.length + cols.attn.length;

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

          {/* Actionable Triage Deck: external MCP confirmations + interactive session attention cards */}
          {triageTotal > 0 && (
            <section className="ov-fleet-sec ov-fleet-triage" aria-label={t('triageDeckTitle')}>
              <div className="ov-fleet-hd">
                <span className="sdot sdot-attn" />
                <h2 className="ov-fleet-title">{t('triageDeckTitle')}</h2>
                <span className="ov-fleet-cnt is-attn">{t('triagePendingCount', { n: triageTotal })}</span>
              </div>
              <div className="ov-triage-grid">
                {extConfirms.map((ec) => (
                  <ExtConfirmCard
                    key={`${ec.hostId}:${ec.c.confirmId}`}
                    item={ec}
                    multi={multi}
                    onResolved={removeExtConfirm}
                    onReload={reloadExtConfirms}
                  />
                ))}
                {cols.attn.map((x) => (
                  <SessionAttnCard key={`${x.hostId}::${x.s.id}`} x={x} multi={multi} now={now} />
                ))}
              </div>
            </section>
          )}

          {/* Compact Live Running Monitor: active sessions only (never duplicates Inbox review cards) */}
          {cols.run.length > 0 && (
            <section className="ov-fleet-sec ov-fleet-running" aria-label={t('liveRunningTitle')}>
              <div className="ov-fleet-hd">
                <span className="ov-live-dot" aria-hidden="true" />
                <h2 className="ov-fleet-title">{t('liveRunningTitle')}</h2>
                <span className="ov-fleet-cnt is-run">{cols.run.length}</span>
              </div>
              <div className="ov-run-grid">
                {cols.run.map((x) => (
                  <LiveRunCard key={`${x.hostId}::${x.s.id}`} x={x} multi={multi} now={now} />
                ))}
              </div>
            </section>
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
