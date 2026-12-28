// Global state: hosts, session list and the current view live in one small store;
// each session's event stream is stored separately (large, changes often) and subscribers are notified per session.

import { requestChatScrollToBottom } from './chatScrollState';
import { invalidateStaleLivePlaceholder, planGapCatchUp } from './sessionStream';
import { getT, onLangChange, trErr } from './i18n';
import { fmtAt } from './limit';
import { rpcErrorDetail } from './rpcError';
import { hubCall, onHubEvent } from './transport';
import { dropHostBots, findBot, findTask, notifyBotsTransportReconnected, refreshBots } from './bots';
import { isDocumentForeground } from './botAttention';
import { isChatBackedBotEvent, isViewingInteractionTarget } from './botNotify';
import {
  dropRemoteDesktopHost,
  isOwnDesktopClient,
  onNotesActivity,
  onNotesChanged,
  onNotesRemoteHostDisconnected,
  refreshNotesBootstrap,
  refreshRemoteDesktopHost,
  remoteDesktopKey,
} from './notes';
import {
  suppressesCompletionNotice,
  type AccountLoginUpdate,
  type AgentId,
  type LiveStreamSnapshot,
  type SessionSchedule,
  type ToolJob,
} from './types';
import { hasAndroidBg } from './androidBridge';
import {
  DEFAULT_NOTIFY,
  errText,
  errorToast,
  isChildSessionVisible,
  isMobile,
  setState,
  skey,
  state,
  syncUiState,
  toast,
} from './store/state';
import {
  accountListeners,
  botNotifyDeduper,
  browserViewListeners,
  consoleConfirmListeners,
  loginListeners,
  memoryListeners,
  reviewListeners,
  schedulesListeners,
  schedulesUnsupportedHosts,
  sessionUpdatedListeners,
  upgradeHostSeq,
} from './store/bus';
import {
  bumpHostAgentsVersion,
  hostStatus,
  normalizeHostStatus,
  redetectAgents,
  sessionInfo,
  setHostAcpAgents,
  setHostAgents,
  setHostTools,
  upsertSession,
} from './store/agents';
import {
  addEvents,
  addSnapshotEvents,
  b64,
  bump,
  cancelCatchUpTimer,
  cancelHostLiveDeltaTimers,
  cancelInactiveCleanup,
  catchUp,
  catchUpHost,
  catchUpTimers,
  catching,
  deleteSessionDiskCache,
  getSession,
  isSessionActive,
  lastCatch,
  loadClientSettings,
  loadUserMessages,
  maybeUnsubscribeOrphan,
  olderGen,
  reconcileActiveStreamWithInfo,
  recordHostServerNow,
  releaseInactiveStream,
  scheduleCatchUpTimer,
  schedulePersistSessionCache,
  sessionData,
  syncGen,
  unsubQueue,
  unsubscribeRemote,
  upsertSnapshotInfo,
  writeTerm,
} from './store/streams';
import type { NotifyTarget } from './store/panelBridge';
import { handleSessionsRemoved, navigate } from './store/navigation';
import { consumePendingAndroidNav, openSessionTarget, systemNotify } from './store/notify';
import {
  evictSession,
  markHostSessionsDisconnected,
  refreshHosts,
  refreshSessions,
  refreshSidebarOrder,
  reportLang,
  sidebarOrderSync,
} from './store/hosts';

const t = getT('store');

// ---------- Event entry point ----------

let upgradeEvSeq = 0;

export function dismissHostUpgrade(hostId: string) {
  setState((s) => {
    if (!(hostId in s.upgrades)) return {};
    const upgrades = { ...s.upgrades };
    delete upgrades[hostId];
    return { upgrades };
  });
}

export function backgroundHostUpgrade(hostId: string) {
  setState((s) => {
    const cur = s.upgrades[hostId];
    if (!cur || cur.phase === 'waiting') return {};
    return { upgrades: { ...s.upgrades, [hostId]: { ...cur, background: true } } };
  });
}

