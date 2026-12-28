import { lsGet, lsSet } from '../util';
import {
  clearChatScrollStateForHost,
  clearReviewPaneStateForHost,
  deleteChatScrollState,
  deleteReviewPaneState,
} from '../chatScrollState';
import { clearComposerState } from '../composerState';
import { clearDirtyDraftsForHost } from '../draftCache';
import { clearFilePanelHostStorage, pruneFilePanelHostStorage } from '../filePanelLayout';
import { clearHostImageCaches, clearSessionImageCache } from '../imageCache';
import { invalidateStaleLivePlaceholder } from '../sessionStream';
import { getLang, trErr } from '../i18n';
import {
  isUnknownMethod,
  RPC_ERR,
  rpcErrorCode,
  rpcErrorDetail,
  rpcErrorKey,
  type ErrorDetail,
} from '../rpcError';
import {
  EMPTY_SIDEBAR_ORDER,
  createSidebarOrderSync,
  isSidebarOrderEmpty,
  normalizeSidebarOrder,
  type LocalFlatOrderRecord,
} from '../sidebarOrder';
import { hubCall, rpc } from '../transport';
import {
  forgetHost,
  markSeen,
  pruneHostSessions,
  recordChange,
  seedSideChatBaseline,
  unseenTurn,
} from '../overview';
import { dropHostBots, refreshBots } from '../bots';
import { refreshNotesBootstrap, refreshRemoteDesktopHost } from '../notes';
import {
  isSideChatSession,
  localizeHostEntries,
  type SessionInfo,
  type SidebarOrder,
  type SidebarOrderSetParams,
} from '../types';
import {
  errorToast,
  isChildSessionVisible,
  isMainSessionVisible,
  setState,
  skey,
  state,
  toast,
  type HostEntry,
  type State,
  type Upgrade,
} from './state';
import {
  botNotifyDeduper,
  hostEvictListeners,
  hostSessionsSyncedListeners,
  sessionEvictListeners,
  snippetCache,
  upgradeHostSeq,
} from './bus';
import { normalizeHostStatus } from './agents';
import {
  bump,
  cancelCatchUpTimer,
  cancelInactiveCleanup,
  cancelPersistTimer,
  catchUpTimers,
  catching,
  deleteSessionDiskCache,
  hostClockSamples,
  inFlightHydrate,
  inFlightUnsub,
  inactiveTimers,
  isSessionActive,
  lastCatch,
  persistTimers,
  olderGen,
  persistedFingerprints,
  reconcileActiveStreamWithInfo,
  sessionData,
  sessionSubs,
  staleBackoff,
  syncGen,
  unsubQueue,
} from './streams';
import { pendingFiles } from './panelBridge';
import { applySessionRemoval, tryRestoreLastSession } from './navigation';

// ---------- Hosts and session list ----------

export function evictSession(hostId: string, sid: string) {
  const key = skey(hostId, sid);
  cancelInactiveCleanup(key);
  cancelCatchUpTimer(key);
  cancelPersistTimer(key);
  unsubQueue.clearSession(hostId, sid);
  clearComposerState(key);
  deleteChatScrollState(key);
  deleteReviewPaneState(key);
  clearSessionImageCache(hostId, sid);
  for (const fn of sessionEvictListeners) fn(hostId, sid);
  sessionData.delete(key);
  sessionSubs.delete(key);
  lastCatch.delete(key);
  catching.delete(key);
  syncGen.delete(key);
  olderGen.delete(key);
  staleBackoff.delete(key);
  inFlightUnsub.delete(key);
  persistedFingerprints.delete(key);
  inFlightHydrate.delete(key);
  pendingFiles.delete(key);
}

