import { useSyncExternalStore } from 'react';
import { openFileInPanel, skey } from './store';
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
  /** Currently active subagent taskId inside the desktop FilePanel (null if another tab is active or panel closed) */
  desktopActiveTaskId: string | null;
  /** Mobile dedicated bottom drawer state */
  mobileOpen: boolean;
  mobileActiveTaskId: string | null;
  /** Ordered list of subagent taskIds explicitly opened on mobile during this session */
  mobileOpenedIds: string[];
}

const EMPTY_UI: SessionSubagentUi = {
  metas: {},
  desktopActiveTaskId: null,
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