export function foregroundHostUpgrade(hostId: string) {
  setState((s) => {
    const cur = s.upgrades[hostId];
    if (!cur || cur.phase === 'waiting') return {};
    return { upgrades: { ...s.upgrades, [hostId]: { ...cur, background: false } } };
  });
}

export async function cancelHostUpgrade(hostId: string) {
  dismissHostUpgrade(hostId);
  await hubCall('hosts.cancelUpgrade', { id: hostId }).catch(() => {});
}

export async function triggerHostUpgrade(hostId: string) {
  foregroundHostUpgrade(hostId);
  const beforeSeq = upgradeEvSeq;
  try {
    await hubCall('hosts.upgrade', { id: hostId });
  } catch (e) {
    let hasVisibleErrorModal = false;
    const fallbackMsg = errText(e);
    setState((s) => {
      const cur = s.upgrades[hostId];
      if (!cur) return {};
      const shouldFallback =
        cur.phase === 'uploading' || cur.phase === 'restarting' || (cur.phase === 'error' && upgradeEvSeq === beforeSeq);
      if (shouldFallback) {
        hasVisibleErrorModal = !cur.background;
        return {
          upgrades: {
            ...s.upgrades,
            [hostId]: {
              phase: 'error',
              message: fallbackMsg,
              detail: rpcErrorDetail(e) ?? null,
              progress: null,
              background: cur.background,
            },
          },
        };
      }
      if (cur.phase === 'error' && !cur.background) hasVisibleErrorModal = true;
      return {};
    });
    if (!hasVisibleErrorModal) errorToast(e);
  }
}

