import { useContext, useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import type { GatewayEvent } from '../../gatewayFold';
import { getT, trErr, trKey, useLang } from '../../i18n';
import { sessionImageCache } from '../../imageCache';
import { limitHead, limitOutcome, limitResumeAt } from '../../limit';
import { viewEntries, type PlanState } from '../../plan';
import { rpcErrorDetail, rpcErrorKey, rpcErrorMessage, type ErrorDetail } from '../../rpcError';
import { errorToast, navigate, toast, useStore } from '../../store';
import { openSubagentInspector } from '../../subagentTab';
import { rpc } from '../../transport';
import {
  sessionToolLabel as formatSessionToolLabel,
  TOOL_LABEL,
  type ConsoleActionEvent,
  type HubEvent,
  type ImageRef,
  type MemoryEntry,
  type MemoryEvent,
  type MemoryListResponse,
  type PermissionOption,
  type PlanEntry,
  type Question,
  type QuestionAnswer,
  type SessionInfo,
} from '../../types';
import { Icon } from '../Icon';
import { imageMenu } from '../ImageMenu';
import { openImage } from '../Lightbox';
import { MemoryEditorModal, type MemoryEditorInit } from '../MemoryView';
import { asyncAnswer, asyncAnswers, QuestionCard } from '../QuestionCard';
import { handoffSession } from '../SessionActions';
import { DesktopCtx, SubagentCtx, type AsyncAsk, type Item } from './contexts';
import { CopyPre } from './markdown';
import { gatewayText } from './toolMeta';

const t = getT('chatView');

export function fmtDur(ms: number) {
  const s = Math.max(0, Math.round(ms / 1000));
  return s < 60
    ? t('durSec', { s })
    : t('durMinSec', { m: Math.floor(s / 60), s: String(s % 60).padStart(2, '0') });
}

/** Current time refreshed every second, only enabled when something needs a timer */
export function useNow(on: boolean) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!on) return;
    setNow(Date.now());
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [on]);
  return now;
}

const ktok = (n: number) => (n >= 1000 ? `${(n / 1000).toFixed(n >= 10000 ? 0 : 1)}k` : String(n));

/** Usage limit line in the timeline; the countdown and buttons live in `LimitDock` above the input box */
export function LimitNote({ it, live, hostId, info }: { it: Extract<Item, { k: 'limit' }>; live: boolean; hostId?: string; info?: SessionInfo }) {
  useLang();
  const connected = useStore((s) => !!hostId && s.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
  const [busy, setBusy] = useState(false);
  const resets = it.last.resetsAt ?? it.hit?.resetsAt;
  const tail = limitOutcome(it.last, live);
  const ok = it.last.phase === 'resumed';
  const isPausedRepeated = it.last.phase === 'skipped' && it.last.reason === 'repeated';
  const isCancelledUser = it.last.phase === 'cancelled' && it.last.reason === 'user';
  const watchTime = live && !!info && !info.autoResume && (isPausedRepeated || isCancelledUser);
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!watchTime) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 10_000);
    return () => clearInterval(timer);
  }, [watchTime, resets]);
  const busySession = info && (info.status === 'running' || info.status === 'starting' || info.status === 'waiting-permission');
  const resumeAt = limitResumeAt(resets);
  const alreadyReset = resumeAt != null && now >= resumeAt;
  const canRestore =
    live &&
    !!hostId &&
    !!info &&
    !info.autoResume &&
    !busySession &&
    info.mode === 'structured' &&
    (isPausedRepeated || (isCancelledUser && resumeAt != null && now < resumeAt));
  // The latest limit with no automatic continue pending (that one has the button in LimitDock): offer another tool.
  // Not after it was handed off already, or the user carried on in this session
  const settled =
    ok ||
    (it.last.phase === 'cancelled' &&
      (it.last.reason === 'handoff' ||
        it.last.reason === 'manual' ||
        it.last.reason === 'account_switched' ||
        it.last.reason === 'rate_limit_failover'));
  const offer = live && !settled && !!hostId && !!info && !info.autoResume && info.mode === 'structured';
  const restore = async () => {
    if (!hostId || !info) return;
    setBusy(true);
    try {
      await rpc(hostId, 'session.autoResume', { sessionId: info.id, action: 'restore' });
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className={`note limit-note ${ok ? 'note-muted' : 'limit-note-warn'}`}>
      <Icon name="clock" size={13} />
      <span>
        {limitHead(it.hit ?? it.last, resets)}
        {tail && t('limitTailSep', { tail })}
      </span>
      {canRestore && (
        <button className="btn small" disabled={!connected || busy} onClick={restore}>
          {isPausedRepeated && alreadyReset ? t('restoreAndContinue') : t('restoreAutoResume')}
        </button>
      )}
      {offer && (
        <button className="btn small" onClick={() => handoffSession(hostId!, info!, { limit: true })}>
          {t('continueInAnotherTool')}
        </button>
      )}
    </div>
  );
}

