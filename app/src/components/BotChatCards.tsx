// Inline Bot chat cards that stay visible outside BotProcessFold:
// 1) ConnectorOfferCard (P0): one-click inline app connection card emitted by `yi_bot.offer_connector`.
// 2) BotMemoryReceiptRow (P1): compact receipt for Bot memory updates & overnight Tidy-Up with 1-click Undo.
// 3) BotInteractionCard: inline human-in-the-loop approval card that settles in place as a compact receipt.

import { useEffect, useRef, useState } from 'react';
import { getT, useLang } from '../i18n';
import { rpcErrorKey } from '../rpcError';
import { errorToast, navigate, toast } from '../store';
import type { BotInteractionEvent, BotMemoryReceiptEvent, ConnectorOfferEvent } from '../types';
import {
  CONNECTORS_CHANGED_EVENT,
  botCall,
  normSrc,
  refreshBots,
  requestBotMemoryDrawer,
  requestConnectApp,
  useBots,
  type ConnectorsOverview,
  type InteractionRow,
  type TaskRow,
} from '../bots';
import { fmtTime } from './BotActivity';
import { ConnectorAppIcon, normalizeIconKey } from './ConnectorIcons';
import { Icon } from './Icon';
import { showChanges } from './SessionActions';

const t = getT('bots');

function matchConnected(overview: ConnectorsOverview | null, botId: string, app: string, manifestId?: string | null) {
  if (!overview) return null;
  const appLc = app.trim().toLowerCase();
  const manLc = (manifestId ?? '').trim().toLowerCase();
  const manifests = overview.manifests ?? [];
  for (const item of overview.external) {
    if (!item.connector.enabled) continue;
    if (!item.bindings.some((b) => b.botId === botId && b.enabled)) continue;
    const dir = (item.connector.manifestDir ?? '').toLowerCase();
    const cid = item.connector.id.toLowerCase();
    const manifest = manifests.find(
      (m) => (dir && m.dir.toLowerCase() === dir) || m.id.toLowerCase() === cid,
    );
    const hits =
      cid === appLc ||
      (manLc && cid === manLc) ||
      item.connector.name.toLowerCase().includes(appLc) ||
      (manifest &&
        (manifest.id.toLowerCase() === appLc ||
          (manLc && manifest.id.toLowerCase() === manLc) ||
          (manifest.group ?? '').toLowerCase() === appLc ||
          manifest.name.toLowerCase().includes(appLc)));
    if (hits) return item;
  }
  return null;
}

export function ConnectorOfferCard({ ev, hostId }: { ev: ConnectorOfferEvent; hostId?: string }) {
  useLang();
  const src = normSrc(hostId);
  const [overview, setOverview] = useState<ConnectorsOverview | null>(null);
  const [dismissed, setDismissed] = useState(false);

  useEffect(() => {
    let alive = true;
    const load = () => {
      botCall<ConnectorsOverview>('connectors.list', {}, src)
        .then((res) => {
          if (alive) setOverview(res);
        })
        .catch(() => {});
    };
    load();
    const onChanged = (e: Event) => {
      const detail = (e as CustomEvent<{ hostId?: string }>).detail;
      if (!detail?.hostId || normSrc(detail.hostId) === src) load();
    };
    window.addEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    return () => {
      alive = false;
      window.removeEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    };
  }, [src]);

  if (dismissed) return null;

  const connected = matchConnected(overview, ev.botId, ev.app, ev.manifestId);
  const manifests = overview?.manifests ?? [];
  const needle = (ev.manifestId || ev.app).toLowerCase();
  const matchedManifest = manifests.find(
    (m) =>
      m.id.toLowerCase() === needle ||
      (m.group ?? '').toLowerCase() === ev.app.toLowerCase() ||
      m.id.toLowerCase() === ev.app.toLowerCase(),
  );
  const displayName =
    ev.title?.trim() ||
    (ev.app.toLowerCase().includes('feishu')
      ? t('appGroupFeishuName')
      : matchedManifest?.groupName || matchedManifest?.name || ev.app);
  const targetGroup = matchedManifest?.group || ev.manifestId || ev.app;

  return (
    <div className={`bot-offer-card${connected ? ' is-connected' : ''}`}>
      <div className="bot-offer-icon">
        <ConnectorAppIcon
          iconKey={matchedManifest?.group || matchedManifest?.id || ev.app}
          iconData={matchedManifest?.iconData}
          size="md"
        />
      </div>
      <div className="bot-offer-body">
        <div className="bot-offer-head">
          <strong className="bot-offer-title">{displayName}</strong>
          {connected ? (
            <span className="pill bot-offer-badge-ok">
              <Icon name="check" size={11} />
              <span>{t('offerConnectedBadge')}</span>
            </span>
          ) : (
            <span className="pill bot-offer-badge-ai">{t('offerRecommendedBadge')}</span>
          )}
        </div>
        <div className="bot-offer-desc">
          {connected
            ? t('offerConnectedDesc', { name: connected.connector.name })
            : ev.reason?.trim() || t('offerDefaultReason', { app: displayName })}
        </div>
      </div>
      <div className="bot-offer-acts">
        {connected ? (
          <button
            type="button"
            className="btn small ghost"
            onClick={() => navigate({ kind: 'connectors', src })}
          >
            {t('manage')}
          </button>
        ) : (
          <>
            <button
              type="button"
              className="btn small ghost"
              onClick={() => setDismissed(true)}
            >
              {t('offerDismiss')}
            </button>
            <button
              type="button"
              className="btn small primary"
              onClick={() => requestConnectApp(src, ev.botId, targetGroup)}
            >
              {t('offerConnectBtn', { app: displayName })}
            </button>
          </>
        )}
      </div>
    </div>
  );
}