function evictHost(hostId: string) {
  hostClockSamples.delete(hostId);
  for (const fn of hostEvictListeners) fn(hostId);
  const prefix = `${hostId}::`;
  for (const key of [...sessionData.keys()]) {
    if (key.startsWith(prefix)) evictSession(hostId, key.slice(prefix.length));
  }
  for (const key of [...inactiveTimers.keys()]) {
    if (key.startsWith(prefix)) cancelInactiveCleanup(key);
  }
  for (const key of [...catchUpTimers.keys()]) {
    if (key.startsWith(prefix)) cancelCatchUpTimer(key);
  }
  for (const key of [...persistTimers.keys()]) {
    if (key.startsWith(prefix)) cancelPersistTimer(key);
  }
  for (const key of [...sessionSubs.keys()]) {
    if (key.startsWith(prefix)) sessionSubs.delete(key);
  }
  for (const key of [...lastCatch.keys()]) {
    if (key.startsWith(prefix)) lastCatch.delete(key);
  }
  for (const key of [...catching.keys()]) {
    if (key.startsWith(prefix)) catching.delete(key);
  }
  syncGen.deleteHost(hostId);
  olderGen.deleteHost(hostId);
  for (const key of [...staleBackoff.keys()]) {
    if (key.startsWith(prefix)) staleBackoff.delete(key);
  }
  for (const key of [...inFlightUnsub.keys()]) {
    if (key.startsWith(prefix)) inFlightUnsub.delete(key);
  }
  for (const key of [...persistedFingerprints.keys()]) {
    if (key.startsWith(prefix)) persistedFingerprints.delete(key);
  }
  for (const key of [...inFlightHydrate.keys()]) {
    if (key.startsWith(prefix)) inFlightHydrate.delete(key);
  }
  for (const key of [...pendingFiles.keys()]) {
    if (key.startsWith(prefix)) pendingFiles.delete(key);
  }
  deleteSessionDiskCache(hostId);
  unsubQueue.clearHost(hostId);
  clearDirtyDraftsForHost(hostId);
  clearFilePanelHostStorage(hostId);
  clearChatScrollStateForHost(hostId);
  clearReviewPaneStateForHost(hostId);
  clearHostImageCaches(hostId);
  snippetCache.delete(hostId);
  dropHostBots(hostId);
  botNotifyDeduper.clearHost(hostId);
  upgradeHostSeq.delete(hostId);
  setState((s) => {
    const sessions = { ...s.sessions };
    const deploy = { ...s.deploy };
    const upgrades = { ...s.upgrades };
    const toolJobs = { ...s.toolJobs };
    delete sessions[hostId];
    delete deploy[hostId];
    delete upgrades[hostId];
    delete toolJobs[hostId];
    return { sessions, deploy, upgrades, toolJobs };
  });
  applySessionRemoval((r) => r.hostId === hostId);
  markHostSessionsDisconnected(hostId);
  sidebarOrderSync.onDisconnect(hostId);
  forgetHost(hostId);
}

export async function refreshHosts() {
  const prevIds = state.hosts.map((h) => h.config.id);
  const r = await hubCall<{
    hosts: HostEntry[];
    localSupported: boolean;
    upgrades?: Record<string, { phase: Upgrade['phase']; message: string; detail?: ErrorDetail | null; progress?: number | null; seq?: number }>;
    upgradeSeq?: number;
  }>('hosts.list');
  const hosts = localizeHostEntries(
    r.hosts.map((h) => ({ ...h, status: normalizeHostStatus(h.status ?? { status: 'disconnected' as const }) })),
  );
  const nextIds = new Set(hosts.map((h) => h.config.id));
  for (const id of prevIds) {
    if (!nextIds.has(id)) evictHost(id);
  }
  const snapSeq = typeof r.upgradeSeq === 'number' ? r.upgradeSeq : undefined;
  setState((s) => {
    const patch: Partial<State> = { hosts, hostsLoaded: true, localSupported: r.localSupported };
    if (r.upgrades && typeof r.upgrades === 'object') {
      const upgrades: Record<string, Upgrade> = {};
      for (const [id, cur] of Object.entries(s.upgrades)) {
        if (!nextIds.has(id)) continue;
        const curHostSeq = upgradeHostSeq.get(id) ?? 0;
        if (cur.phase === 'error' || (snapSeq !== undefined && curHostSeq > snapSeq)) {
          upgrades[id] = cur;
        }
      }
      for (const [id, active] of Object.entries(r.upgrades)) {
        if (!nextIds.has(id)) continue;
        const prev = s.upgrades[id];
        if (typeof active.seq === 'number') {
          const curHostSeq = upgradeHostSeq.get(id) ?? 0;
          if (active.seq < curHostSeq) continue;
          if (active.seq === curHostSeq && !prev) continue;
          upgradeHostSeq.set(id, active.seq);
        }
        const background =
          active.phase === 'waiting'
            ? false
            : prev && prev.phase !== 'waiting'
              ? Boolean(prev.background)
              : false;
        upgrades[id] = {
          phase: active.phase,
          message: active.message,
          detail: active.detail ?? null,
          progress: active.progress,
          background,
        };
      }
      patch.upgrades = upgrades;
    }
    return patch;
  });
  for (const h of hosts) if (h.status.status === 'connected') {
    refreshSessions(h.config.id);
    refreshSidebarOrder(h.config.id);
    reportLang(h.config.id);
    refreshBots(h.config.id);
    void refreshRemoteDesktopHost(h.config.id).then(() => {
      void refreshNotesBootstrap();
    });
  }
  return hosts;
}

