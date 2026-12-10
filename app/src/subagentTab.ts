import { useSyncExternalStore } from 'react';
import { getState, onHostEvicted, onSessionEvicted, openFileInPanel, panelSessionId, sessionInfo, skey } from './store';
import {
  isSubagentTab,
  parseSubagentTab,
  SUBAGENT_PREFIX,
  subagentTabOwnerSession,
  subagentTabPath,
  subagentTabTaskId,
  type ParsedSubagentTab,
} from './subagentTabPath';
import type { ToolKind } from './types';
import { isMobile } from './util';

export {
  isSubagentTab,
  parseSubagentTab,
  SUBAGENT_PREFIX,
  subagentTabOwnerSession,
  subagentTabPath,
  subagentTabTaskId,
  type ParsedSubagentTab,
};

export interface SubagentMeta {
  taskId: string;
  title: string;
  tool?: ToolKind;
  status?: string;
  /** Parent tool call input carried as fallback when disk logs are missing or empty. */
  fallbackInput?: string;
  /** Parent tool call output carried as fallback when disk logs are missing or empty. */
  fallbackOutput?: string;
  /** Whether the parent tool call itself returned an error. */
  fallbackError?: boolean;
}

interface SessionSubagentUi {
  /** Known metadata for opened or inspected subagent tabs in this session */
  metas: Record<string, SubagentMeta>;
  /** Currently active subagent taskId inside a mounted & visible desktop FilePanel (null if hidden/unmounted/other tab) */
  desktopActiveTaskId: string | null;
  /** Ordered list of subagent tab paths (`subagent:<taskId>` or `subagent:<ownerSid>/<taskId>`) currently open in this session's desktop FilePanel (in-memory only, survives session switches) */
  desktopOpenedPaths: string[];
  /** Last selected subagent tab path in this session's desktop FilePanel (null if a non-subagent tab was active) */
  desktopSelectedPath: string | null;
  /** Mobile / drawer inspector state */
  mobileOpen: boolean;
  mobileActiveTaskId: string | null;
  /** Ordered list of subagent taskIds explicitly opened in the drawer during this session */
  mobileOpenedIds: string[];
}

const EMPTY_UI: SessionSubagentUi = {
  metas: {},
  desktopActiveTaskId: null,
  desktopOpenedPaths: [],
  desktopSelectedPath: null,
  mobileOpen: false,
  mobileActiveTaskId: null,
  mobileOpenedIds: [],
};

const store = new Map<string, SessionSubagentUi>();
const listeners = new Set<() => void>();
let version = 0;

function emit() {
  version += 1;
  for (const fn of listeners) fn();
}

function getOrEmpty(sessionKey: string): SessionSubagentUi {
  return store.get(sessionKey) ?? EMPTY_UI;
}

function update(sessionKey: string, fn: (cur: SessionSubagentUi) => SessionSubagentUi) {
  const prev = getOrEmpty(sessionKey);
  const next = fn(prev);
  if (next === prev) return;
  store.set(sessionKey, next);
  emit();
}

export function subscribeSubagentUi(fn: () => void) {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}

export function useSubagentUiVersion(): number {
  return useSyncExternalStore(
    subscribeSubagentUi,
    () => version,
    () => version,
  );
}

export function useSessionSubagentUi(hostId: string, sessionId: string): SessionSubagentUi {
  const key = skey(hostId, sessionId);
  return useSyncExternalStore(
    subscribeSubagentUi,
    () => getOrEmpty(key),
    () => EMPTY_UI,
  );
}

export function getSubagentMeta(hostId: string, sessionId: string, taskId: string): SubagentMeta | undefined {
  return getOrEmpty(skey(hostId, sessionId)).metas[taskId];
}

