import { useSyncExternalStore } from 'react';
import { onHostEvicted, onSessionEvicted, openFileInPanel, skey } from './store';
import type { ToolKind } from './types';
import { isMobile } from './util';

export const SUBAGENT_PREFIX = 'subagent:';

export const isSubagentTab = (t: string | null | undefined): boolean =>
  !!t && t.startsWith(SUBAGENT_PREFIX) && t.length > SUBAGENT_PREFIX.length;

export const subagentTabTaskId = (t: string): string => t.slice(SUBAGENT_PREFIX.length);
export const subagentTabPath = (taskId: string): string => SUBAGENT_PREFIX + taskId;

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
  /** Ordered list of subagent taskIds currently open in this session's desktop FilePanel (in-memory only, survives session switches) */
  desktopOpenedIds: string[];
  /** Last selected subagent taskId in this session's desktop FilePanel (null if a non-subagent tab was active) */
  desktopSelectedTaskId: string | null;
  /** Mobile dedicated bottom drawer state */
  mobileOpen: boolean;
  mobileActiveTaskId: string | null;
  /** Ordered list of subagent taskIds explicitly opened on mobile during this session */
  mobileOpenedIds: string[];
}

const EMPTY_UI: SessionSubagentUi = {
  metas: {},
  desktopActiveTaskId: null,
  desktopOpenedIds: [],
  desktopSelectedTaskId: null,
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

export function getDesktopSubagentTabs(hostId: string, sessionId: string): { openedIds: string[]; selectedTaskId: string | null } {
  const ui = getOrEmpty(skey(hostId, sessionId));
  return { openedIds: ui.desktopOpenedIds, selectedTaskId: ui.desktopSelectedTaskId };
}

function sameIdList(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

export function syncDesktopSubagentTabs(
  hostId: string,
  sessionId: string,
  openedIds: readonly string[],
  selectedTaskId: string | null,
) {
  const key = skey(hostId, sessionId);
  const deduped = [...new Set(openedIds.filter(Boolean))];
  const nextSelected = selectedTaskId && deduped.includes(selectedTaskId) ? selectedTaskId : null;
  update(key, (cur) => {
    if (sameIdList(cur.desktopOpenedIds, deduped) && cur.desktopSelectedTaskId === nextSelected) return cur;
    return { ...cur, desktopOpenedIds: deduped, desktopSelectedTaskId: nextSelected };
  });
}

function rememberDesktopSubagentTab(hostId: string, sessionId: string, taskId: string) {
  const key = skey(hostId, sessionId);
  update(key, (cur) => {
    const nextOpened = cur.desktopOpenedIds.includes(taskId) ? cur.desktopOpenedIds : [...cur.desktopOpenedIds, taskId];
    if (nextOpened === cur.desktopOpenedIds && cur.desktopSelectedTaskId === taskId) return cur;
    return { ...cur, desktopOpenedIds: nextOpened, desktopSelectedTaskId: taskId };
  });
}

export function forgetDesktopSubagentTabs(hostId: string, sessionId: string, taskIds: readonly string[]) {
  if (!taskIds.length) return;
  const remove = new Set(taskIds);
  const key = skey(hostId, sessionId);
  update(key, (cur) => {
    const nextOpened = cur.desktopOpenedIds.filter((id) => !remove.has(id));
    const nextSelected = cur.desktopSelectedTaskId && !remove.has(cur.desktopSelectedTaskId) ? cur.desktopSelectedTaskId : null;
    if (nextOpened.length === cur.desktopOpenedIds.length && nextSelected === cur.desktopSelectedTaskId) return cur;
    return { ...cur, desktopOpenedIds: nextOpened, desktopSelectedTaskId: nextSelected };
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
  if (store.delete(key)) emit();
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

/** Open the read-only subagent inspector: right-side FilePanel tab on desktop, dedicated bottom drawer on mobile. */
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
  if (isMobile()) {
    selectMobileSubagent(hostId, sessionId, meta.taskId);
  } else {
    rememberDesktopSubagentTab(hostId, sessionId, meta.taskId);
    openFileInPanel(hostId, sessionId, subagentTabPath(meta.taskId));
  }
}

/** Check whether `taskId` is currently open and active in the subagent inspector (desktop tab or mobile drawer). */
export function isSubagentViewing(ui: SessionSubagentUi, taskId: string): boolean {
  if (isMobile()) return ui.mobileOpen && ui.mobileActiveTaskId === taskId;
  return ui.desktopActiveTaskId === taskId;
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
