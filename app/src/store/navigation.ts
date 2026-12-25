import { createPendingDeleteTracker } from '../botCleanup';
import { clearFilePanelSessionStorage } from '../filePanelLayout';
import { forgetSessions, markSeen } from '../overview';
import { recordSessionVisit, resolveAfterSessionRemoval, type SessionRef } from '../sessionNav';
import { isHostSession, type SessionInfo } from '../types';
import {
  getState,
  setState,
  skey,
  state,
  syncUiState,
  type HostEntry,
  type NewSessionParams,
  type SettingsSection,
  type View,
} from './state';
import { sessionInfo } from './agents';
import {
  cancelInactiveCleanup,
  persistSessionCacheNow,
  scheduleInactiveCleanup,
  sessionData,
  touchSession,
} from './streams';
import { resolveChildSession } from './panelBridge';

// Page back/forward and per-launch session MRU: kept in memory instead of browser/localStorage history
const past: View[] = [];
const future: View[] = [];
let recentSessions: SessionRef[] = [];
let lastNonSettingsView: View = { kind: 'new' };
let lastSettingsHostId = '';
const pendingDeletes = createPendingDeleteTracker();
let sessionJumpNonce = 0;

/** Strip transient one-shot jump metadata (`seq`, `jumpNonce`) so Back/Forward and Settings return never replay old search jumps. */
export function stripSessionJump(view: View): View {
  if (view.kind !== 'session') return view;
  if (view.seq === undefined && view.jumpNonce === undefined) return view;
  return { kind: 'session', hostId: view.hostId, sessionId: view.sessionId };
}

const sameView = (a: View, b: View) => JSON.stringify(stripSessionJump(a)) === JSON.stringify(stripSessionJump(b));
const syncNav = () => setState({ canBack: past.length > 0, canForward: future.length > 0 });

export function isSettingsView(view: View): boolean {
  return view.kind === 'settings' || view.kind === 'hosts' || view.kind === 'prefs';
}

/** Pick the best default host id for host-scoped settings: explicit -> remembered -> active view's host -> local -> first host */
export function defaultSettingsHostId(preferred?: string, hostsList: HostEntry[] = state.hosts): string {
  const valid = (id?: string) => !!id && hostsList.some((h) => h.config.id === id);
  if (valid(preferred)) return preferred!;
  if (valid(lastSettingsHostId)) return lastSettingsHostId;
  const cur = state.view;
  if ('hostId' in cur && valid(cur.hostId)) return cur.hostId!;
  const local = hostsList.find((h) => h.config.kind === 'local');
  if (local) return local.config.id;
  return hostsList[0]?.config.id ?? '';
}

export function resolveSettingsView(
  view: View,
  hostsList: HostEntry[] = state.hosts,
): { section: SettingsSection; hostId: string; addKind?: 'ssh' | 'relay' } {
  if (view.kind === 'prefs') {
    return { section: 'appearance', hostId: defaultSettingsHostId(undefined, hostsList) };
  }
  if (view.kind === 'hosts') {
    return { section: 'connect', hostId: defaultSettingsHostId(view.editId, hostsList) };
  }
  if (view.kind === 'settings') {
    const hostId = defaultSettingsHostId(view.hostId, hostsList);
    if (view.section) return { section: view.section, hostId, addKind: view.addKind };
    const h = hostsList.find((x) => x.config.id === hostId);
    const connected = h?.status.status === 'connected';
    return { section: connected ? 'sessions' : 'connect', hostId, addKind: view.addKind };
  }
  return { section: 'appearance', hostId: defaultSettingsHostId(undefined, hostsList) };
}

function normalizeView(view: View): View {
  if (!isSettingsView(view)) return view;
  const r = resolveSettingsView(view);
  if (r.hostId) lastSettingsHostId = r.hostId;
  return {
    kind: 'settings',
    section: r.section,
    ...(r.hostId ? { hostId: r.hostId } : {}),
    ...(r.addKind ? { addKind: r.addKind } : {}),
  };
}

/** Open the unified Settings Space at a specific section and optional host */
export function openSettings(opts: { section?: SettingsSection; hostId?: string; addKind?: 'ssh' | 'relay' } = {}) {
  navigate({ kind: 'settings', ...opts });
}

/** Leave Settings Space and return directly to the last non-settings view (typically the active session) */
export function leaveSettings() {
  const target = lastNonSettingsView;
  if (target.kind === 'session' && !isValidSessionFallback({ hostId: target.hostId, sessionId: target.sessionId })) {
    navigate({ kind: 'new' });
    return;
  }
  navigate(target);
}