export function startEventLoop() {
  onLangChange(() => {
    syncUiState();
    for (const h of state.hosts) if (h.status.status === 'connected') reportLang(h.config.id);
  });
  onHubEvent((ev) => {
    switch (ev.type) {
      case 'lifecycle.resumed': {
        syncUiState();
        refreshHosts().catch(() => {});
        const v = state.view;
        if (v.kind === 'session' && hostStatus(v.hostId).status === 'connected') {
          catchUp(v.hostId, v.sessionId);
        }
        for (const h of state.hosts) if (h.status.status === 'connected') catchUpHost(h.config.id);
        break;
      }
      case 'transport':
        setState({ transport: ev.status });
        if (ev.status === 'open') {
          if (isMobile && typeof document !== 'undefined' && !document.hidden) {
            syncUiState(true);
          } else {
            syncUiState();
          }
          refreshHosts()
            .then((hosts) => {
              for (const h of hosts) if (h.status.status === 'connected') catchUpHost(h.config.id);
              consumePendingAndroidNav();
            })
            .catch(() => {});
          loadClientSettings();
          void refreshNotesBootstrap();
          notifyBotsTransportReconnected();
          botNotifyDeduper.clearAll();
          schedulesUnsupportedHosts.clear();
        }
        break;
      case 'host.status': {
        const { type: _t, hostId, ...rawStatus } = ev;
        const status = normalizeHostStatus(rawStatus);
        if (status.hello) bumpHostAgentsVersion(hostId);
        setState((s) => ({
          hosts: s.hosts.map((h) => (h.config.id === hostId ? { ...h, status } : h)),
        }));
        if (status.status === 'connected') {
          schedulesUnsupportedHosts.delete(hostId);
          refreshSessions(hostId);
          refreshSidebarOrder(hostId);
          catchUpHost(hostId);
          reportLang(hostId);
          refreshBots(hostId);
          void refreshRemoteDesktopHost(hostId).then(() => {
            void refreshNotesBootstrap();
          });
        } else {
          const prefix = `${hostId}::`;
          for (const key of [...catchUpTimers.keys()]) {
            if (key.startsWith(prefix)) cancelCatchUpTimer(key);
          }
          cancelHostLiveDeltaTimers(hostId);
          for (const key of [...catching.keys()]) {
            if (key.startsWith(prefix)) catching.delete(key);
          }
          syncGen.invalidateHost(hostId, sessionData.keys());
          olderGen.invalidateHost(hostId, sessionData.keys());
          for (const [key, d] of sessionData) {
            if (!key.startsWith(prefix)) continue;
            let dirty = false;
            d.pendingLiveDeltas = [];
            if (d.loading) {
              d.loading = false;
              dirty = true;
            }
            if (d.syncing) {
              d.syncing = false;
              dirty = true;
            }
            if (d.loadingOlder) {
              d.loadingOlder = false;
              dirty = true;
            }
            if (d.subscribed) {
              d.subscribed = false;
              dirty = true;
            }
            if (d.syncError !== null) {
              d.syncError = null;
              dirty = true;
            }
            if (dirty) bump(key);
          }
          dropHostBots(hostId);
          botNotifyDeduper.clearHost(hostId);
          dropRemoteDesktopHost(hostId);
          onNotesRemoteHostDisconnected(hostId);
          markHostSessionsDisconnected(hostId);
          sidebarOrderSync.onDisconnect(hostId);
        }
        break;
      }
      case 'hosts.changed':
        refreshHosts().catch(() => {});
        break;
      case 'upgrade': {
        const { hostId, phase, message, detail, progress, seq } = ev;
        if (typeof seq === 'number') {
          const last = upgradeHostSeq.get(hostId) ?? 0;
          if (seq <= last) break;
          upgradeHostSeq.set(hostId, seq);
        }
        upgradeEvSeq++;
        let notifyBgError = false;
        setState((s) => {
          const upgrades = { ...s.upgrades };
          const prev = upgrades[hostId];
          if (phase === 'done' || phase === 'cancelled') {
            delete upgrades[hostId];
          } else {
            const background =
              phase === 'waiting'
                ? false
                : prev && prev.phase !== 'waiting'
                  ? Boolean(prev.background)
                  : false;
            if (phase === 'error' && background) notifyBgError = true;
            upgrades[hostId] = { phase, message, detail: detail ?? null, progress, background };
          }
          return { upgrades };
        });
        if (phase === 'done') {
          const name = state.hosts.find((h) => h.config.id === hostId)?.config.name ?? hostId;
          toast(t('yiAgentdOnHasBeen', { name }));
        } else if (notifyBgError) {
          toast(trErr(message, detail), 'error');
        }
        break;
      }
      case 'deploy': {
        const msg = trErr(ev.message, ev.detail);
        setState((s) => ({ deploy: { ...s.deploy, [ev.hostId]: [...(s.deploy[ev.hostId] ?? []), msg] } }));
        toast(msg);
        break;
      }
      case 'notification':
        onNotification(ev.hostId, ev.method, ev.params);
        break;
      case 'notes.changed':
        onNotesChanged('', ev);
        break;
      case 'notes.activity':
        onNotesActivity(ev, '');
        break;
      case 'notes.boardRender':
        void import('./components/notes/boardBridge').then((m) => m.handleBoardRenderEvent(ev));
        break;
    }
  });
}

/** Merge a tool upgrade job from `tools.latest` or a `tools.updating` event */
export function setToolJob(hostId: string, tool: string, job: ToolJob, line?: string) {
  setState((s) => {
    const prev = s.toolJobs[hostId]?.[tool];
    // Line events carry the job without its output, so keep appending to what we have
    const output = line !== undefined ? [...(prev?.output ?? []), line].slice(-200) : job.output;
    return { toolJobs: { ...s.toolJobs, [hostId]: { ...s.toolJobs[hostId], [tool]: { ...job, output } } } };
  });
}