export function BotMemoryReceiptRow({ ev, hostId }: { ev: BotMemoryReceiptEvent; hostId?: string }) {
  useLang();
  const src = normSrc(hostId);
  const [undone, setUndone] = useState(false);
  const [busy, setBusy] = useState(false);

  const onUndo = async () => {
    if (!ev.undoId || busy || undone) return;
    setBusy(true);
    try {
      await botCall('bots.memoryUndo', { id: ev.botId, undoId: ev.undoId }, src);
      setUndone(true);
      toast(t('botMemUndone'), 'info');
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const isTidy = ev.action === 'tidy_up';
  return (
    <div className={`bot-mem-receipt${isTidy ? ' is-tidy' : ''}`}>
      <Icon name={isTidy ? 'history' : 'book'} size={13} />
      <span className="bot-mem-receipt-text">
        {ev.summary}
        {undone && <span className="muted"> · {t('botMemUndoneTag')}</span>}
      </span>
      <span className="bot-mem-receipt-acts">
        <button
          type="button"
          className="link-btn small"
          onClick={() => requestBotMemoryDrawer(src, ev.botId, isTidy ? 'history' : 'memory')}
        >
          {t('botMemView')}
        </button>
        {ev.undoId && !undone && (
          <button
            type="button"
            className="link-btn small"
            disabled={busy}
            onClick={() => void onUndo()}
          >
            {t('botMemUndo')}
          </button>
        )}
      </span>
    </div>
  );
}

export function expiresLabel(expiresAt?: number | null): string {
  if (!expiresAt) return '';
  const min = Math.max(0, Math.round((expiresAt - Date.now()) / 60_000));
  return min >= 60 ? t('expiresInHours', { n: Math.floor(min / 60), m: min % 60 }) : t('expiresInMinutes', { n: min });
}

export function interactionIcon(kind: string): 'shield' | 'settings' | 'bot' | 'chat' | 'play' | 'key' | 'check' {
  switch (kind) {
    case 'config_change':
      return 'settings';
    case 'spawn_task':
    case 'upgrade_worktree':
      return 'play';
    case 'task_decision':
      return 'bot';
    case 'task_ready':
      return 'check';
    case 'claim_owner':
      return 'key';
    case 'reply':
    case 'send':
      return 'chat';
    default:
      return 'shield';
  }
}

export function interactionKindLabel(kind: string): string {
  switch (kind) {
    case 'reply':
      return t('interKindReply');
    case 'send':
      return t('interKindSend');
    case 'tool':
      return t('interKindTool');
    case 'spawn_task':
      return t('interKindSpawnTask');
    case 'upgrade_worktree':
      return t('interKindUpgradeWorktree');
    case 'task_decision':
      return t('interKindTaskDecision');
    case 'task_ready':
      return t('stateReady');
    case 'config_change':
      return t('interKindConfigChange');
    case 'claim_owner':
      return t('interKindClaimOwner');
    default:
      return t('interKindConfirm');
  }
}

/** Convert a live `InteractionRow` from `bots.list` / `interactions.resolve` into a timeline `BotInteractionEvent`. */
export function interactionRowToEvent(row: InteractionRow, taskTitle?: string, task?: TaskRow | null): BotInteractionEvent {
  const meta: Record<string, unknown> = {};
  if (row.kind === 'claim_owner' && row.payload) {
    for (const k of ['connectorId', 'connectorName', 'senderId', 'senderName', 'sampleText']) {
      if (row.payload[k] !== undefined) meta[k] = row.payload[k];
    }
  }
  const title = taskTitle || task?.title;
  if (title) meta.taskTitle = title;
  const branch =
    (typeof row.payload?.branch === 'string' && row.payload.branch.trim()) ||
    task?.worktree?.branch ||
    '';
  if (branch) meta.branch = branch;
  if (row.payload?.hasWorktree === true || !!task?.worktree) meta.hasWorktree = true;
  return {
    kind: 'bot_interaction',
    interactionId: row.id,
    botId: row.botId,
    taskId: row.taskId ?? null,
    interactionKind: row.kind,
    state: row.state,
    title: row.title,
    summary: row.summary,
    details: row.details ?? null,
    draftText: row.allowEdit && typeof row.payload?.text === 'string' ? row.payload.text : null,
    meta: Object.keys(meta).length > 0 ? meta : null,
    options: row.options ?? [],
    allowEdit: !!row.allowEdit,
    allowAlways: !!row.allowAlways,
    createdAt: row.createdAt,
    expiresAt: row.expiresAt ?? null,
    decision: row.decision ?? null,
    optionId: row.optionId ?? null,
    editedText: row.editedText ?? null,
    comment: row.comment ?? null,
    resolvedBy: row.resolvedBy ?? null,
    result: row.result ?? null,
    resolvedAt: row.resolvedAt ?? null,
  };
}

function settledStatusInfo(ev: BotInteractionEvent): { icon: 'check' | 'x' | 'clock' | 'shield'; label: string; tone: 'ok' | 'err' | 'muted' } {
  if (ev.state === 'rejected') {
    return { icon: 'x', label: t('interStatusRejected'), tone: 'err' };
  }
  if (ev.state === 'expired') {
    return { icon: 'clock', label: t('interStatusExpired'), tone: 'muted' };
  }
  if (ev.state !== 'resolved') {
    return { icon: 'shield', label: t('interAlreadyHandled'), tone: 'muted' };
  }
  if (ev.interactionKind === 'task_ready') {
    if (ev.decision === 'superseded') {
      return { icon: 'shield', label: t('interAlreadyHandled'), tone: 'muted' };
    }
    return { icon: 'check', label: t('interStatusAccepted'), tone: 'ok' };
  }
  if (ev.decision === 'allow_always') {
    return { icon: 'check', label: t('interStatusAlwaysAllowed'), tone: 'ok' };
  }
  if (ev.decision === 'option') {
    return { icon: 'check', label: t('interStatusConfirmed'), tone: 'ok' };
  }
  return { icon: 'check', label: t('interStatusApproved'), tone: 'ok' };
}

function resolvedByLabel(ev: BotInteractionEvent): string {
  if (ev.state === 'expired') return t('interResolvedExpired');
  if (!ev.resolvedBy) return ev.state === 'handled' ? t('interHandledElsewhere') : t('interAlreadyHandled');
  if (ev.resolvedBy === 'owner (app)') return t('interResolvedInApp');
  if (ev.resolvedBy === 'system') return t('interAlreadyHandled');
  return t('interResolvedBy', { who: ev.resolvedBy });
}

/** Inline human-in-the-loop Bot approval card in the chat stream (pending interactive form -> compact settled receipt). */
export function BotInteractionCard({
  ev,
  hostId,
  sessionId,
}: {
  ev: BotInteractionEvent;
  hostId?: string;
  sessionId?: string;
}) {
  useLang();
  const src = normSrc(hostId);
  const [localEv, setLocalEv] = useState<BotInteractionEvent | null>(null);
  const [busy, setBusy] = useState(false);
  const [editing, setEditing] = useState(false);
  const cur = ev.state !== 'pending' ? ev : (localEv ?? ev);
  const initialDraft = cur.draftText ?? cur.details ?? cur.summary;
  const [editedText, setEditedText] = useState(initialDraft);
  const [comment, setComment] = useState('');
  const [showDetails, setShowDetails] = useState(false);
  const mountedRef = useRef(true);

  const task = useBots((s) => {
    if (!cur.taskId) return null;
    const bot = s.byHost[src]?.list?.find((b) => b.config.id === cur.botId);
    return bot?.tasks.find((tk) => tk.id === cur.taskId) ?? null;
  });
  const taskSessionId = task?.sessionId ?? null;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    setLocalEv(null);
    setBusy(false);
    setEditing(false);
    setEditedText(ev.draftText ?? ev.details ?? ev.summary);
    setComment('');
    setShowDetails(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ev.interactionId]);

  const isPending = cur.state === 'pending';
  const taskTitle = typeof cur.meta?.taskTitle === 'string' ? cur.meta.taskTitle : (task?.title ?? '');
  const canOpenTask = !!taskSessionId && taskSessionId !== sessionId;
  const taskLinkLabel = taskTitle && !cur.title.includes(taskTitle) ? taskTitle : t('openTask');
  const customOpts = (cur.options ?? []).filter((o) => !['allow_once', 'allow_always', 'reject'].includes(o.id));
  const hasCustomOpts = customOpts.length > 0;
  const stackCustomOpts = customOpts.length >= 3 || customOpts.some((o) => o.label.length > 14);
  const hasDangerOpt = customOpts.some((o) => o.style === 'danger');

  const isTaskReady = cur.interactionKind === 'task_ready';
  const isFallbackTaskReady = isTaskReady && cur.meta?.fallbackTaskReady === true;
  const branch =
    (typeof cur.meta?.branch === 'string' && cur.meta.branch.trim()) ||
    task?.worktree?.branch ||
    '';

  const isClaim = cur.interactionKind === 'claim_owner';
  const claimConnId = typeof cur.meta?.connectorId === 'string' ? cur.meta.connectorId : '';
  const claimSenderName = typeof cur.meta?.senderName === 'string' ? cur.meta.senderName : '';
  const claimSenderId = typeof cur.meta?.senderId === 'string' ? cur.meta.senderId : '';
  const claimSample = typeof cur.meta?.sampleText === 'string' ? cur.meta.sampleText.trim() : '';
  const claimWho = claimSenderName || claimSenderId || claimConnId;
  const displayTitle = isClaim && claimWho ? t('claimOwnerTitle', { sender: claimWho }) : cur.title;

  const openTaskDiff = () => {
    if (!taskSessionId) return;
    if (taskSessionId === sessionId) {
      showChanges(src, taskSessionId);
    } else {
      navigate({ kind: 'session', hostId: src, sessionId: taskSessionId });
      window.setTimeout(() => showChanges(src, taskSessionId), 120);
    }
  };

  const resolve = async (decision: string, optionId?: string) => {
    setBusy(true);
    try {
      const res = await botCall<{ interaction?: InteractionRow }>(
        'interactions.resolve',
        {
          id: cur.interactionId,
          decision,
          optionId: optionId || undefined,
          editedText: editing && editedText.trim() ? editedText : undefined,
          comment: comment.trim() || undefined,
        },
        src,
      );
      if (mountedRef.current) {
        if (res?.interaction) {
          setLocalEv(interactionRowToEvent(res.interaction, taskTitle || undefined, task));
        }
        setEditing(false);
      }
    } catch (e) {
      if (mountedRef.current && rpcErrorKey(e) === 'bots.interactionAlreadyHandled') {
        void refreshBots(src);
        const expired = !!cur.expiresAt && cur.expiresAt <= Date.now();
        const targetId = cur.interactionId;
        setLocalEv({
          ...cur,
          state: expired ? 'expired' : 'handled',
          resolvedBy: expired ? 'system' : null,
        });
        setEditing(false);
        // Best-effort fetch of the authoritative final state (e.g. rejected/expired/resolved elsewhere)
        void botCall<{ interactions?: InteractionRow[] }>(
          'interactions.list',
          { botId: cur.botId, limit: 50 },
          src,
        )
          .then((res) => {
            if (!mountedRef.current) return;
            const latest = res?.interactions?.find((row) => row.id === targetId);
            if (latest && latest.state !== 'pending') {
              setLocalEv((prev) =>
                prev && prev.interactionId === targetId
                  ? interactionRowToEvent(latest, taskTitle || undefined, task)
                  : prev,
              );
            }
          })
          .catch(() => {});
      }
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const markReadyDone = async () => {
    if (!isFallbackTaskReady) {
      await resolve('allow_once');
      return;
    }
    if (!cur.taskId) return;
    setBusy(true);
    try {
      await botCall('tasks.markDone', { id: cur.taskId }, src);
      if (mountedRef.current) {
        setLocalEv({
          ...cur,
          state: 'resolved',
          decision: 'allow_once',
          resolvedBy: 'owner (app)',
          resolvedAt: Date.now(),
        });
      }
      void refreshBots(src);
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  if (!isPending) {
    const status = settledStatusInfo(cur);
    const chosenOpt = cur.optionId ? (cur.options ?? []).find((o) => o.id === cur.optionId)?.label : null;
    const hasExpandable =
      !!cur.summary ||
      !!cur.details ||
      !!cur.editedText ||
      !!cur.result;
    const failedResult = cur.result?.startsWith('failed:') ? cur.result : null;
    return (
      <div className={`bot-inter-card is-settled is-${cur.state}`} data-interaction-id={cur.interactionId}>
        <div className="bot-inter-settled-head">
          <span className={`bot-inter-status-icon is-${status.tone}`}>
            <Icon name={status.icon} size={12} />
          </span>
          <span className={`pill bot-inter-status-pill is-${status.tone}`}>{status.label}</span>
          {!isTaskReady && <span className="pill">{interactionKindLabel(cur.interactionKind)}</span>}
          <span className="bot-inter-settled-title truncate" title={displayTitle}>
            {displayTitle}
          </span>
          {isTaskReady && branch && <span className="muted small mono bot-ready-branch truncate">{branch}</span>}
          {canOpenTask && (
            <button
              type="button"
              className="link-btn small bot-inter-task-link truncate"
              title={taskTitle || undefined}
              onClick={() => taskSessionId && navigate({ kind: 'session', hostId: src, sessionId: taskSessionId })}
            >
              {taskLinkLabel}
            </button>
          )}
          {hasExpandable && (
            <button
              type="button"
              className="link-btn small bot-inter-settled-toggle"
              onClick={() => setShowDetails((v) => !v)}
            >
              {showDetails ? t('hideDetailsInline') : t('showDetailsInline')}
            </button>
          )}
        </div>
        <div className="bot-inter-settled-meta muted small">
          <span>{resolvedByLabel(cur)}</span>
          {isTaskReady && cur.decision === 'superseded' && cur.result && (
            <span className="truncate">{cur.result}</span>
          )}
          {chosenOpt && <span className="pill">{chosenOpt}</span>}
          {cur.comment && <span className="truncate">{cur.comment}</span>}
          {cur.resolvedAt && <span className="bot-inter-settled-time">{fmtTime(cur.resolvedAt)}</span>}
        </div>
        {failedResult && !showDetails && (
          <div className="bot-inter-settled-err small">{failedResult}</div>
        )}
        {showDetails && (
          <div className="bot-inter-settled-body small">
            {isClaim ? (
              <div className="bot-inter-settled-text">
                {claimSample
                  ? t('claimOwnerSample', { sender: claimWho, text: claimSample })
                  : t('claimOwnerNoSample', { sender: claimWho })}
              </div>
            ) : (
              cur.summary && <div className="bot-inter-settled-text">{cur.summary}</div>
            )}
            {cur.editedText && cur.editedText.trim() !== cur.summary.trim() && (
              <div className="bot-inter-settled-block">
                <span className="muted">{t('interEditedContent')}</span>
                <div className="bot-inter-settled-text">{cur.editedText}</div>
              </div>
            )}
            {cur.comment && (
              <div className="bot-inter-settled-block">
                <span className="muted">{t('interOwnerNote')}</span>
                <div className="bot-inter-settled-text">{cur.comment}</div>
              </div>
            )}
            {cur.details && cur.details.trim() !== cur.summary.trim() && (
              <pre className="bot-approval-input">{cur.details}</pre>
            )}
            {cur.result && (
              <div className="bot-inter-settled-block">
                <span className="muted">{t('interResultLabel')}</span>
                <div className={`bot-inter-settled-text${failedResult ? ' is-err' : ''}`}>{cur.result}</div>
              </div>
            )}
          </div>
        )}
      </div>
    );
  }

  if (isTaskReady) {
    return (
      <div
        className="bot-approval bot-interaction bot-inter-card is-pending bot-ready-card"
        data-interaction-id={cur.interactionId}
        data-interaction-kind="task_ready"
      >
        <div className="bot-approval-head">
          <div className="bot-approval-meta">
            <span className="pill bot-task-ready">{t('stateReady')}</span>
            {branch && <span className="muted small mono bot-ready-branch truncate">{branch}</span>}
            {cur.createdAt && <span className="bot-approval-time">{fmtTime(cur.createdAt)}</span>}
          </div>
          {canOpenTask ? (
            <button
              type="button"
              className="link-btn bot-approval-heading"
              title={cur.title}
              onClick={() => taskSessionId && navigate({ kind: 'session', hostId: src, sessionId: taskSessionId })}
            >
              {cur.title}
            </button>
          ) : (
            <div className="bot-approval-heading" title={cur.title}>
              {cur.title}
            </div>
          )}
        </div>
        {cur.summary && <div className="bot-approval-text">{cur.summary}</div>}
        {cur.details && cur.details.trim() !== cur.summary.trim() && (
          <div>
            <button className="link-btn small" type="button" onClick={() => setShowDetails((v) => !v)}>
              {showDetails ? t('hideDetailsInline') : t('showDetailsInline')}
            </button>
            {showDetails && <pre className="bot-approval-input">{cur.details}</pre>}
          </div>
        )}
        <div className="bot-approval-actions">
          {taskSessionId && (
            <button type="button" className="btn small" disabled={busy} onClick={openTaskDiff}>
              <Icon name="diff" size={12} /> {t('viewDiff')}
            </button>
          )}
          <button type="button" className="btn small primary" disabled={busy} onClick={() => void markReadyDone()}>
            <Icon name="check" size={12} /> {t('markDone')}
          </button>
        </div>
      </div>
    );
  }

  if (isClaim) {
    const sampleLine = claimSample
      ? t('claimOwnerSample', { sender: claimWho, text: claimSample })
      : t('claimOwnerNoSample', { sender: claimWho });
    return (
      <div className="bot-approval bot-interaction bot-inter-card is-pending bot-claim-card" data-interaction-id={cur.interactionId}>
        <div className="bot-approval-head">
          <div className="bot-approval-meta">
            <ConnectorAppIcon iconKey={normalizeIconKey(claimConnId || 'feishu')} size="xs" />
            <span className="pill bot-claim-pill">{t('interKindClaimOwner')}</span>
            {cur.expiresAt && (
              <span className="bot-approval-time" title={cur.createdAt ? fmtTime(cur.createdAt) : undefined}>
                {expiresLabel(cur.expiresAt)}
              </span>
            )}
          </div>
          <div className="bot-approval-heading">{displayTitle}</div>
        </div>
        <div className="bot-approval-text">{sampleLine}</div>
        <div className="muted small">{t('claimOwnerHint', { sender: claimWho })}</div>
        <div className="bot-approval-actions">
          <button type="button" className="btn small" disabled={busy} onClick={() => void resolve('reject')}>
            {t('claimOwnerNotMe')}
          </button>
          <button type="button" className="btn small primary" disabled={busy} onClick={() => void resolve('allow_once')}>
            <Icon name="check" size={12} /> {t('claimOwnerConfirm')}
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className="bot-approval bot-interaction bot-inter-card is-pending" data-interaction-id={cur.interactionId}>
      <div className="bot-approval-head">
        <div className="bot-approval-meta">
          <span className="bot-approval-icon">
            <Icon name={interactionIcon(cur.interactionKind)} size={13} />
          </span>
          <span className="pill">{interactionKindLabel(cur.interactionKind)}</span>
          {canOpenTask && (
            <button
              type="button"
              className="link-btn small bot-approval-src truncate"
              title={taskTitle || undefined}
              onClick={() => taskSessionId && navigate({ kind: 'session', hostId: src, sessionId: taskSessionId })}
            >
              {taskLinkLabel}
            </button>
          )}
          {cur.expiresAt && (
            <span className="bot-approval-time" title={cur.createdAt ? fmtTime(cur.createdAt) : undefined}>
              {expiresLabel(cur.expiresAt)}
            </span>
          )}
        </div>
        <div className="bot-approval-heading" title={cur.title}>
          {cur.title}
        </div>
      </div>

      {editing ? (
        <textarea
          className="bot-approval-edit"
          autoFocus
          value={editedText}
          rows={Math.min(10, Math.max(3, editedText.split('\n').length + 1))}
          onChange={(e) => setEditedText(e.target.value)}
        />
      ) : (
        <div className="bot-approval-text">{cur.summary}</div>
      )}

      {!editing && cur.details && cur.details.trim() !== cur.summary.trim() && (
        <div>
          <button className="link-btn small" type="button" onClick={() => setShowDetails((v) => !v)}>
            {showDetails ? t('hideInput') : t('showInput')}
          </button>
          {showDetails && <pre className="bot-approval-input">{cur.details}</pre>}
        </div>
      )}

      <input
        type="text"
        className="bot-question-input"
        value={comment}
        placeholder={t('interactionCommentPlaceholder')}
        onChange={(e) => setComment(e.target.value)}
        disabled={busy}
      />

      {hasCustomOpts && !editing ? (
        <>
          <div className={`bot-approval-options${stackCustomOpts ? ' is-stacked' : ''}`}>
            {customOpts.map((opt) => (
              <button
                key={opt.id}
                type="button"
                className={`btn small ${opt.style === 'primary' ? 'primary' : opt.style === 'danger' ? 'danger-soft' : ''}`}
                disabled={busy}
                onClick={() => void resolve('option', opt.id)}
              >
                {opt.label}
              </button>
            ))}
          </div>
          <div className="bot-approval-actions is-secondary">
            {cur.allowEdit && (
              <button
                className="btn small ghost bot-approval-edit-btn"
                type="button"
                disabled={busy}
                onClick={() => {
                  setEditedText(initialDraft);
                  setEditing(true);
                }}
              >
                <Icon name="edit" size={13} /> {t('edit')}
              </button>
            )}
            <button
              type="button"
              className={`btn small${hasDangerOpt ? ' ghost' : ''}`}
              disabled={busy}
              onClick={() => void resolve('reject')}
            >
              {t('reject')}
            </button>
          </div>
        </>
      ) : (
        <div className="bot-approval-actions">
          {cur.allowEdit && !editing && (
            <button
              className="btn small ghost bot-approval-edit-btn"
              type="button"
              disabled={busy}
              onClick={() => {
                setEditedText(initialDraft);
                setEditing(true);
              }}
            >
              <Icon name="edit" size={13} /> {t('edit')}
            </button>
          )}
          {editing && (
            <button className="btn small ghost bot-approval-edit-btn" type="button" disabled={busy} onClick={() => setEditing(false)}>
              {t('cancelEdit')}
            </button>
          )}
          <button type="button" className="btn small" disabled={busy} onClick={() => void resolve('reject')}>
            {t('reject')}
          </button>
          {cur.allowAlways && !hasCustomOpts && (
            <button
              type="button"
              className="btn small"
              disabled={busy || (editing && !editedText.trim())}
              onClick={() => void resolve('allow_always')}
            >
              {t('allowAlways')}
            </button>
          )}
          <button
            type="button"
            className="btn small primary"
            disabled={busy || (editing && !editedText.trim())}
            onClick={() => void resolve(hasCustomOpts ? 'reply' : 'allow_once')}
          >
            {editing ? (hasCustomOpts ? t('answerSubmit') : t('approveEdited')) : t('approveOnce')}
          </button>
        </div>
      )}
    </div>
  );
}
