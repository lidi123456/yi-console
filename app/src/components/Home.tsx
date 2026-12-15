import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getT, trErr, useLang } from '../i18n';
import { fmtAt, fmtLeft, limitName, limitResumeAt } from '../limit';
import { findSideChatParent, markSeen, needsAttention, projKey, relPath, unseenTurn, useNow, useSeenVersion } from '../overview';
import { permLabel } from '../perm';
import { sideChatTitle } from '../sideChat';
import { errorToast, navigate, onConsoleConfirmUpdated, openNewSession, useStore } from '../store';
import { rpc } from '../transport';
import type { HostEntry } from '../store';
import { agentCaps, isHostSession, sessionAcpAgent, sessionProjectDir, TOOL_LABEL, type PendingConsoleConfirm, type SessionInfo, type ToolKind } from '../types';
import { basename, fmtTokens, lsGet, lsSet, shortPath, timeAgo } from '../util';
import { openAccountManager } from './AccountManagerModal';
import { Icon, StatusSpinner, ToolBadge } from './Icon';
import { FeedPanel, ProjectPanel, QuotaDialog, WeekPanel } from './OverviewPanels';
import { openMenu } from './Overlay';
import { sessionMenu, showChanges, sideSessionMenu } from './SessionActions';
import { BotBoard } from './BotBoard';
import { mergeExternalConfirms, resolveExternalConfirmFlow, type ExtConfirmItem } from './extConfirmState';
import { useBots } from '../bots';

const t = getT('home');

/** One session on the board */
export interface Item {
  hostId: string;
  hostName: string;
  home?: string;
  s: SessionInfo;
  /** Present when `s` is a hidden side chat / AI review child session */
  parent?: SessionInfo;
}

type Col = 'attn' | 'run' | 'review' | 'rest';
const COLS: Col[] = ['attn', 'run', 'review', 'rest'];
/** Compact rows shown in the last column before "Show all" */
const REST_SHOWN = 6;

function colOf(x: Item): Col | null {
  const s = x.s;
  if (s.tool === 'files' || s.tool === 'browser') return x.parent ? null : 'rest';
  if (needsAttention(s)) return 'attn';
  // Terminal sessions stay "running" as long as their process lives, so they don't get a column of their own
  if (s.mode !== 'structured') return x.parent ? null : 'rest';
  if (s.status === 'running' || s.status === 'starting' || s.autoResume) return 'run';
  if (unseenTurn(x.hostId, s)) return 'review';
  // Idle / already-seen side chats stay out of the "Other" column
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

function colTitle(c: Col) {
  switch (c) {
    case 'attn':
      return t('colAttn');
    case 'run':
      return t('colRun');
    case 'review':
      return t('colReview');
    default:
      return t('colRest');
  }
}

const COL_DOT: Record<Col, string> = { attn: 'attn', run: 'busy', review: 'ok', rest: 'idle' };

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

/** Card shell: the whole card opens the session; buttons inside stop the click */
function Card({ x, edge, children, multi }: { x: Item; edge: string; children: React.ReactNode; multi: boolean }) {
  const s = x.s;
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === x.hostId)?.status.hello?.acpAgents);
  const acp = sessionAcpAgent(s, acpAgents);
  const title = x.parent ? sideChatTitle(s) : s.title || t('newSession');
  const parentTitle = x.parent ? x.parent.title || t('newSession') : '';
  return (
    <div
      className={`ov-card ov-e-${edge}${x.parent ? ' ov-card-side' : ''}`}
      role="button"
      tabIndex={0}
      onClick={() => open(x)}
      onContextMenu={(e) => openMenu(e, x.parent ? sideSessionMenu(x.hostId, s, x.parent) : sessionMenu(x.hostId, s))}
      onKeyDown={(e) => e.key === 'Enter' && e.target === e.currentTarget && open(x)}
    >
      <div className="ov-card-top">
        <ToolBadge tool={s.agent ?? s.tool} size={22} label={acp?.name || s.acpAgentName} color={acp?.color} />
        <div className="min0 grow">
          <div className="ov-card-title">
            {x.parent && (
              <span className={`ov-side-tag${s.review ? ' is-review' : ''}`}>
                <Icon name={s.review ? 'review' : 'sideChat'} size={10} />
                {s.review ? t('reviewBadge') : t('sideChatBadge')}
              </span>
            )}
            {title}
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
            <span className="truncate" title={s.cwd}>
              {shortPath(s.cwd, x.home)}
            </span>
          </div>
        </div>
        {edge === 'ok' && <span className="ov-unread" />}
      </div>
      {children}
    </div>
  );
}