/** Tell yi-agentd the UI language, so the "continue" it sends by itself after a usage limit matches it. Older daemons lack the method */
export function reportLang(hostId: string) {
  rpc(hostId, 'settings.uiLang', { lang: getLang() }).catch(() => {});
}

// ---------- Host-wide custom sidebar order (daemon-synced with legacy localStorage fallback) ----------

function sidebarOrderLocalKey(hostId: string): string {
  return `sidebar-order-${hostId}`;
}

function sidebarOrderLocalFlatKey(hostId: string): string {
  return `sidebar-order-flat-${hostId}`;
}

function readLocalSidebarOrder(hostId: string): SidebarOrder | null {
  const raw = lsGet<Partial<SidebarOrder> | null>(sidebarOrderLocalKey(hostId), null);
  if (!raw || typeof raw !== 'object') return null;
  const norm = normalizeSidebarOrder(raw);
  return isSidebarOrderEmpty(norm) ? null : norm;
}

function clearLocalSidebarOrder(hostId: string) {
  try {
    localStorage.removeItem(sidebarOrderLocalKey(hostId));
  } catch {
    /* ignore storage errors */
  }
}

function readLocalSidebarFlatOrder(hostId: string): LocalFlatOrderRecord | null {
  const raw = lsGet<unknown>(sidebarOrderLocalFlatKey(hostId), null);
  if (Array.isArray(raw)) {
    const ids = normalizeSidebarOrder({ flat: raw as string[] }).flat;
    return ids.length > 0 ? { ids } : null;
  }
  if (raw && typeof raw === 'object' && Array.isArray((raw as { ids?: unknown }).ids)) {
    const ids = normalizeSidebarOrder({ flat: (raw as { ids: string[] }).ids }).flat;
    if (ids.length === 0) return null;
    const rawRev = (raw as { baseRev?: unknown }).baseRev;
    const baseRev =
      typeof rawRev === 'number' && Number.isFinite(rawRev) && rawRev >= 0 ? Math.floor(rawRev) : undefined;
    return baseRev !== undefined ? { ids, baseRev } : { ids };
  }
  return null;
}

function clearLocalSidebarFlatOrder(hostId: string) {
  try {
    localStorage.removeItem(sidebarOrderLocalFlatKey(hostId));
  } catch {
    /* ignore storage errors */
  }
}