export function upsertSubagentMeta(hostId: string, sessionId: string, meta: Partial<SubagentMeta> & { taskId: string }) {
  const key = skey(hostId, sessionId);
  update(key, (cur) => {
    const prev = cur.metas[meta.taskId];
    const nextMeta: SubagentMeta = {
      taskId: meta.taskId,
      title: meta.title?.trim() || prev?.title || '',
      tool: meta.tool ?? prev?.tool,
      status: meta.status ?? prev?.status,
      fallbackInput: meta.fallbackInput !== undefined ? meta.fallbackInput : prev?.fallbackInput,
      fallbackOutput: meta.fallbackOutput !== undefined ? meta.fallbackOutput : prev?.fallbackOutput,
      fallbackError: meta.fallbackError !== undefined ? meta.fallbackError : prev?.fallbackError,
    };
    if (
      prev &&
      prev.title === nextMeta.title &&
      prev.tool === nextMeta.tool &&
      prev.status === nextMeta.status &&
      prev.fallbackInput === nextMeta.fallbackInput &&
      prev.fallbackOutput === nextMeta.fallbackOutput &&
      prev.fallbackError === nextMeta.fallbackError
    ) {
      return cur;
    }
    return { ...cur, metas: { ...cur.metas, [meta.taskId]: nextMeta } };
  });
}

export function setDesktopActiveSubagent(hostId: string, sessionId: string, taskId: string | null) {
  const key = skey(hostId, sessionId);
  update(key, (cur) => (cur.desktopActiveTaskId === taskId ? cur : { ...cur, desktopActiveTaskId: taskId }));
}

export function getDesktopSubagentTabs(hostId: string, sessionId: string): { openedPaths: string[]; selectedPath: string | null } {
  const ui = getOrEmpty(skey(hostId, sessionId));
  return { openedPaths: ui.desktopOpenedPaths, selectedPath: ui.desktopSelectedPath };
}