const stop = (e: React.SyntheticEvent) => e.stopPropagation();

const AttnCard = memo(function AttnCard({ x, multi }: { x: Item; multi: boolean }) {
  const s = x.s;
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
  // Answer from the card only when this is the only request, a plain approval, and not a read-only AI review side chat
  // (AI review approvals must open in the review pane so full arguments and original option labels are visible)
  const inline = !s.review && p && !p.question && s.pendingPermissions === 1 && allow && reject ? { p, allow, reject } : null;
  const more = Math.max(0, s.pendingPermissions - 1);
  return (
    <Card x={x} edge={err ? 'err' : 'attn'} multi={multi}>
      {s.pendingPermissions > 0 && (
        <div className="ov-ask">
          <span className="muted small">
            {p?.question ? t('asksAQuestion') : p?.detailKind === 'command' ? t('wantsToRun') : p?.detailKind === 'file' ? t('wantsToEdit') : t('wantsApproval')}
            {p && ` · ${timeAgo(p.at)}`}
            {more > 0 && ` · ${t('morePending', { n: more })}`}
          </span>
          {p && (
            <code className={p.question ? 'ov-ask-q' : ''}>
              {p.detailKind === 'file' && p.detail ? relPath(p.detail, s.cwd) : p.detail || trErr(p.title, p.titleDetail)}
            </code>
          )}
        </div>
      )}
      {s.restartInterrupted && !s.pendingPermissions && <div className="ov-tags"><span className="ov-chip warn">{t('cutOffByRestart')}</span></div>}
      {paused && (
        <>
          <div className="ov-tags">
            <span className="ov-chip warn">{t('autoResumePaused')}</span>
            <span className="ov-chip">{t('consecutiveLimitHits', { n: paused.hits })}</span>
          </div>
          {pausedSub && <div className="ov-limit-sub">{pausedSub}</div>}
        </>
      )}
      {err && <div className="ov-tags"><span className="ov-chip err">{t('exitedWithError')}</span></div>}
      <div className="ov-acts" onClick={stop}>
        {inline ? (
          <>
            <button className="btn small subtle" onClick={() => answer(x, inline.p.requestId, inline.reject.id)}>
              {t('reject')}
            </button>
            <button className="btn small subtle" onClick={() => open(x)}>
              {t('open')}
            </button>
            <button className="btn small ov-allow-btn" onClick={() => answer(x, inline.p.requestId, inline.allow.id)}>
              {t('allow')}
            </button>
          </>
        ) : s.pendingPermissions > 0 ? (
          <button className="btn small ov-allow-btn" onClick={() => open(x)}>
            {p?.question ? t('answer') : t('openApprovals')}
          </button>
        ) : s.restartInterrupted ? (
          <>
            <button className="btn small subtle" onClick={() => interrupted(x, 'dismiss')}>
              {t('dismiss')}
            </button>
            <button className="btn small ov-allow-btn" onClick={() => interrupted(x, 'continue')}>
              {t('continueTurn')}
            </button>
          </>
        ) : paused ? (
          <>
            <button className="btn small subtle" onClick={() => autoResumeAct(x, 'dismiss')}>
              {t('dismiss')}
            </button>
            <button className="btn small ov-allow-btn" onClick={() => autoResumeAct(x, 'restore')}>
              {pausedReady ? t('restoreAndContinue') : t('restoreAutoResume')}
            </button>
          </>
        ) : (
          <button className="btn small primary" onClick={() => open(x)}>
            {t('open')}
          </button>
        )}
      </div>
    </Card>
  );
});

/** mm:ss until `at`, ticking every second while visible */
function Countdown({ at }: { at: number }) {
  const now = useNow(1000);
  const left = Math.max(0, Math.round((at - now) / 1000));
  const h = Math.floor(left / 3600);
  const m = Math.floor((left % 3600) / 60);
  const sec = String(left % 60).padStart(2, '0');
  return <span className="ov-timer">{h > 0 ? `${h}:${String(m).padStart(2, '0')}:${sec}` : `${m}:${sec}`}</span>;
}