function isValidSessionFallback(ref: SessionRef): boolean {
  if (pendingDeletes.has(skey(ref.hostId, ref.sessionId))) return false;
  const host = state.hosts.find((h) => h.config.id === ref.hostId);
  if (!host || host.status.status !== 'connected') return false;
  const info = sessionInfo(ref.hostId, ref.sessionId);
  return !!info && !info.parentId;
}

/** Mark sessions as being deleted (e.g. directory batch deletion or Bot task record deletion) so intermediate notifications do not jump to them. */
export function markSessionsDeleting(hostId: string, sessionIds: string[]): () => void {
  const keys = sessionIds.map((id) => skey(hostId, id));
  return pendingDeletes.mark(keys);
}

export function applySessionRemoval(isRemovedSession: (ref: SessionRef) => boolean) {
  const res = resolveAfterSessionRemoval<View>({
    recent: recentSessions,
    past,
    future,
    currentView: getState().view,
    isRemovedSession,
    isValidFallback: isValidSessionFallback,
    makeSessionView: (ref) => ({ kind: 'session', hostId: ref.hostId, sessionId: ref.sessionId }),
    fallbackView: { kind: 'new' },
  });
  recentSessions = res.recent;
  past.splice(0, past.length, ...res.past);
  future.splice(0, future.length, ...res.future);
  if (res.changedView) show(res.nextView, { skipPrevSeen: true });
  syncNav();
}

/** Prune deleted sessions from navigation history and, if viewing one of them, return to the previous visited session (or New Session). */
export function handleSessionsRemoved(hostId: string, sessionIds: string[]) {
  if (!sessionIds.length) return;
  const removed = new Set(sessionIds);
  applySessionRemoval((r) => r.hostId === hostId && removed.has(r.sessionId));
  forgetSessions(hostId, sessionIds);
  for (const sid of removed) clearFilePanelSessionStorage(hostId, sid);
}

export function goBack() {
  const v = past.pop();
  if (!v) return;
  future.push(stripSessionJump(getState().view));
  show(v);
  syncNav();
}

export function goForward() {
  const v = future.pop();
  if (!v) return;
  past.push(stripSessionJump(getState().view));
  show(v);
  syncNav();
}

export function toggleSidebar() {
  const hidden = !getState().sidebarHidden;
  setState({ sidebarHidden: hidden });
  try {
    localStorage.setItem('yi-console-sidebar-hidden', hidden ? '1' : '0');
  } catch {
    /* storage unavailable */
  }
}

const LAST_SESSION_KEY = 'yi-console-last-session';
const RESTORE_LAST_VIEW_KEY = 'yi-console-restore-last-view';
const KEEP_AWAKE_MODE_KEY = 'yi-console-keep-awake';
let startupRestoreAttempted = false;

export type KeepAwakeMode = 'agent' | 'on' | 'off';

export function getRestoreLastView(): boolean {
  try {
    return localStorage.getItem(RESTORE_LAST_VIEW_KEY) !== '0';
  } catch {
    return true;
  }
}

export function setRestoreLastView(enabled: boolean) {
  try {
    localStorage.setItem(RESTORE_LAST_VIEW_KEY, enabled ? '1' : '0');
  } catch { /* ignore */ }
}

export function getKeepAwakeMode(): KeepAwakeMode {
  try {
    const v = localStorage.getItem(KEEP_AWAKE_MODE_KEY);
    if (v === 'on' || v === 'off' || v === 'agent') return v;
  } catch { /* ignore */ }
  return 'agent';
}

export function setKeepAwakeMode(mode: KeepAwakeMode) {
  try {
    localStorage.setItem(KEEP_AWAKE_MODE_KEY, mode);
    window.dispatchEvent(new CustomEvent('yi-console:keep-awake-changed', { detail: mode }));
  } catch { /* ignore */ }
}

function readSavedLastSession(): SessionRef | null {
  try {
    const raw = localStorage.getItem(LAST_SESSION_KEY);
    if (!raw) return null;
    const obj = JSON.parse(raw);
    if (obj && typeof obj.hostId === 'string' && typeof obj.sessionId === 'string') {
      return { hostId: obj.hostId, sessionId: obj.sessionId };
    }
  } catch { /* ignore */ }
  return null;
}