export const sidebarOrderSync = createSidebarOrderSync({
  rpcGet: (hostId) => rpc<SidebarOrder>(hostId, 'sidebar.order.get'),
  rpcSet: (hostId, params) => rpc<SidebarOrder>(hostId, 'sidebar.order.set', { ...params }),
  getUiOrder: (hostId) => state.sidebarOrder[hostId] ?? EMPTY_SIDEBAR_ORDER,
  setUiOrder: (hostId, order) => {
    setState((s) => ({
      sidebarOrder: { ...s.sidebarOrder, [hostId]: order },
    }));
  },
  readLocal: readLocalSidebarOrder,
  writeLocal: (hostId, order) => lsSet(sidebarOrderLocalKey(hostId), order),
  clearLocal: clearLocalSidebarOrder,
  readLocalFlat: readLocalSidebarFlatOrder,
  writeLocalFlat: (hostId, record) => lsSet(sidebarOrderLocalFlatKey(hostId), record),
  clearLocalFlat: clearLocalSidebarFlatOrder,
  isUnknownMethod,
  isConflict: (err) =>
    rpcErrorCode(err) === RPC_ERR.CONFLICT || rpcErrorKey(err) === 'sidebar.orderConflict',
  onConflict: (err) => {
    toast(trErr(err instanceof Error ? err.message : String(err), rpcErrorDetail(err)), 'info');
  },
  onError: errorToast,
});

export function refreshSidebarOrder(hostId: string, forceApply = false): Promise<boolean> {
  return sidebarOrderSync.refresh(hostId, forceApply);
}

export function hasLoadedSidebarOrder(hostId: string): boolean {
  return sidebarOrderSync.hasLoaded(hostId);
}

// Tracks whether `session.list` has completed in the host's current connected cycle (prevents snapshotting partial/stale lists).
const loadedSessionsHosts = new Set<string>();
const sessionLoadGen = new Map<string, number>();

export function markHostSessionsDisconnected(hostId: string) {
  loadedSessionsHosts.delete(hostId);
  sessionLoadGen.set(hostId, (sessionLoadGen.get(hostId) ?? 0) + 1);
}

export function hasLoadedSessions(hostId: string): boolean {
  return loadedSessionsHosts.has(hostId);
}

/** Update or reset one sidebar order scope with optimistic UI and serialized optimistic-lock writes.
 *  Resolves `true` only when the change genuinely persisted (daemon or legacy local fallback). */
export function updateSidebarOrder(
  hostId: string,
  params: Omit<SidebarOrderSetParams, 'expectedRev'>,
): Promise<boolean> {
  return sidebarOrderSync.update(hostId, params);
}

export async function refreshSessions(hostId: string) {
  const gen = sessionLoadGen.get(hostId) ?? 0;
  try {
    const list = await rpc<SessionInfo[]>(hostId, 'session.list');
    if ((sessionLoadGen.get(hostId) ?? 0) !== gen) return;
    pruneHostSessions(hostId, list);
    pruneFilePanelHostStorage(
      hostId,
      list.map((x) => x.id),
    );
    for (const fn of hostSessionsSyncedListeners) fn(hostId, list);
    seedSideChatBaseline(hostId, list);
    const before = new Map((state.sessions[hostId] ?? []).map((x) => [x.id, x]));
    const seenNow: { hostId: string; sessionId: string; endedAt: number }[] = [];
    for (const x of list) {
      recordChange(hostId, before.get(x.id), x, list);
      const embeddedSide = isSideChatSession(x) || (!!x.sideChat && !x.bot);
      const visible = embeddedSide ? isChildSessionVisible(hostId, x.id) : isMainSessionVisible(hostId, x.id);
      if (visible && x.turn?.endedAt && unseenTurn(hostId, x)) {
        seenNow.push({ hostId, sessionId: x.id, endedAt: x.turn.endedAt });
      }
    }
    if (seenNow.length) markSeen(seenNow);
    setState((s) => ({ sessions: { ...s.sessions, [hostId]: list } }));
    loadedSessionsHosts.add(hostId);
    tryRestoreLastSession(hostId, list);
    for (const x of list) {
      const k = skey(hostId, x.id);
      const cached = sessionData.get(k);
      if (cached && invalidateStaleLivePlaceholder(cached, x)) {
        bump(k);
      }
      if (isSessionActive(k)) reconcileActiveStreamWithInfo(hostId, x);
    }
  } catch {
    /* host not connected */
  }
}