/** A Bot needs confirmation (unified Interaction): toast with quick link if its session isn't open */
function interactionNeeded(ev: any, hostId: string) {
  if (!botNotifyDeduper.shouldNotify(hostId, ev)) return;
  const botSessionId =
    findBot(ev.botId, hostId)?.session?.sessionId ??
    (typeof ev.sessionId === 'string' && ev.sessionId ? ev.sessionId : null);
  const taskSessionId =
    typeof ev.taskId === 'string' && ev.taskId
      ? findTask(ev.taskId, hostId)?.sessionId ?? null
      : null;
  const away = !isDocumentForeground();
  const viewingTarget = isViewingInteractionTarget({
    view: state.view,
    hostId,
    botSessionId,
    taskSessionId,
    foreground: !away,
    obstructed: state.sidebarOpen || !!state.palette,
  });
  const title = ev.title || ev.botName || t('botNeedsYou');
  const body = ev.summary || '';
  const prefs = state.client?.notify ?? DEFAULT_NOTIFY;
  const target: NotifyTarget | undefined = botSessionId
    ? { hostId, sessionId: botSessionId }
    : undefined;
  const tag = typeof ev.id === 'string' && ev.id ? `inter:${hostId}:${ev.id}` : undefined;
  if (!hasAndroidBg() && prefs.enabled && (prefs.when === 'always' || away)) {
    const showPreview = prefs.showPreview ?? true;
    systemNotify(
      showPreview ? title : t('botNeedsYou'),
      showPreview ? body : t('newBotMessageHidden'),
      target,
      tag,
    );
  }
  if (viewingTarget) return;
  toast(body ? `${title} · ${body}` : title, 'info', {
    label: t('view'),
    run: () => {
      const sid = findBot(ev.botId, hostId)?.session?.sessionId ?? botSessionId;
      if (sid && sessionInfo(hostId, sid)) {
        requestChatScrollToBottom(skey(hostId, sid));
        navigate({ kind: 'session', hostId, sessionId: sid });
      } else {
        navigate({ kind: 'bot', botId: ev.botId, src: hostId });
      }
    },
  });
}

/** A task upgraded in place from read-only `repo` to a new `worktree` session: follow it if currently open */
function taskUpgraded(ev: any, hostId: string) {
  const v = state.view;
  if (ev.sessionId && v.kind === 'session' && v.hostId === hostId && v.sessionId === ev.oldSessionId) {
    navigate({ kind: 'session', hostId, sessionId: ev.sessionId });
    toast(t('taskUpgraded'), 'info');
  }
}

/** A Bot notification or call for attention from any host's daemon */
function botToast(ev: any, hostId: string) {
  if (!botNotifyDeduper.shouldNotify(hostId, ev)) return;
  const botId: string | undefined = ev.botId;
  const isChatAttention = isChatBackedBotEvent(ev);
  const taskId = typeof ev.taskId === 'string' && ev.taskId ? ev.taskId : null;
  const chatSessionId = isChatAttention
    ? findBot(botId ?? '', hostId)?.session?.sessionId ??
      (typeof ev.sessionId === 'string' && ev.sessionId ? ev.sessionId : null)
    : null;
  const taskSessionId = taskId
    ? findTask(taskId, hostId)?.sessionId ??
      (typeof ev.sessionId === 'string' && ev.sessionId ? ev.sessionId : null)
    : null;
  const targetSessionId = chatSessionId ?? taskSessionId;
  const away = !isDocumentForeground();
  const viewingTarget = isViewingInteractionTarget({
    view: state.view,
    hostId,
    botSessionId: chatSessionId,
    taskSessionId,
    foreground: !away,
    obstructed: state.sidebarOpen || !!state.palette,
  });
  const title: string =
    ev.type === 'bots.notify'
      ? ev.title || t('botNeedsYou')
      : (typeof ev.botName === 'string' && ev.botName) || t('botNeedsYou');
  const body: string = (ev.type === 'bots.notify' ? ev.body : ev.text) ?? '';
  const prefs = state.client?.notify ?? DEFAULT_NOTIFY;
  const target: NotifyTarget | undefined = targetSessionId
    ? { hostId, sessionId: targetSessionId }
    : undefined;
  const tag =
    typeof ev.attentionId === 'string' && ev.attentionId
      ? `attn:${hostId}:${ev.attentionId}`
      : undefined;
  if (!hasAndroidBg() && prefs.enabled && (prefs.when === 'always' || away)) {
    const showPreview = prefs.showPreview ?? true;
    systemNotify(
      showPreview ? title : t('botNeedsYou'),
      showPreview ? body : t('newBotMessageHidden'),
      target,
      tag,
    );
  }
  if (viewingTarget) return;
  const go = botId
    ? {
        label: t('view'),
        run: () => {
          const sid = isChatAttention
            ? findBot(botId, hostId)?.session?.sessionId ?? chatSessionId
            : taskId
              ? findTask(taskId, hostId)?.sessionId ?? taskSessionId
              : null;
          if (sid && sessionInfo(hostId, sid)) {
            requestChatScrollToBottom(skey(hostId, sid));
            navigate({ kind: 'session', hostId, sessionId: sid });
          } else {
            navigate({ kind: 'bot', botId, src: hostId });
          }
        },
      }
    : undefined;
  toast(body ? `${title} · ${body}` : title, 'info', go);
}