const RunCard = memo(function RunCard({ x, multi, now }: { x: Item; multi: boolean; now: number }) {
  const s = x.s;
  const turn = s.turn && !s.turn.endedAt ? s.turn : undefined;
  const a = turn?.activity;
  const files = turn?.filesChanged ?? 0;
  const cost = s.usage.costUsd ? `$${s.usage.costUsd.toFixed(2)}` : '';
  const tokens = s.usage.inputTokens + s.usage.outputTokens + s.usage.cacheReadTokens + s.usage.cacheWriteTokens;
  const bg = s.backgroundTasks?.length ?? 0;
  const queued = s.queued?.length ?? 0;
  const runMetaParts = [
    s.model ? (s.effort ? `${s.model} · ${s.effort}` : s.model) : '',
    s.permissionMode && s.permissionMode !== 'default' ? permLabel(s.permissionMode) : '',
    queued > 0 ? t('queued', { n: queued }) : '',
  ].filter(Boolean);
  return (
    <Card x={x} edge={s.autoResume ? 'attn' : 'busy'} multi={multi}>
      {a && (
        <div className="ov-act">
          <span className="ov-act-k">{actLabel(a.name)}</span>
          <code title={a.title}>{actKind(a.name) === 'edit' || actKind(a.name) === 'read' ? relPath(a.title, s.cwd) : a.title}</code>
        </div>
      )}
      {(s.autoResume || bg > 0) && (
        <div className="ov-tags">
          {s.autoResume && <span className="ov-chip warn">{t('usageLimitReached')}</span>}
          {bg > 0 && <span className="ov-chip busy">{t('backgroundTasks', { n: bg })}</span>}
        </div>
      )}
      {s.contextPercent != null && !s.autoResume && (
        <div className="ov-ctx">
          <div className="ov-bar">
            <i style={{ width: `${Math.min(100, Math.max(0, s.contextPercent))}%` }} />
          </div>
          <span>{Math.round(s.contextPercent)}%</span>
        </div>
      )}
      <div className="ov-foot">
        {s.autoResume ? (
          <>
            <span>{t('continuesIn')}</span>
            <span className="grow" />
            <Countdown at={s.autoResume.at} />
          </>
        ) : (
          <>
            <span className="truncate">
              {[
                runMetaParts[0],
                turn ? (minutes(now - turn.startedAt) ? t('runningFor', { n: minutes(now - turn.startedAt) }) : t('justStarted')) : s.status === 'starting' ? t('starting') : '',
                turn ? (files ? t('filesChanged', { count: files }) : t('noFilesChanged')) : '',
                ...runMetaParts.slice(1),
              ]
                .filter(Boolean)
                .join(' · ')}
            </span>
            <span className="grow" />
            <span className="ov-foot-cost">{cost || (tokens ? `${fmtTokens(tokens)} tok` : '')}</span>
          </>
        )}
      </div>
    </Card>
  );
});

const ReviewCard = memo(function ReviewCard({ x, multi }: { x: Item; multi: boolean }) {
  const s = x.s;
  const turn = s.turn!;
  const files = turn.filesChanged ?? 0;
  const read = () => markSeen([{ hostId: x.hostId, sessionId: s.id, endedAt: turn.endedAt }]);
  return (
    <Card x={x} edge="ok" multi={multi}>
      {turn.rejected && (
        <div className="ov-tags">
          <span className="ov-chip err" title={turn.rejected}>
            {t('rejected', { v: relPath(turn.rejected, s.cwd) })}
          </span>
        </div>
      )}
      <div className="ov-foot">
        <span>
          {t('finishedAgo', { v: timeAgo(turn.endedAt!) })}
          {` · ${minutes(turn.endedAt! - turn.startedAt) ? t('took', { n: minutes(turn.endedAt! - turn.startedAt) }) : t('tookUnderAMinute')}`}
          {` · ${files ? t('filesChanged', { count: files }) : t('noFilesChanged')}`}
        </span>
      </div>
      <div className="ov-acts" onClick={stop}>
        <button className="btn small subtle" onClick={read}>
          {t('markRead')}
        </button>
        {files > 0 ? (
          <button className="btn small" onClick={() => showChanges(x.hostId, x.parent ? x.parent.id : s.id, x.parent ? s.cwd : undefined)}>
            {t('viewChanges')}
          </button>
        ) : (
          <button className="btn small" onClick={() => open(x)}>
            {t('open')}
          </button>
        )}
      </div>
    </Card>
  );
});