function sameIdList(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

export function syncDesktopSubagentTabs(
  hostId: string,
  sessionId: string,
  openedPaths: readonly string[],
  selectedPath: string | null,
) {
  const key = skey(hostId, sessionId);
  const deduped = [...new Set(openedPaths.filter(isSubagentTab))];
  const nextSelected = selectedPath && deduped.includes(selectedPath) ? selectedPath : null;
  update(key, (cur) => {
    if (sameIdList(cur.desktopOpenedPaths, deduped) && cur.desktopSelectedPath === nextSelected) return cur;
    return { ...cur, desktopOpenedPaths: deduped, desktopSelectedPath: nextSelected };
  });
}

function rememberDesktopSubagentTab(hostId: string, sessionId: string, tabPath: string) {
  if (!isSubagentTab(tabPath)) return;
  const key = skey(hostId, sessionId);
  update(key, (cur) => {
    const nextOpened = cur.desktopOpenedPaths.includes(tabPath) ? cur.desktopOpenedPaths : [...cur.desktopOpenedPaths, tabPath];
    if (nextOpened === cur.desktopOpenedPaths && cur.desktopSelectedPath === tabPath) return cur;
    return { ...cur, desktopOpenedPaths: nextOpened, desktopSelectedPath: tabPath };
  });
}

export function forgetDesktopSubagentTabs(hostId: string, sessionId: string, tabPaths: readonly string[]) {
  if (!tabPaths.length) return;
  const remove = new Set(tabPaths);
  const key = skey(hostId, sessionId);
  update(key, (cur) => {
    const nextOpened = cur.desktopOpenedPaths.filter((p) => !remove.has(p));
    const nextSelected = cur.desktopSelectedPath && !remove.has(cur.desktopSelectedPath) ? cur.desktopSelectedPath : null;
    if (nextOpened.length === cur.desktopOpenedPaths.length && nextSelected === cur.desktopSelectedPath) return cur;
    return { ...cur, desktopOpenedPaths: nextOpened, desktopSelectedPath: nextSelected };
  });
}

export function closeMobileSubagentDrawer(hostId: string, sessionId: string) {
  const key = skey(hostId, sessionId);
  update(key, (cur) => (cur.mobileOpen ? { ...cur, mobileOpen: false } : cur));
}

export function selectMobileSubagent(hostId: string, sessionId: string, taskId: string) {
  const key = skey(hostId, sessionId);
  update(key, (cur) => ({
    ...cur,
    mobileOpen: true,
    mobileActiveTaskId: taskId,
    mobileOpenedIds: cur.mobileOpenedIds.includes(taskId) ? cur.mobileOpenedIds : [...cur.mobileOpenedIds, taskId],
  }));
}

export function clearSessionSubagentUi(hostId: string, sessionId: string) {
  const key = skey(hostId, sessionId);
  let changed = store.delete(key);
  const hostPrefix = `${hostId}::`;
  for (const [entryKey, cur] of store.entries()) {
    if (!entryKey.startsWith(hostPrefix)) continue;
    const nextOpened = cur.desktopOpenedPaths.filter((p) => parseSubagentTab(p)?.ownerSessionId !== sessionId);
    const nextSelected =
      cur.desktopSelectedPath && parseSubagentTab(cur.desktopSelectedPath)?.ownerSessionId === sessionId
        ? null
        : cur.desktopSelectedPath;
    if (nextOpened.length !== cur.desktopOpenedPaths.length || nextSelected !== cur.desktopSelectedPath) {
      store.set(entryKey, { ...cur, desktopOpenedPaths: nextOpened, desktopSelectedPath: nextSelected });
      changed = true;
    }
  }
  if (changed) emit();
}

export function clearHostSubagentUi(hostId: string) {
  const prefix = `${hostId}::`;
  let changed = false;
  for (const key of [...store.keys()]) {
    if (key.startsWith(prefix) && store.delete(key)) changed = true;
  }
  if (changed) emit();
}

onSessionEvicted((hostId, sid) => clearSessionSubagentUi(hostId, sid));
onHostEvicted((hostId) => clearHostSubagentUi(hostId));

/** Return the desktop FilePanel session id if one is currently available for `ownerSessionId`, else null (use drawer). */
function desktopSubagentPanelTarget(hostId: string, ownerSessionId: string): string | null {
  if (isMobile()) return null;
  const targetSid = panelSessionId(hostId, ownerSessionId);
  const st = getState();
  if (st.view.kind !== 'session' || st.view.hostId !== hostId || st.view.sessionId !== targetSid) {
    return null;
  }
  const panelSess = sessionInfo(hostId, targetSid);
  if (panelSess?.tool === 'browser' || panelSess?.tool === 'files') return null;
  return targetSid;
}

/** Open the read-only subagent inspector: right-side FilePanel tab on desktop (when hosted by a FilePanel), dedicated bottom drawer on mobile or standalone panes. */
export function openSubagentInspector(
  hostId: string,
  sessionId: string,
  meta: {
    taskId: string;
    title?: string;
    tool?: ToolKind;
    status?: string;
    fallbackInput?: string;
    fallbackOutput?: string;
    fallbackError?: boolean;
  },
) {
  if (!meta.taskId) return;
  upsertSubagentMeta(hostId, sessionId, {
    taskId: meta.taskId,
    title: meta.title ?? '',
    tool: meta.tool,
    status: meta.status,
    fallbackInput: meta.fallbackInput,
    fallbackOutput: meta.fallbackOutput,
    fallbackError: meta.fallbackError,
  });
  const panelSid = desktopSubagentPanelTarget(hostId, sessionId);
  if (panelSid) {
    const tabPath = subagentTabPath(meta.taskId, sessionId, panelSid);
    rememberDesktopSubagentTab(hostId, panelSid, tabPath);
    openFileInPanel(hostId, panelSid, tabPath);
  } else {
    selectMobileSubagent(hostId, sessionId, meta.taskId);
  }
}

/** Check whether `taskId` is currently open and active in the subagent inspector (desktop tab or bottom drawer). */
export function isSubagentViewing(ui: SessionSubagentUi, taskId: string): boolean {
  return (ui.mobileOpen && ui.mobileActiveTaskId === taskId) || (!isMobile() && ui.desktopActiveTaskId === taskId);
}

/** Compact token counter formatting (`42.6k`, `1.2M`, `850`) */
export function fmtCompactTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

/** Format duration milliseconds concisely (`18s`, `8m 42s`, `1h 12m`) */
export function fmtSubagentElapsed(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${s % 60}s`;
  return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
}