function onNotification(hostId: string, method: string, p: any) {
  switch (method) {
    case 'bots.event': {
      const ev = p;
      if (!ev) break;
      if (ev.type === 'bots.changed' || ev.type === 'bots.attention' || ev.type === 'bots.interaction') {
        refreshBots(hostId);
      }
      if (ev.type === 'bots.notify' || ev.type === 'bots.attention') botToast(ev, hostId);
      if (ev.type === 'bots.interaction') interactionNeeded(ev, hostId);
      if (ev.type === 'bots.taskUpgraded') taskUpgraded(ev, hostId);
      break;
    }
    // Desktop apps registered with this daemon (e.g. remote Notes access from mobile/web)
    case 'clients.changed':
      void refreshRemoteDesktopHost(hostId).then(() => {
        void refreshNotesBootstrap();
      });
      break;
    case 'client.event': {
      const ev = p?.event;
      const key = remoteDesktopKey(hostId, p?.clientId);
      // This app's own events arrive directly; on the local daemon they are echoed back
      if (!ev || isOwnDesktopClient(p?.clientId)) break;
      if (ev.type === 'notes.changed') onNotesChanged(key, ev);
      if (ev.type === 'notes.activity') onNotesActivity(ev, key);
      break;
    }
    case 'agents.updating':
    case 'tools.updating':
      setToolJob(hostId, p.agent ?? p.tool, p.job, p.line);
      if (Array.isArray(p.agents)) setHostAgents(hostId, p.agents);
      else if (Array.isArray(p.tools)) setHostTools(hostId, p.tools);
      break;
    case 'agents.updated':
      if (Array.isArray(p?.agents)) setHostAgents(hostId, p.agents);
      break;
    case 'acp.agentsUpdated':
      if (Array.isArray(p?.agents)) setHostAcpAgents(hostId, p.agents);
      break;
    case 'accounts.updated':
      redetectAgents(hostId).catch(() => {});
      for (const fn of accountListeners) fn(hostId, (p?.agent ?? p?.tool) as AgentId | undefined);
      break;
    case 'browser.frame':
    case 'browser.status':
      for (const fn of browserViewListeners) fn(hostId, method, p);
      break;
    case 'memory.changed':
      for (const fn of memoryListeners) fn(hostId);
      break;
    case 'review.updated':
      if (p?.sessionId) {
        for (const fn of reviewListeners) fn(hostId, p.sessionId, p.parentSessionId ?? null);
      }
      break;
    case 'console.confirmUpdated':
      for (const fn of consoleConfirmListeners) fn(hostId, p ?? {});
      break;
    case 'session.schedulesUpdated':
      if (p?.sessionId && Array.isArray(p?.schedules)) {
        schedulesUnsupportedHosts.delete(hostId);
        for (const fn of schedulesListeners) fn(hostId, p.sessionId, p.schedules as SessionSchedule[]);
      }
      break;
    case 'agents.accountLogin':
    case 'tools.accountLogin':
      if (p) for (const fn of loginListeners) fn(hostId, p as AccountLoginUpdate);
      break;
    case 'session.updated': {
      upsertSession(hostId, p);
      for (const fn of sessionUpdatedListeners) fn(hostId, p);
      const updKey = skey(hostId, p.id);
      const updData = sessionData.get(updKey);
      if (updData && invalidateStaleLivePlaceholder(updData, p)) {
        bump(updKey);
      }
      reconcileActiveStreamWithInfo(hostId, p);
      if (
        (p.status === 'idle' || p.status === 'exited' || p.status === 'error') &&
        updData?.loaded
      ) {
        schedulePersistSessionCache(hostId, p.id, false);
      }
      break;
    }
    case 'session.removed':
      evictSession(hostId, p.sessionId);
      deleteSessionDiskCache(hostId, p.sessionId);
      setState((s) => ({
        sessions: { ...s.sessions, [hostId]: (s.sessions[hostId] ?? []).filter((x) => x.id !== p.sessionId) },
      }));
      handleSessionsRemoved(hostId, [p.sessionId]);
      break;
    case 'sidebar.orderUpdated': {
      sidebarOrderSync.onNotification(hostId, p);
      break;
    }
    case 'session.event': {
      const key = skey(hostId, p.sessionId);
      const d = sessionData.get(key);
      if (!d || (!d.subscribed && !isSessionActive(key))) {
        maybeUnsubscribeOrphan(hostId, p.sessionId);
        break;
      }
      const prevContiguous = d.contiguousSeq;
      const { gapDetected } = addEvents(key, [p.event]);
      if (!gapDetected && d.subscribed && d.contiguousSeq > prevContiguous && d.syncError !== null) {
        d.syncError = null;
        bump(key);
      }
      if (
        d.loaded &&
        (p.event?.kind === 'turn_end' ||
          (p.event?.kind === 'status' &&
            (p.event.status === 'idle' || p.event.status === 'exited' || p.event.status === 'error')))
      ) {
        schedulePersistSessionCache(hostId, p.sessionId, false);
      }
      const gapPlan = planGapCatchUp({
        gapDetected,
        active: isSessionActive(key),
        now: Date.now(),
        lastCatchAt: lastCatch.get(key) ?? 0,
      });
      if (gapPlan.action === 'now') {
        void catchUp(hostId, p.sessionId);
      } else if (gapPlan.action === 'delay') {
        scheduleCatchUpTimer(hostId, p.sessionId, gapPlan.delayMs, d.maxSeq, 'gap');
      }
      break;
    }
    case 'session.backlog': {
      const key = skey(hostId, p.sessionId);
      if (!sessionData.has(key) || !isSessionActive(key)) {
        if (p.info) upsertSnapshotInfo(hostId, p.info);
        cancelInactiveCleanup(key);
        if (sessionData.has(key)) {
          releaseInactiveStream(key, true, true);
        } else {
          unsubscribeRemote(hostId, p.sessionId);
        }
        break;
      }
      unsubQueue.clearSession(hostId, p.sessionId);
      cancelCatchUpTimer(key);
      recordHostServerNow(hostId, p.serverNow);
      const d = getSession(key);
      const wasSubscribed = d.subscribed;
      const wasLoaded = d.loaded;
      const prevContiguous = d.contiguousSeq;
      const clearHistoryBeforeApply = !!p.reset;
      if (clearHistoryBeforeApply) {
        d.hasMore = !!p.hasMore;
        d.userMessages = [];
        d.userMessagesLoaded = !d.hasMore;
      }
      const sinceSeq = typeof p.sinceSeq === 'number' ? p.sinceSeq : 0;
      const snap = addSnapshotEvents(key, p.events ?? [], {
        authoritative: true,
        sinceSeq,
        reset: !!p.reset,
        clearHistoryBeforeApply,
        live: p.live as LiveStreamSnapshot | undefined,
        infoStatus: p.info?.status,
        infoLastSeq: p.info?.lastSeq,
      });
      if (p.terminal !== undefined) writeTerm(key, b64(p.terminal), true);
      if (p.reset || sinceSeq === 0 || (prevContiguous > 0 && sinceSeq <= prevContiguous)) {
        d.loaded = true;
      }
      if (clearHistoryBeforeApply) {
        if (!d.hasMore) {
          d.userMessagesLoaded = true;
        } else {
          loadUserMessages(hostId, p.sessionId).catch(() => {});
        }
      }
      d.subscribed = true;
      d.syncError = null;
      if (p.info) {
        upsertSnapshotInfo(hostId, p.info);
        const latestInfo = sessionInfo(hostId, p.sessionId) ?? p.info;
        reconcileActiveStreamWithInfo(hostId, latestInfo);
      }
      if ((p.reset || !wasSubscribed || (!wasLoaded && d.loaded)) && !snap.changed) bump(key);
      if (d.loaded && ((p.events?.length ?? 0) > 0 || p.reset)) {
        schedulePersistSessionCache(hostId, p.sessionId, true);
      }
      break;
    }
    case 'pty.output': {
      const key = skey(hostId, p.sessionId);
      const d = sessionData.get(key);
      if (!d || (!d.subscribed && !isSessionActive(key))) {
        maybeUnsubscribeOrphan(hostId, p.sessionId);
        break;
      }
      writeTerm(key, b64(p.data), false);
      break;
    }
    case 'notify': {
      const prefs = state.client?.notify ?? DEFAULT_NOTIFY;
      const v = state.view;
      const sess = sessionInfo(hostId, p.sessionId);
      if (p.kind !== 'permission' && sess && suppressesCompletionNotice(sess)) {
        break;
      }
      const parentId = sess?.parentId ?? (typeof p.parentId === 'string' && p.parentId ? p.parentId : undefined);
      const isReview = !!(sess?.review ?? p.review);
      const sideChat = !!(sess?.sideChat ?? p.sideChat ?? isReview);
      const viewingParent = v.kind === 'session' && v.hostId === hostId && !!parentId && v.sessionId === parentId;
      const viewingStandaloneSide = sideChat && !parentId && isChildSessionVisible(hostId, p.sessionId);
      const viewingCompareOrEmbedded = isChildSessionVisible(hostId, p.sessionId);
      const viewing =
        viewingStandaloneSide ||
        viewingCompareOrEmbedded ||
        (v.kind === 'session' &&
          v.hostId === hostId &&
          (v.sessionId === p.sessionId || (viewingParent && isChildSessionVisible(hostId, p.sessionId))));
      // A window behind others (covered, minimized) also counts as not watching, hence hasFocus rather than just hidden
      const away = document.hidden || !document.hasFocus() || !viewing;
      const want = p.kind === 'permission' ? prefs.onPermission : prefs.onTurnEnd;
      let title: string = trErr(p.title ?? '', p.titleDetail);
      let body: string = trErr(p.body || '', p.bodyDetail);
      if (p.kind === 'rate_limit' && p.limit) {
        // Usage limit: built here so it follows this device's language
        const at: number | null = p.limit.resumeAt ?? null;
        title = t('usageLimitReached', { name: p.limit.name });
        body = [
          sess?.title,
          at
            ? t('continuesAutomaticallyAt', { v: fmtAt(at) })
            : p.limit.probing
              ? t('continuesAutomaticallyOnceTheLimit')
              : t('wonTContinueAutomatically'),
        ]
          .filter(Boolean)
          .join(' · ');
      }
      const target: NotifyTarget = {
        hostId,
        sessionId: p.sessionId,
        ...(parentId ? { parentId } : {}),
        ...(sideChat ? { sideChat: true } : {}),
      };
      const showPreview = prefs.showPreview ?? true;
      const hostName = state.hosts.find((h) => h.config.id === hostId)?.config.name;
      const sysTitle = showPreview ? title : hostName || 'Yi Console';
      const sysBody = showPreview
        ? body
        : p.kind === 'permission'
          ? t('newPermissionHidden')
          : p.kind === 'rate_limit'
            ? t('usageLimitHidden')
            : t('newReplyHidden');
      if (!hasAndroidBg() && prefs.enabled && want && (prefs.when === 'always' || away)) {
        systemNotify(sysTitle, sysBody, target);
      }
      // In-app toast: remind the user when they're in another session (review side chats stay quiet while viewing their parent session)
      if (!viewing && !(isReview && viewingParent)) {
        toast(title, 'info', {
          label: t('view'),
          run: () => openSessionTarget(target),
        });
      }
      break;
    }
  }
}