/** Continue with another tool: in the original session where the work went, in the new one where it came from */
export function HandoffNote({ ev, hostId }: { ev: HubEvent & { kind: 'handoff' }; hostId?: string }) {
  const target = useStore((s) => (hostId ? (s.sessions[hostId] ?? []).find((x) => x.id === ev.sessionId) : undefined));
  const hello = useStore((s) => (hostId ? s.hosts.find((h) => h.config.id === hostId)?.status.hello : undefined));
  const agents = hello?.agents;
  const acpAgents = hello?.acpAgents;
  const exists = !!target;
  const tool = target
    ? formatSessionToolLabel(target, acpAgents, agents)
    : formatSessionToolLabel({ agent: ev.agent, tool: ev.tool, acpAgentId: ev.acpAgentId }, acpAgents, agents);
  return (
    <div className="note note-muted handoff-note">
      <Icon name="forward" size={13} />
      <span>{ev.to ? t('handedOffTo', { tool }) : t('tookOverFrom', { tool })}</span>
      {exists && (
        <button className="btn small" onClick={() => navigate({ kind: 'session', hostId: hostId!, sessionId: ev.sessionId })}>
          {ev.to ? t('openNewSession') : t('openOriginalSession')}
        </button>
      )}
    </div>
  );
}

/** Account switch within the same session (manual, host-active change, or automatic rate-limit failover) */
export function AccountSwitchedNote({ ev }: { ev: HubEvent & { kind: 'account_switched' } }) {
  const msg =
    ev.reason === 'rate_limit'
      ? ev.fromLabel
        ? t('accountSwitchedLimit', { from: ev.fromLabel, to: ev.toLabel })
        : t('accountSwitchedLimitNoFrom', { to: ev.toLabel })
      : ev.reason === 'host_active'
        ? ev.fromLabel
          ? t('accountSwitchedHost', { from: ev.fromLabel, to: ev.toLabel })
          : t('accountSwitchedHostNoFrom', { to: ev.toLabel })
        : ev.fromLabel
          ? t('accountSwitchedManual', { from: ev.fromLabel, to: ev.toLabel })
          : t('accountSwitchedManualNoFrom', { to: ev.toLabel });
  const ctxKey =
    ev.contextCarried === 'native_resume'
      ? 'accountContextNative'
      : ev.contextCarried === 'summary_injected'
        ? 'accountContextSummary'
        : 'accountContextFresh';
  return (
    <div className="note note-muted handoff-note">
      <Icon name="key" size={13} />
      <span>{msg}</span>
      <span className="acc-badge">{t(ctxKey)}</span>
    </div>
  );
}

/** Context compaction: a spinner while running, replaced in place with the result when done (auto/manual, tokens before/after, duration) */
export function CompactNote({ ev, live }: { ev: HubEvent & { kind: 'compact' }; live: boolean }) {
  useLang();
  const active = live && ev.phase === 'start';
  const sinceRef = useRef<number | null>(active ? Date.now() : null);
  if (active && sinceRef.current == null) sinceRef.current = Date.now();
  if (!active && sinceRef.current != null) sinceRef.current = null;
  const now = useNow(active);

  if (ev.phase === 'start') {
    const sec = active ? Math.max(0, Math.floor((now - (sinceRef.current ?? now)) / 1000)) : 0;
    const elapsed =
      sec >= 1
        ? sec >= 60
          ? t('durMinSec', { m: Math.floor(sec / 60), s: sec % 60 })
          : t('durSec', { s: sec })
        : '';
    return (
      <div className="note note-muted compact-note">
        {live ? (
          <>
            <span className="spinner" />
            <span>
              {t('compactingContext')}
              {elapsed ? ` ${elapsed}` : ''}
            </span>
            {sec >= 30 && <span className="compact-note-hint">· {t('compactingContextWait')}</span>}
          </>
        ) : (
          t('compactionDidNotFinish')
        )}
      </div>
    );
  }
  if (ev.phase === 'failed') return <div className="note note-err">{t('contextCompactionFailed')}</div>;
  const how = ev.trigger === 'auto' ? t('auto') : ev.trigger === 'manual' ? t('manual') : '';
  const parts: string[] = [how ? t('contextCompactedHow', { how }) : t('contextCompacted')];
  if (ev.preTokens != null && ev.postTokens != null) parts.push(`${ktok(ev.preTokens)} → ${ktok(ev.postTokens)} tokens`);
  else if (ev.preTokens != null) parts.push(t('tokensBefore', { v: ktok(ev.preTokens) }));
  if (ev.durationMs != null) parts.push(t('s', { v: Math.max(1, Math.round(ev.durationMs / 1000)) }));
  return <div className="note note-muted compact-note">{parts.join(' · ')}</div>;
}