const MiniRow = memo(function MiniRow({ x }: { x: Item }) {
  const s = x.s;
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === x.hostId)?.status.hello?.acpAgents);
  const acp = sessionAcpAgent(s, acpAgents);
  const live = s.tool !== 'files' && s.tool !== 'browser' && (s.status === 'running' || s.status === 'starting');
  return (
    <button
      className="ov-mini"
      onClick={() => open(x)}
      onContextMenu={(e) => openMenu(e, sessionMenu(x.hostId, s))}
      title={`${s.title || t('newSession')}\n${s.tool === 'browser' ? (s.browser?.profileName || '') : s.cwd}`}
    >
      <ToolBadge tool={s.agent ?? s.tool} size={16} label={acp?.name || s.acpAgentName} color={acp?.color} />
      <span className="ov-mini-t truncate">
        {s.title || `${t('newSession')} · ${s.tool === 'browser' ? (s.browser?.profileName || '') : basename(s.cwd)}`}
      </span>
      {live && <span className="sdot sdot-ok" />}
      <span className="ov-mini-w">{timeAgo(s.updatedAt)}</span>
    </button>
  );
});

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

function Column({
  col,
  items,
  extConfirms,
  onResolvedExtConfirm,
  onReloadExtConfirms,
  multi,
  now,
  shown,
}: {
  col: Col;
  items: Item[];
  extConfirms?: ExtConfirmItem[];
  onResolvedExtConfirm?: (hostId: string, confirmId: string) => void;
  onReloadExtConfirms?: () => Promise<void>;
  multi: boolean;
  now: number;
  shown: boolean;
}) {
  const [all, setAll] = useState(false);
  const rest = col === 'rest';
  const extList = col === 'attn' ? (extConfirms ?? []) : [];
  const totalCount = items.length + extList.length;
  const list = rest && !all ? items.slice(0, REST_SHOWN) : items;
  return (
    <section className={`ov-col ov-col-${col}${totalCount > 0 ? ' has-items' : ''}${shown ? ' ov-show' : ''}`}>
      <div className="ov-col-h">
        {col === 'run' ? <StatusSpinner size={12} /> : <span className={`sdot sdot-${COL_DOT[col]}`} />}
        <span>{colTitle(col)}</span>
        <span className="ov-n">{totalCount}</span>
        {col === 'review' && items.length > 0 && (
          <button className="ov-col-act" onClick={() => markSeen(items.map((x) => ({ hostId: x.hostId, sessionId: x.s.id, endedAt: x.s.turn?.endedAt })))}>
            {t('markAllRead')}
          </button>
        )}
      </div>
      {totalCount === 0 && (
        <div className="ov-empty">
          {col === 'attn' ? t('emptyAttn') : col === 'run' ? t('emptyRun') : col === 'review' ? t('emptyReview') : t('emptyRest')}
        </div>
      )}
      {totalCount > 0 && (
        <div className={`ov-col-list${rest && all ? ' ov-col-list-all' : ''}`}>
          {extList.map((ec) => (
            <ExtConfirmCard
              key={`${ec.hostId}:${ec.c.confirmId}`}
              item={ec}
              multi={multi}
              onResolved={onResolvedExtConfirm!}
              onReload={onReloadExtConfirms!}
            />
          ))}
          {list.map((x) =>
            col === 'attn' ? (
              <AttnCard key={x.hostId + x.s.id} x={x} multi={multi} />
            ) : col === 'run' ? (
              <RunCard key={x.hostId + x.s.id} x={x} multi={multi} now={now} />
            ) : col === 'review' ? (
              <ReviewCard key={x.hostId + x.s.id} x={x} multi={multi} />
            ) : (
              <MiniRow key={x.hostId + x.s.id} x={x} />
            ),
          )}
        </div>
      )}
      {/* Outside the list so it stays in view while the expanded list scrolls */}
      {rest && items.length > REST_SHOWN && (
        <button className="ov-more" onClick={() => setAll(!all)}>
          {all ? t('showLess') : t('showAll', { n: items.length })}
        </button>
      )}
    </section>
  );
}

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
            {st === 'connecting' ? (
              <StatusSpinner size={11} />
            ) : (
              <span className={`sdot sdot-${st === 'connected' ? 'ok' : st === 'error' ? 'err' : 'idle'}`} />
            )}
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
  const [tab, setTab] = useState<Col | null>(null);
  // The board by session or by Bot; the Bot view is offered once there is a Bot (here or on a remote desktop)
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

  const counts = useMemo(() => {
    const c: Record<string, number> = {};
    for (const x of hostItems) c[x.hostId] = (c[x.hostId] ?? 0) + 1;
    return c;
  }, [hostItems]);

  const cols = useMemo(() => {
    const by: Record<Col, Item[]> = { attn: [], run: [], review: [], rest: [] };
    for (const x of all) {
      const dir = sessionProjectDir(x.parent ?? x.s);
      if (filter && projKey(x.hostId, dir) !== filter) continue;
      const c = colOf(x);
      if (c) by[c].push(x);
    }
    // Oldest request first: it has waited longest. The rest newest first (the list arrives sorted that way)
    by.attn.sort((a, b) => (a.s.pending?.at ?? a.s.updatedAt) - (b.s.pending?.at ?? b.s.updatedAt));
    by.review.sort((a, b) => (b.s.turn?.endedAt ?? 0) - (a.s.turn?.endedAt ?? 0));
    for (const c of COLS) if (c !== 'attn' && c !== 'review') by[c].sort((a, b) => b.s.updatedAt - a.s.updatedAt);
    return by;
    // seenV: unseenTurn reads the seen marks
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [all, filter, seenV]);

  // Elapsed minutes on running cards and "x ago" texts: every 30 s while something runs, else every 5 minutes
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
          // Transient RPC failure or older daemon: keep prior entries for this host until an authoritative response arrives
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

  const attnTotal = cols.attn.length + extConfirms.length;
  const multi = hosts.length > 1;
  const limited = all.some((x) => x.s.autoResume || x.s.autoResumePaused || (x.s.limitHits ?? 0) > 0);
  const shownTab = tab ?? (attnTotal > 0 ? 'attn' : COLS.find((c) => cols[c].length > 0) ?? 'attn');
  const accountStats = useMemo(() => {
    void lang;
    let total = 0;
    const lines: string[] = [];
    for (const h of connected) {
      const parts: string[] = [];
      const hAgents = h.status.hello?.agents;
      if (hAgents && hAgents.length > 0) {
        for (const ai of hAgents) {
          if (ai.capabilities.authMode === 'none') continue;
          const cnt = ai.accountCount ?? 0;
          total += cnt;
          const label = ai.displayName || TOOL_LABEL[ai.id as ToolKind] || ai.id;
          if (ai.activeAccountLabel) parts.push(`${label}: ${ai.activeAccountLabel}`);
          else if (cnt > 0) parts.push(`${label} (${cnt})`);
        }
      } else {
        for (const ti of h.status.hello?.tools ?? []) {
          if (agentCaps(ti.kind).authMode === 'none') continue;
          const cnt = ti.accountCount ?? 0;
          total += cnt;
          if (ti.activeAccountLabel) parts.push(`${TOOL_LABEL[ti.kind]}: ${ti.activeAccountLabel}`);
          else if (cnt > 0) parts.push(`${TOOL_LABEL[ti.kind]} (${cnt})`);
        }
      }
      if (parts.length) lines.push(connected.length > 1 ? `${h.config.name} · ${parts.join(' · ')}` : parts.join(' · '));
    }
    return { total, tip: lines.length ? lines.join('\n') : t('accountsTip') };
  }, [connected, lang]);

  const openAccounts = () => {
    const rememberedHost = lsGet('last-host', '');
    const hostHasAccounts = (h: (typeof connected)[number]) => {
      const hAgents = h.status.hello?.agents;
      if (hAgents && hAgents.length > 0) {
        return hAgents.some((ai) => ai.capabilities.authMode !== 'none' && (ai.accountCount ?? 0) > 0);
      }
      return (h.status.hello?.tools ?? []).some((ti) => agentCaps(ti.kind).authMode !== 'none' && (ti.accountCount ?? 0) > 0);
    };
    const targetHost =
      connected.find((h) => h.config.id === rememberedHost) ??
      connected.find(hostHasAccounts) ??
      connected[0];
    if (!targetHost) return;
    const targetAgents = targetHost.status.hello?.agents;
    const lastTool = lsGet<ToolKind>('last-tool', 'claude');
    let pickTool: ToolKind | undefined;
    if (targetAgents && targetAgents.length > 0) {
      const manageable = targetAgents.filter((ai) => ai.capabilities.authMode !== 'none');
      pickTool =
        (manageable.some((ai) => ai.id === lastTool && (ai.available || (ai.accountCount ?? 0) > 0))
          ? lastTool
          : undefined) ??
        (manageable.find((ai) => (ai.accountCount ?? 0) > 0)?.id as ToolKind | undefined) ??
        (manageable.find((ai) => ai.available)?.id as ToolKind | undefined);
    } else {
      const hostTools = targetHost.status.hello?.tools ?? [];
      const canManage = (k: ToolKind) => agentCaps(k).authMode !== 'none';
      pickTool =
        (canManage(lastTool) && hostTools.some((ti) => ti.kind === lastTool && (ti.available || (ti.accountCount ?? 0) > 0))
          ? lastTool
          : undefined) ??
        hostTools.find((ti) => canManage(ti.kind) && (ti.accountCount ?? 0) > 0)?.kind ??
        hostTools.find((ti) => canManage(ti.kind) && ti.available)?.kind;
    }
    openAccountManager({ hostId: targetHost.config.id, tool: pickTool });
  };

  const filterName = useMemo(() => {
    if (!filter) return '';
    const x = hostItems.find((i) => projKey(i.hostId, sessionProjectDir(i.s)) === filter);
    const dir = x ? sessionProjectDir(x.s) : '';
    return x ? (multi ? `${basename(dir)} · ${x.hostName}` : basename(dir)) : '';
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [filter, hostItems, multi, lang]);

  return (
    <>
    <div className="page ov-page">
      <div className="ov-head">
        <div className="ov-head-left">
          <div className="ov-head-title-row">
            <h1>{t('overview')}</h1>
          </div>
          <div className="ov-head-meta">
            {(cols.run.length > 0 || attnTotal > 0) && (
              <span className="ov-sub">
                {cols.run.length > 0 && t('runningCount', { n: cols.run.length })}
                {cols.run.length > 0 && attnTotal > 0 && ' · '}
                {attnTotal > 0 && <b>{t('attnCount', { n: attnTotal })}</b>}
              </span>
            )}
            {hosts.length > 0 && <HostLine hosts={hosts} counts={counts} />}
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
            <button className="btn subtle" onClick={openAccounts} title={accountStats.tip}>
              <Icon name="key" size={13} />
              <span>{t('accounts')}</span>
              {accountStats.total > 0 && <span className="ov-acc-cnt">{accountStats.total}</span>}
            </button>
          )}
          {connected.length > 0 && (
            <button className="btn subtle" onClick={() => setQuota(true)} title={limited ? t('aToolHitItsLimit') : undefined}>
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
      <div className="ov-tabs">
        {COLS.map((c) => {
          const n = c === 'attn' ? attnTotal : cols[c].length;
          return (
            <button key={c} className={`${c === shownTab ? 'on' : ''}${c === 'attn' && n ? ' attn' : ''}`} onClick={() => setTab(c)}>
              {c === 'rest' ? t('tabRest') : colTitle(c)}
              <span className="ov-n">{n}</span>
            </button>
          );
        })}
      </div>
      {filter && (
        <div className="ov-filterbar">
          <span>{t('onlyProject', { name: filterName })}</span>
          <button onClick={() => setFilter(null)}>
            {t('showEverything')} <Icon name="x" size={12} />
          </button>
        </div>
      )}
      <div className="ov-board">
        {COLS.map((c) => (
          <Column
            key={c}
            col={c}
            items={cols[c]}
            extConfirms={c === 'attn' ? extConfirms : undefined}
            onResolvedExtConfirm={removeExtConfirm}
            onReloadExtConfirms={reloadExtConfirms}
            multi={multi}
            now={now}
            shown={c === shownTab}
          />
        ))}
      </div>
      </>
      )}

      {(hostItems.length > 0 || connected.length > 0) && (
        <div className="ov-lower">
          <ProjectPanel items={hostItems} filter={filter} setFilter={setFilter} multi={multi} />
          <div className="ov-lower-r">
            <FeedPanel items={all} now={now} />
            <WeekPanel hosts={connected} />
          </div>
        </div>
      )}
    </div>
    {quota && <QuotaDialog hosts={connected} onClose={() => setQuota(false)} />}
    </>
  );
}