// ---------- Public re-exports (100% backwards-compatible facade) ----------

export type {
  SettingsSection,
  View,
  NewSessionParams,
  HostEntry,
  Toast,
  Upgrade,
  State,
} from './store/state';
export {
  getState,
  setState,
  useStore,
  skey,
  isChildSessionVisible,
  toast,
  errText,
  errorToast,
  DEFAULT_NOTIFY,
  DEFAULT_BACKGROUND,
  DEFAULT_SESSION_CACHE,
  SESSION_CACHE_LIMIT_OPTIONS,
} from './store/state';
export type { DeltaCoalescer, DeltaCoalescerOptions } from './store/bus';
export {
  onSessionEvicted,
  onHostEvicted,
  onSessionUpdated,
  onHostSessionsSynced,
  onAccountsUpdated,
  onAccountLogin,
  onModelsUpdated,
  notifyModelsUpdated,
  onBrowserView,
  onMemoryChanged,
  onReviewUpdated,
  onConsoleConfirmUpdated,
  onSchedulesUpdated,
  isSchedulesUnsupported,
  markSchedulesUnsupported,
  hostSnippets,
  invalidateSnippets,
  LIVE_DELTA_COALESCE_MS,
  createDeltaCoalescer,
} from './store/bus';
export {
  hostStatus,
  isLocalHostId,
  hostAgents,
  agentInfoOf,
  agentCapsOf,
  redetectAgents,
  redetectTools,
  getHostAgentsVersion,
  setHostAgents,
  setHostAgentsIfCurrent,
  setHostTools,
  setHostToolsIfCurrent,
  setHostAcpAgents,
  sessionInfo,
  orderedSessions,
} from './store/agents';
export type { SessionData, SessionLiveData } from './store/streams';
export {
  getHostClockOffset,
  notifySessionDetached,
  peekSession,
  getSession,
  getSessionCacheStats,
  clearSessionCache,
  hydrateSessionFromCache,
  getSessionStructureVersion,
  getSessionLiveVersion,
  subscribeSessionData,
  subscribeSessionStructure,
  subscribeSessionLive,
  useSessionData,
  useSessionStructure,
  useSessionLive,
  useSessionDiffEvents,
  TAIL_OPTIONS,
  DEFAULT_TAIL,
  historyTail,
  setHistoryTail,
  loadUserMessages,
  loadOlder,
  loadSession,
  retrySessionSync,
  loadClientSettings,
  saveClientSettings,
  registerVisibleChildSession,
} from './store/streams';
export type { OpenFileReq } from './store/panelBridge';
export {
  OPEN_FILE,
  takeOpenFiles,
  takeOpenFile,
  panelSessionId,
  openFileInPanel,
  openFilesInPanel,
  OPEN_BROWSER_COPILOT,
  openBrowserCopilot,
} from './store/panelBridge';
export type { KeepAwakeMode } from './store/navigation';
export {
  stripSessionJump,
  isSettingsView,
  defaultSettingsHostId,
  resolveSettingsView,
  openSettings,
  leaveSettings,
  markSessionsDeleting,
  handleSessionsRemoved,
  goBack,
  goForward,
  toggleSidebar,
  getRestoreLastView,
  setRestoreLastView,
  getKeepAwakeMode,
  setKeepAwakeMode,
  navigate,
  openNewSession,
  replaceView,
  openCliImportModal,
  closeCliImportModal,
} from './store/navigation';
export { notifyPermission, consumePendingAndroidNav, systemNotify } from './store/notify';
export {
  refreshHosts,
  refreshSidebarOrder,
  hasLoadedSidebarOrder,
  hasLoadedSessions,
  updateSidebarOrder,
  refreshSessions,
} from './store/hosts';