/** Fetch images on demand and cache them inside a byte-bounded LRU */
function loadImage(hostId: string, sessionId: string, img: ImageRef) {
  const key = `${hostId}/${sessionId}/${img.id}`;
  return sessionImageCache.getOrLoad(key, () =>
    rpc<{ mimeType: string; data: string }>(hostId, 'session.image', { sessionId, imageId: img.id }).then(
      (r) => `data:${r.mimeType};base64,${r.data}`,
    ),
  );
}

export async function loadSessionImageData(
  hostId: string,
  sessionId: string,
  img: ImageRef,
): Promise<{ mimeType: string; data: string; url: string }> {
  const url = await loadImage(hostId, sessionId, img);
  const comma = url.indexOf(',');
  const semi = url.indexOf(';');
  const mimeType = semi > 5 ? url.slice(5, semi) : img.mimeType;
  const data = comma >= 0 ? url.slice(comma + 1) : '';
  return { mimeType, data, url };
}

export function MsgImage({ hostId, sessionId, img }: { hostId: string; sessionId: string; img: ImageRef }) {
  const [src, setSrc] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    let alive = true;
    loadImage(hostId, sessionId, img)
      .then((s) => alive && setSrc(s))
      .catch(() => alive && setFailed(true));
    return () => {
      alive = false;
    };
  }, [hostId, sessionId, img.id]);
  if (failed) return <div className="msg-img msg-img-missing">{t('imageUnavailable')}</div>;
  if (!src) return <div className="msg-img msg-img-loading" />;
  return (
    <button
      className="msg-img"
      title={t('clickToZoomRightClick')}
      onClick={() => openImage(src, { hostId, sessionId })}
      onContextMenu={(e) => imageMenu(e, src, { target: { hostId, sessionId } })}
    >
      <img src={src} alt="" />
    </button>
  );
}

export function DesktopShots({ ev }: { ev: GatewayEvent }) {
  const ctx = useContext(DesktopCtx);
  if (!ev.images?.length || !ctx) return null;
  return <div className="computer-use-images">{ev.images.map((img) => <MsgImage key={img.id} hostId={ctx.hostId} sessionId={ctx.sessionId} img={img} />)}</div>;
}

export function PlanList({ entries }: { entries: PlanEntry[] }) {
  return (
    <>
      {entries.map((e, i) => (
        <div key={i} className={`plan-item ${e.status}`}>
          <span className={`plan-box ${e.status}`} aria-hidden="true">
            {e.status === 'completed' ? <Icon name="check" size={10} /> : e.status === 'in_progress' ? <i className="plan-box-dot" /> : null}
          </span>
          <span>{e.content}</span>
        </div>
      ))}
    </>
  );
}

