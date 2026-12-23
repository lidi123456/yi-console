// Global state: hosts, session list and the current view live in one small store;
// each session's event stream is stored separately (large, changes often) and subscribers are notified per session.

import { useSyncExternalStore } from 'react';
import { getLang, onLangChange, trErr } from '../i18n';
import { rpcErrorDetail, type ErrorDetail } from '../rpcError';
import { hubCall, isTauri } from '../transport';
import {
  localizeHostEntries,
  type AgentId,
  type BackgroundPrefs,
  type ClientSettings,
  type HostConfig,
  type HostStatus,
  type NotifyPrefs,
  type SessionCachePrefs,
  type SessionInfo,
  type SidebarOrder,
  type ToolJob,
  type ToolKind,
} from '../types';

export const isMobile = isTauri && typeof navigator !== 'undefined' && /Android|iPhone|iPad/i.test(navigator.userAgent);

export type SettingsSection =
  | 'appearance'
  | 'notify'
  | 'about'
  | 'connect'
  | 'tools'
  | 'sessions'
  | 'ai'
  | 'snippets';

export type View =
  | { kind: 'home' }
  | { kind: 'hosts'; editId?: string }
  /** seq: scroll to this message after opening (jumped here from session/global search); jumpNonce distinguishes repeated jumps to the same seq */
  | { kind: 'session'; hostId: string; sessionId: string; seq?: number; jumpNonce?: number }
  | { kind: 'search'; q?: string }
  /** cwd: only history sessions under this directory (including subdirectories) */
  | { kind: 'history'; hostId: string; cwd?: string }
  | { kind: 'files'; hostId: string; path?: string }
  | { kind: 'stats'; hostId: string }
  | { kind: 'ports'; hostId: string }
  | { kind: 'memory'; hostId: string; cwd?: string }
  | { kind: 'settings'; hostId?: string; section?: SettingsSection; addKind?: 'ssh' | 'relay' }
  | { kind: 'prefs' }
  /** Transient chat shell shown immediately (0ms) while a newly clicked Bot finishes creating */
  | { kind: 'botCreating'; hostId: string; name: string; tool: AgentId; avatar?: string }
  /** A Bot's details. src: hostId (defaults to 'local') */
  | { kind: 'bot'; botId: string; src?: string }
  /** Bot connectors and YCP gateway management */
  | { kind: 'connectors'; src?: string }
  /** Every event a Bot received */
  | { kind: 'botEvents'; botId: string; src?: string }
  /** Unified Notes & Requirements workspace */
  | { kind: 'notes'; vaultId?: string; path?: string; src?: string; anchor?: string }
  /** New session page (`NewSession.tsx`) */
  | ({ kind: 'new' } & NewSessionParams);

/** What the new session page opens with */
export interface NewSessionParams {
  hostId?: string;
  cwd?: string;
  tool?: string;
  acpAgentId?: string;
  resumeId?: string;
  title?: string;
  /** Continue with another tool: the original session's tool (the new session can't pick it), the prefilled first
   *  message, the original session (`session.create` handoffFrom), its permission mode (kept if the new tool has it,
   *  else default, never raised) and tools to avoid as the default pick (sessions of theirs wait for a limit reset) */
  handoff?: { from: ToolKind; fromAcpAgentId?: string | null; prompt: string; fromId?: string; perm?: string | null; avoid?: ToolKind[] };
  /** Dispatched note context from the Notes workspace */
  noteRef?: {
    vaultId: string;
    path: string;
    title: string;
    body: string;
    planMode?: boolean;
    src?: string;
    role?: string;
  };
}

export interface HostEntry {
  config: HostConfig;
  status: HostStatus;
}

export interface Toast {
  id: number;
  text: string;
  kind: 'info' | 'error' | 'loading';
  action?: { label: string; run: () => void };
}

export interface Upgrade {
  /** waiting: waiting for the turn to end; uploading / restarting: upgrading, UI temporarily unusable */
  phase: 'waiting' | 'uploading' | 'restarting' | 'done' | 'error';
  message: string;
  detail?: ErrorDetail | null;
  progress?: number | null;
  /** Collapsed from UpgradeOverlay into the title-bar status pill */
  background?: boolean;
}

export interface State {
  hosts: HostEntry[];
  hostsLoaded: boolean;
  localSupported: boolean;
  sessions: Record<string, SessionInfo[]>;
  /** Host-wide custom sidebar ordering synced from daemon (`daemon_meta`) or legacy localStorage fallback */
  sidebarOrder: Record<string, SidebarOrder>;
  view: View;
  deploy: Record<string, string[]>;
  /** yi-agentd upgrade progress, per host */
  upgrades: Record<string, Upgrade>;
  /** Tool upgrade jobs (`tools.updating`), per host and tool */
  toolJobs: Record<string, Record<string, ToolJob>>;
  toasts: Toast[];
  transport: 'open' | 'closed' | 'connecting';
  sidebarOpen: boolean;
  /** This device's settings (proxy, notifications), stored in the client data directory */
  client: ClientSettings | null;
  detectedProxy: string | null;
  detectedProxyDetail: ErrorDetail | null;
  /** Ctrl+K command palette */
  palette: boolean;
  /** Quick modal to continue or batch-import external CLI sessions */
  cliImportModal: { hostId: string; cwd?: string } | null;
  /** Desktop: sidebar collapsed */
  sidebarHidden: boolean;
  /** Whether back / forward are possible (title bar buttons) */
  canBack: boolean;
  canForward: boolean;
}