function saveLastSession(ref: SessionRef) {
  try {
    localStorage.setItem(LAST_SESSION_KEY, JSON.stringify(ref));
  } catch { /* ignore */ }
}

export function tryRestoreLastSession(hostId: string, list: SessionInfo[]) {
  if (startupRestoreAttempted || !getRestoreLastView()) return;
  if (state.view.kind !== 'new' || past.length > 0) {
    startupRestoreAttempted = true;
    return;
  }
  const saved = readSavedLastSession();
  if (!saved) {
    startupRestoreAttempted = true;
    return;
  }
  if (saved.hostId !== hostId) return;
  const hit = list.find((s) => s.id === saved.sessionId && isHostSession(s));
  startupRestoreAttempted = true;
  if (hit) {
    replaceView({ kind: 'session', hostId, sessionId: hit.id });
  }
}

export function navigate(view: View) {
  startupRestoreAttempted = true;
  let next = normalizeView(view);
  if (next.kind === 'session') {
    const resolved = resolveChildSession(next.hostId, next.sessionId);
    if (resolved.openPanel) {
      resolved.openPanel();
      next = resolved.view;
    }
    if (next.kind === 'session' && next.seq != null) {
      next = { ...next, jumpNonce: ++sessionJumpNonce };
    }
  }
  const cur = getState().view;
  if (!sameView(cur, next)) {
    past.push(stripSessionJump(cur));
    if (past.length > 50) past.shift();
    future.length = 0;
    syncNav();
  }
  show(next);
}

/** Open the new session page */
export function openNewSession(p: NewSessionParams = {}) {
  navigate({ kind: 'new', ...p });
}

/** Show a view in place of the current one, without a back entry (the new session page hands over to its session) */
export function replaceView(view: View) {
  let next = normalizeView(view);
  if (next.kind === 'session') {
    const resolved = resolveChildSession(next.hostId, next.sessionId);
    if (resolved.openPanel) {
      resolved.openPanel();
      next = resolved.view;
    }
  }
  future.length = 0;
  syncNav();
  show(next);
}

export function openCliImportModal(hostId: string, cwd?: string) {
  setState({ cliImportModal: { hostId, cwd }, palette: false, sidebarOpen: false });
}

export function closeCliImportModal() {
  setState({ cliImportModal: null });
}

function show(view: View, opts?: { skipPrevSeen?: boolean }) {
  const prevView = state.view;
  // A turn that ended while its session was open, or that the user opens now, has been seen (overview board).
  // Skip `prevView` when leaving a deleted or evicted session so it is not re-inserted into `ov-seen`.
  const seenTargets = opts?.skipPrevSeen ? [view] : [prevView, view];
  markSeen(
    seenTargets.flatMap((v) => {
      if (v.kind !== 'session') return [];
      const info = sessionInfo(v.hostId, v.sessionId);
      if (info) return info.turn?.endedAt ? [{ hostId: v.hostId, sessionId: v.sessionId, endedAt: info.turn.endedAt }] : [];
      return [{ hostId: v.hostId, sessionId: v.sessionId }];
    }),
  );
  if (view.kind === 'session') {
    const nextKey = skey(view.hostId, view.sessionId);
    cancelInactiveCleanup(nextKey);
    const cur = sessionData.get(nextKey);
    if (cur) touchSession(nextKey, cur);
    recentSessions = recordSessionVisit(recentSessions, { hostId: view.hostId, sessionId: view.sessionId });
    saveLastSession({ hostId: view.hostId, sessionId: view.sessionId });
  }
  if (!isSettingsView(view)) {
    lastNonSettingsView = stripSessionJump(view);
  } else if (view.kind === 'settings' && view.hostId) {
    lastSettingsHostId = view.hostId;
  }
  setState({ view, sidebarOpen: false, palette: false });
  if (
    prevView.kind === 'session' &&
    (view.kind !== 'session' || prevView.hostId !== view.hostId || prevView.sessionId !== view.sessionId)
  ) {
    const prevKey = skey(prevView.hostId, prevView.sessionId);
    persistSessionCacheNow(prevView.hostId, prevView.sessionId);
    scheduleInactiveCleanup(prevKey);
    for (const s of state.sessions[prevView.hostId] ?? []) {
      if (s.parentId === prevView.sessionId) {
        persistSessionCacheNow(prevView.hostId, s.id);
        scheduleInactiveCleanup(skey(prevView.hostId, s.id));
      }
    }
  }
  syncUiState();
}