/** Task list card in the timeline: collapses into one line when everything is done; click to see the details */
export function Plan({ plan, busy }: { plan: PlanState; busy: boolean }) {
  const entries = viewEntries(plan, busy);
  const done = entries.filter((e) => e.status === 'completed').length;
  const all = entries.length > 0 && done === entries.length;
  const [open, setOpen] = useState<boolean | null>(null);
  const shown = open ?? !all;
  return (
    <div className="tl tl-tool ok tl-plan">
      <span className="tl-dot" />
      <div className="tl-main">
        <button className="tl-head plan-head" onClick={() => setOpen(!shown)} title={shown ? t('collapse') : t('expand')}>
          <span className="tl-name">{t('todo')}</span>
          {plan.title && <span className="plan-title truncate">{plan.title}</span>}
          <span className="tl-arg">{all ? t('done', { done, length: entries.length }) : `(${done}/${entries.length})`}</span>
          <span className={`chev ${shown ? 'open' : ''}`}>
            <Icon name="chevron" size={11} />
          </span>
        </button>
        {shown && (
          <div className="tl-res">
            <span className="tl-elbow" />
            <div className="tl-res-body">
              <PlanList entries={entries} />
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

/** Card for an async question: interactive while waiting (the answer is sent as an ordinary message), otherwise its outcome */
export function AsyncAskCard({
  ask,
  tool,
  toolLabel,
  skipped,
  onSend,
  onSkip,
  compact,
}: {
  ask: AsyncAsk;
  tool?: SessionInfo['tool'];
  toolLabel?: string;
  skipped?: boolean;
  onSend?: (text: string) => Promise<void> | void;
  onSkip?: () => void;
  compact?: boolean;
}) {
  const name = toolLabel || (tool ? (TOOL_LABEL[tool] ?? tool) : 'AI');
  if (ask.answer !== undefined || skipped)
    return (
      <QuestionCard
        title={t('questionFromAi', { name })}
        questions={ask.questions}
        resolved={ask.answer !== undefined ? { optionId: 'answer', answers: asyncAnswers(ask.questions, ask.answer) } : { optionId: 'skip', answers: [] }}
      />
    );
  return (
    <QuestionCard
      title={t('aiIsWaitingForYourAnswer', { name })}
      questions={ask.questions}
      compact={compact}
      submitLabel={t('sendAnswer')}
      onSubmit={onSend ? (a) => onSend(asyncAnswer(ask.questions, a)) : undefined}
      onSkip={onSkip}
    />
  );
}

export function PermissionCard({
  it,
  onAnswer,
  compact,
}: {
  it: {
    requestId: string;
    title: string;
    titleDetail?: ErrorDetail | null;
    toolName: string;
    input: unknown;
    options: PermissionOption[];
    resolved?: string;
    questions?: Question[];
    answers?: QuestionAnswer[];
  };
  onAnswer?: (requestId: string, optionId: string, answers?: QuestionAnswer[]) => void | Promise<void>;
  compact?: boolean;
}) {
  if (it.questions?.length)
    return (
      <QuestionCard
        title={it.title}
        titleDetail={it.titleDetail}
        questions={it.questions}
        compact={compact}
        resolved={it.resolved ? { optionId: it.resolved, answers: it.answers ?? [] } : undefined}
        onSubmit={onAnswer ? (a) => onAnswer(it.requestId, 'answer', a) : undefined}
        onSkip={onAnswer ? () => onAnswer(it.requestId, 'skip') : undefined}
      />
    );
  return <PermissionBody it={it} onAnswer={onAnswer} compact={compact} />;
}

function PermissionBody({
  it,
  onAnswer,
  compact,
}: {
  it: { requestId: string; title: string; titleDetail?: ErrorDetail | null; toolName: string; input: unknown; options: PermissionOption[]; resolved?: string };
  onAnswer?: (requestId: string, optionId: string) => void | Promise<void>;
  compact?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [showInput, setShowInput] = useState(false);
  const [folded, setFolded] = useState(false);
  const optLabel = (o: PermissionOption) => (o.labelKey ? trKey(o.labelKey, o.label) : o.label);
  const resolvedOpt = it.resolved ? it.options.find((o) => o.id === it.resolved) : undefined;
  const resolvedLabel = it.resolved
    ? it.resolved === 'cancelled'
      ? t('cancelled')
      : resolvedOpt
        ? optLabel(resolvedOpt)
        : it.resolved
    : null;
  const cmd = (it.input as any)?.command;
  return (
    <div className={`perm-card ${it.resolved ? 'resolved' : ''} ${compact ? 'compact' : ''} ${folded ? 'folded' : ''}`}>
      <div className="perm-head" onClick={!it.resolved && compact ? () => setFolded(!folded) : undefined}>
        <Icon name="shield" size={16} />
        <span className="perm-title">{trErr(it.title, it.titleDetail)}</span>
        {resolvedLabel && <span className="pill">{resolvedLabel}</span>}
        {!it.resolved && compact && (
          <button
            type="button"
            className="icon-btn card-fold-btn"
            title={folded ? t('expand2') : t('collapse2')}
            onClick={(e) => {
              e.stopPropagation();
              setFolded(!folded);
            }}
          >
            <Icon name={folded ? 'up' : 'down'} size={14} />
          </button>
        )}
      </div>
      {!folded && (
        <>
      {!it.resolved && typeof cmd === 'string' && (
        <CopyPre text={cmd} label={t('copyCommand')} className="mono perm-cmd">{cmd}</CopyPre>
      )}
      {!it.resolved && it.input !== undefined && it.input !== null && typeof cmd !== 'string' && (
        <>
          <button className="link-btn small" onClick={() => setShowInput(!showInput)}>
            {showInput ? t('hideDetails') : t('showDetails')}
          </button>
          {showInput && (() => {
            const rawIn = JSON.stringify(it.input, null, 2);
            return <CopyPre text={rawIn} label={t('copyInput')} className="mono perm-cmd">{rawIn}</CopyPre>;
          })()}
        </>
      )}
      {!it.resolved && onAnswer && (
        <div className="perm-actions">
          {it.options.map((o) => (
            <button
              key={o.id}
              disabled={busy}
              className={o.kind.startsWith('allow') ? (o.kind === 'allow_once' ? 'btn primary' : 'btn') : 'btn danger-ghost'}
              onClick={async () => {
                setBusy(true);
                try {
                  await onAnswer(it.requestId, o.id);
                } finally {
                  setBusy(false);
                }
              }}
            >
              {optLabel(o)}
            </button>
          ))}
        </div>
      )}
        </>
      )}
    </div>
  );
}

/** Background-task finished notice: icon + status + one-line label; subagent notices click directly to open details, bash notices expand inline */
export function BgTaskNote({ it }: { it: Extract<Item, { k: 'bgdone' }> }) {
  useLang();
  const [open, setOpen] = useState(false);
  const { hostId: subHostId, sessionId: subSessionId, tool: subTool, inSubagentView } = useContext(SubagentCtx);
  const icon = it.status === 'done' ? 'check' : it.status === 'failed' ? 'x' : it.status === 'stopped' ? 'stop' : 'terminal';
  const canInspect = !!(it.subagent && it.taskId && subHostId && subSessionId && !inSubagentView);
  const mappedStatus = it.status === 'done' ? 'completed' : it.status === 'failed' ? 'failed' : it.status === 'stopped' ? 'stopped' : 'completed';
  const onClick = () => {
    if (canInspect && it.taskId && subHostId && subSessionId) {
      openSubagentInspector(subHostId, subSessionId, {
        taskId: it.taskId,
        title: it.what || it.label,
        tool: subTool,
        status: mappedStatus,
      });
      return;
    }
    setOpen((v) => !v);
  };
  return (
    <button
      type="button"
      className={`bgdone bgdone-${it.status} ${open ? 'open' : ''} ${canInspect ? 'bgdone-clickable' : ''}`}
      title={canInspect ? (it.what ? `${it.what} · ${t('inspectSubagent')}` : t('inspectSubagent')) : (open ? undefined : it.what)}
      onClick={onClick}
    >
      <span className="bgdone-icon"><Icon name={icon} size={12} /></span>
      <span className="bgdone-label">{it.label}</span>
      {it.what && <code className="bgdone-what">{it.what}</code>}
      {canInspect && (
        <span className="bgdone-chev" aria-hidden="true">
          <Icon name="chevron" size={12} />
        </span>
      )}
    </button>
  );
}

export function DesktopAction({ ev, hostId, sessionId }: { ev: GatewayEvent; hostId?: string; sessionId?: string }) {
  useLang();
  const x = gatewayText(ev);
  const status = x.status[ev.status] ?? x.status.interrupted;
  return <div className="computer-use-action">
    <div className="computer-use-action-head"><Icon name={ev.kind === 'browser_use' ? 'globe' : 'laptop'} size={15} /><strong>{x.action}</strong><span className="muted small">{status}</span></div>
    {ev.message && <div className="muted small truncate">{ev.message}</div>}
    {!!ev.durationMs && <div className="muted small">{x.elapsed}</div>}
    {!!ev.images?.length && hostId && sessionId && <div className="computer-use-images">{ev.images.map((img) => <MsgImage key={img.id} hostId={hostId} sessionId={sessionId} img={img} />)}</div>}
  </div>;
}

export function MemoryEventCard({ ev, hostId, cwd }: { ev: MemoryEvent; hostId?: string; cwd?: string }) {
  useLang();
  const m = getT('memory');
  const [state, setState] = useState<'idle' | 'reverted' | 'approved' | 'rejected'>('idle');
  const [busy, setBusy] = useState(false);
  const [editor, setEditor] = useState<{ kind: 'edit' | 'review'; initial: MemoryEditorInit } | null>(null);

  const scopeLabel =
    ev.scope === 'global'
      ? m('scopeGlobalShort')
      : ev.projectName
        ? m('scopeProjectNamed', { name: ev.projectName })
        : m('scopeProjectShort');
  const isPending = ev.action === 'pending_save' || ev.action === 'pending_delete';
  const heading =
    ev.action === 'deleted'
      ? m('timelineDeleted', { scope: scopeLabel, title: ev.title || ev.id })
      : ev.action === 'pending_save'
        ? m('timelinePendingSave', { scope: scopeLabel, title: ev.title || ev.id })
        : ev.action === 'pending_delete'
          ? m('timelinePendingDelete', { scope: scopeLabel, title: ev.title || ev.id })
          : m('timelineSaved', { scope: scopeLabel, title: ev.title || ev.id });

  const undo = async () => {
    if (!hostId || !ev.undoId) return;
    setBusy(true);
    try {
      await rpc(hostId, 'memory.undo', { undoId: ev.undoId });
      setState('reverted');
      toast(m('undone'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const resolvePending = async (approve: boolean) => {
    if (!hostId || !ev.pendingId) return;
    setBusy(true);
    try {
      await rpc(hostId, 'memory.resolvePending', { pendingId: ev.pendingId, approve });
      setState(approve ? 'approved' : 'rejected');
      toast(approve ? m('approved') : m('rejected'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const openEdit = async () => {
    if (!hostId) return;
    setBusy(true);
    try {
      if (isPending && ev.pendingId) {
        const list = await rpc<MemoryListResponse>(hostId, 'memory.list', { cwd });
        const found = list.pending.find((x) => x.pendingId === ev.pendingId);
        if (!found) {
          toast(m('timelineRejected'));
          return;
        }
        setEditor({
          kind: 'review',
          initial: {
            scope: found.scope,
            projectKey: found.projectKey,
            cwd,
            id: found.id,
            title: found.title,
            description: found.description,
            mode: found.mode,
            tags: found.tags,
            content: found.content,
            pendingId: found.pendingId,
          },
        });
      } else {
        const entry = await rpc<MemoryEntry>(hostId, 'memory.get', {
          scope: ev.scope,
          projectKey: ev.projectKey ?? undefined,
          cwd,
          id: ev.id,
        });
        setEditor({
          kind: 'edit',
          initial: {
            scope: entry.scope,
            projectKey: entry.projectKey,
            cwd,
            id: entry.id,
            prevId: entry.id,
            title: entry.title,
            description: entry.description,
            mode: entry.mode,
            tags: entry.tags ?? [],
            content: entry.content,
          },
        });
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={`mem-timeline-card ${isPending && state === 'idle' ? 'pending' : ''}`}>
      <div className="mem-timeline-head">
        <Icon name="book" size={14} />
        <strong className="small">{heading}</strong>
        <code className="muted small">{ev.id}</code>
        {state === 'reverted' && <span className="acc-badge acc-badge-muted">{m('timelineReverted')}</span>}
        {state === 'approved' && <span className="acc-badge acc-badge-ok">{m('timelineApproved')}</span>}
        {state === 'rejected' && <span className="acc-badge acc-badge-muted">{m('timelineRejected')}</span>}
      </div>
      {ev.description && <div className="muted small">{ev.description}</div>}
      {state === 'idle' && hostId && (
        <div className="mem-timeline-actions">
          {isPending ? (
            <>
              <button className="btn small primary" disabled={busy} onClick={() => resolvePending(true)}>
                {m('approve')}
              </button>
              {ev.action === 'pending_save' && (
                <button className="btn small" disabled={busy} onClick={openEdit}>
                  {m('editAndApprove')}
                </button>
              )}
              <button className="btn small" disabled={busy} onClick={() => resolvePending(false)}>
                {m('reject')}
              </button>
            </>
          ) : (
            <>
              {ev.action === 'saved' && (
                <button className="btn small" disabled={busy} onClick={openEdit}>
                  {m('edit')}
                </button>
              )}
              {ev.undoId && (
                <button className="btn small" disabled={busy} onClick={undo}>
                  {m('undo')}
                </button>
              )}
            </>
          )}
        </div>
      )}
      {editor && hostId &&
        createPortal(
          <MemoryEditorModal
            hostId={hostId}
            kind={editor.kind}
            initial={editor.initial}
            projects={[]}
            cwd={cwd}
            onSaved={() => {
              if (editor.kind === 'review') setState('approved');
            }}
            onClose={() => setEditor(null)}
          />,
          document.body,
        )}
    </div>
  );
}

export function ConsoleActionCard({ ev, hostId }: { ev: ConsoleActionEvent; hostId?: string }) {
  useLang();
  const [busy, setBusy] = useState(false);
  const [localStatus, setLocalStatus] = useState<string | null>(null);
  const [localResult, setLocalResult] = useState<string | null>(null);
  const [localResultDetail, setLocalResultDetail] = useState<ErrorDetail | null>(null);
  const [showArgs, setShowArgs] = useState(false);

  const status = ev.status !== 'pending' ? ev.status : (localStatus ?? ev.status);
  const resultSummary = ev.resultSummary ?? localResult;
  const resultDetail = ev.resultDetail ?? localResultDetail;
  const isPending = status === 'pending';
  const fq = `${ev.domain}.${ev.action}`;
  const hasArgs = ev.args != null && typeof ev.args === 'object' && Object.keys(ev.args as Record<string, unknown>).length > 0;

  const badge =
    status === 'pending'
      ? { cls: 'acc-badge acc-badge-warn', text: t('consoleActionPending') }
      : status === 'approved'
        ? { cls: 'acc-badge acc-badge-ok', text: t('consoleActionApproved') }
        : status === 'executed'
          ? { cls: 'acc-badge acc-badge-ok', text: t('consoleActionExecuted') }
          : status === 'failed'
            ? { cls: 'acc-badge acc-badge-err', text: t('consoleActionFailed') }
            : { cls: 'acc-badge acc-badge-muted', text: t('consoleActionRejected') };

  const resolve = async (approve: boolean) => {
    if (!hostId) return;
    setBusy(true);
    try {
      const res = await rpc<{ status?: string; resultSummary?: string; resultDetail?: ErrorDetail | null }>(hostId, 'console.resolveConfirm', {
        confirmId: ev.confirmId,
        approve,
      });
      setLocalStatus(res?.status ?? (approve ? 'approved' : 'rejected'));
      if (res?.resultSummary) setLocalResult(res.resultSummary);
      if (res?.resultDetail) setLocalResultDetail(res.resultDetail);
      toast(approve ? t('consoleActionApprovedToast') : t('consoleActionRejectedToast'));
    } catch (e) {
      const msg = rpcErrorMessage(e);
      if (rpcErrorKey(e) === 'console.confirmNotFound' || /confirmation request does not exist|already been handled/i.test(msg)) {
        setLocalStatus('rejected');
        setLocalResult(msg);
        setLocalResultDetail(rpcErrorDetail(e) ?? null);
      }
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={`mem-timeline-card ${isPending ? 'pending' : ''}`}>
      <div className="mem-timeline-head">
        <Icon name="shield" size={14} />
        <strong className="small">{t('consoleActionTitle')}</strong>
        <code className="muted small">{fq}</code>
        <span className={badge.cls}>{badge.text}</span>
      </div>
      {ev.summary && <div className="small">{ev.summary}</div>}
      {(resultSummary || resultDetail) && <div className="muted small">{trErr(resultSummary ?? '', resultDetail)}</div>}
      {hasArgs && showArgs && (
        <pre className="mono small" style={{ margin: '2px 0', overflowX: 'auto', maxHeight: 200 }}>
          {JSON.stringify(ev.args, null, 2)}
        </pre>
      )}
      <div className="mem-timeline-actions">
        {isPending && hostId && (
          <>
            <button type="button" className="btn small primary" disabled={busy} onClick={() => resolve(true)}>
              {t('consoleActionApprove')}
            </button>
            <button type="button" className="btn small" disabled={busy} onClick={() => resolve(false)}>
              {t('consoleActionReject')}
            </button>
          </>
        )}
        {hasArgs && (
          <button type="button" className="btn small ghost" onClick={() => setShowArgs((v) => !v)}>
            {showArgs ? t('hideDetails') : t('showDetails')}
          </button>
        )}
      </div>
    </div>
  );
}