export let state: State = {
  hosts: [],
  hostsLoaded: false,
  localSupported: true,
  sessions: {},
  sidebarOrder: {},
  view: { kind: 'new' },
  deploy: {},
  upgrades: {},
  toolJobs: {},
  toasts: [],
  transport: 'connecting',
  sidebarOpen: false,
  client: null,
  detectedProxy: null,
  detectedProxyDetail: null,
  palette: false,
  cliImportModal: null,
  sidebarHidden: (() => {
    try {
      return localStorage.getItem('yi-console-sidebar-hidden') === '1';
    } catch {
      return false;
    }
  })(),
  canBack: false,
  canForward: false,
};

const subs = new Set<() => void>();

export function getState() {
  return state;
}

export function setState(patch: Partial<State> | ((s: State) => Partial<State>)) {
  const p = typeof patch === 'function' ? patch(state) : patch;
  const next = p.hosts ? { ...p, hosts: localizeHostEntries(p.hosts) } : p;
  state = { ...state, ...next };
  for (const f of subs) f();
}

if (typeof window !== 'undefined') {
  onLangChange(() => {
    const next = localizeHostEntries(state.hosts);
    if (next !== state.hosts) setState({ hosts: next });
  });
}

export function useStore<T>(sel: (s: State) => T): T {
  return useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    () => sel(state),
  );
}

export const skey = (hostId: string, sid: string) => `${hostId}::${sid}`;

/** Embedded child panes (side chat / review tabs) currently mounted and visible inside their parent session's right panel */
export const visibleChildSessions = new Map<string, number>();

export function isChildSessionVisible(hostId: string, childSessionId: string): boolean {
  return (visibleChildSessions.get(skey(hostId, childSessionId)) ?? 0) > 0;
}

export function isMainSessionVisible(hostId: string, sessionId: string): boolean {
  const v = state.view;
  const visible = typeof document === 'undefined' || document.visibilityState === 'visible';
  if (!visible) return false;
  return (v.kind === 'session' && v.hostId === hostId && v.sessionId === sessionId) || isChildSessionVisible(hostId, sessionId);
}

// ---------- Toasts and notifications ----------

let toastId = 1;

/** Shows a toast. A 'loading' toast stays until dismissed; the returned function removes it. info/error auto-dismiss. */
export function toast(text: string, kind: Toast['kind'] = 'info', action?: Toast['action'], durationMs?: number): () => void {
  const t: Toast = { id: toastId++, text, kind, action };
  setState((s) => ({ toasts: [...s.toasts.slice(-3), t] }));
  const close = () => setState((s) => ({ toasts: s.toasts.filter((x) => x.id !== t.id) }));
  if (kind !== 'loading') setTimeout(close, durationMs ?? (kind === 'error' ? 8000 : action ? 6000 : 4000));
  return close;
}

/// Turn all kinds of errors into one sentence: Tauri mobile plugins reject with objects like {message, code}
export function errText(e: unknown): string {
  if (e instanceof Error) return trErr(e);
  if (typeof e === 'string') return trErr(e);
  if (e && typeof e === 'object') {
    const detail = rpcErrorDetail(e);
    const m = (e as { message?: unknown; error?: unknown }).message ?? (e as { error?: unknown }).error;
    if (detail) return trErr(typeof m === 'string' ? m : '', detail);
    if (typeof m === 'string' && m) return trErr(m);
    try {
      return JSON.stringify(e);
    } catch {
      /* circular references and such: fall back to String */
    }
  }
  return trErr(String(e));
}

export function errorToast(e: unknown) {
  toast(errText(e), 'error');
}

export const DEFAULT_NOTIFY: NotifyPrefs = {
  enabled: true,
  onTurnEnd: true,
  onPermission: true,
  when: 'away',
  showPreview: true,
};

export const DEFAULT_BACKGROUND: BackgroundPrefs = {
  enabled: true,
  backToBackground: true,
  excludeFromRecents: false,
};

export const DEFAULT_SESSION_CACHE: SessionCachePrefs = {
  maxMb: 100,
};

export const SESSION_CACHE_LIMIT_OPTIONS = [0, 50, 100, 200, 500, 1024];

export function syncUiState(foreground?: boolean) {
  if (!isMobile) return;
  const v = state.view;
  const activeHostId = v.kind === 'session' ? v.hostId : '';
  const activeSessionId = v.kind === 'session' ? v.sessionId : '';
  // Omit `foreground` on normal UI navigation so native Activity/Window lifecycle stays authoritative; pass it explicitly on IPC reconnect.
  hubCall('client.setUiState', {
    ...(foreground !== undefined ? { foreground } : {}),
    activeHostId,
    activeSessionId,
    lang: getLang(),
  }).catch(() => {});
}
