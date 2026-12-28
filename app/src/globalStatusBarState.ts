import { normDirPath, type AcpAgentInfo, type AgentInfo, type HubEvent, type SessionInfo, type StatusLineSettings } from './types.ts';

export interface SessionBrowserBarMeta {
  profileName: string;
  color?: string;
  engineLabel: string;
}

/** Active session state and interactive callbacks published into the desktop full-window GlobalStatusBar. */
export interface SessionStatusBarBridge {
  hostId: string;
  hostName: string;
  hostConnected: boolean;
  sessionId: string;
  info: SessionInfo;
  events: HubEvent[];
  home?: string;
  toolLabel: string;
  agents?: readonly AgentInfo[];
  acpAgents?: readonly AcpAgentInfo[];
  canSwitchAuth: boolean;
  activeAccountLabel: string;
  branch: string | null;
  cwdShort: string;
  isTerminalMode: boolean;
  isFilesOnly: boolean;
  isBrowserOnly: boolean;
  browserMeta?: SessionBrowserBarMeta | null;
  onOpenAuthMenu?: (anchor: { clientX: number; clientY: number }) => void;
  onOpenWorktreeMenu?: (anchorEl: HTMLElement) => void;
  onOpenUsage?: () => void;
  onOpenChanges?: () => void;
  onCopyPath?: () => void;
}

export interface NotesStatusBarBridge {
  ownerKey?: string;
  vaultName: string;
  relPath: string;
  metaText?: string;
}

type Listener = () => void;

let sessionBridge: SessionStatusBarBridge | null = null;
const sessionListeners = new Set<Listener>();

function emitSession() {
  for (const fn of sessionListeners) fn();
}

export function setSessionStatusBar(bridge: SessionStatusBarBridge | null): void {
  sessionBridge = bridge;
  emitSession();
}

/** Clear only if the currently registered bridge still belongs to (hostId, sessionId). */
export function clearSessionStatusBar(hostId: string, sessionId: string): void {
  if (!sessionBridge) return;
  if (sessionBridge.hostId !== hostId || sessionBridge.sessionId !== sessionId) return;
  sessionBridge = null;
  emitSession();
}

export function getSessionStatusBar(): SessionStatusBarBridge | null {
  return sessionBridge;
}

export function subscribeSessionStatusBar(fn: Listener): () => void {
  sessionListeners.add(fn);
  return () => {
    sessionListeners.delete(fn);
  };
}

let notesBridge: NotesStatusBarBridge | null = null;
const notesListeners = new Set<Listener>();

function emitNotes() {
  for (const fn of notesListeners) fn();
}

export function setNotesStatusBar(bridge: NotesStatusBarBridge | null): void {
  notesBridge = bridge;
  emitNotes();
}

/** Clear only when `ownerKey` is omitted or matches the active bridge's `ownerKey`. */
export function clearNotesStatusBar(ownerKey?: string): void {
  if (!notesBridge) return;
  if (ownerKey !== undefined && notesBridge.ownerKey !== ownerKey) return;
  notesBridge = null;
  emitNotes();
}

export function getNotesStatusBar(): NotesStatusBarBridge | null {
  return notesBridge;
}

export function subscribeNotesStatusBar(fn: Listener): () => void {
  notesListeners.add(fn);
  return () => {
    notesListeners.delete(fn);
  };
}

// ---------- Passive git changed-file count cache (no extra RPC polling) ----------

const GIT_CHANGED_MAX_ENTRIES = 200;
const gitChangedMap = new Map<string, number>();
const gitChangedListeners = new Set<Listener>();
let gitChangedVersion = 0;

function emitGitChanged() {
  gitChangedVersion++;
  for (const fn of gitChangedListeners) fn();
}

export function gitChangedKey(hostId: string, cwd: string): string {
  return `${hostId}::${normDirPath(cwd)}`;
}

/** Passively record git changed-file count observed by StatusLine or FilePanel. */
export function setSessionGitChanged(hostId: string, cwd: string, count: number | null): void {
  if (!hostId || !cwd) return;
  const key = gitChangedKey(hostId, cwd);
  if (count == null || !Number.isFinite(count) || count < 0) {
    if (gitChangedMap.delete(key)) emitGitChanged();
    return;
  }
  const normalized = Math.floor(count);
  const prev = gitChangedMap.get(key);
  if (prev === normalized) {
    // Refresh recency in LRU order without triggering listeners.
    gitChangedMap.delete(key);
    gitChangedMap.set(key, normalized);
    return;
  }
  gitChangedMap.delete(key);
  gitChangedMap.set(key, normalized);
  while (gitChangedMap.size > GIT_CHANGED_MAX_ENTRIES) {
    const oldest = gitChangedMap.keys().next().value;
    if (oldest === undefined) break;
    gitChangedMap.delete(oldest);
  }
  emitGitChanged();
}

export function getSessionGitChanged(hostId: string, cwd: string): number | null {
  if (!hostId || !cwd) return null;
  const val = gitChangedMap.get(gitChangedKey(hostId, cwd));
  return val === undefined ? null : val;
}

export function getGitChangedVersion(): number {
  return gitChangedVersion;
}

export function subscribeGitChanged(fn: Listener): () => void {
  gitChangedListeners.add(fn);
  return () => {
    gitChangedListeners.delete(fn);
  };
}

export function resetGlobalStatusBarStateForTests(): void {
  sessionBridge = null;
  notesBridge = null;
  gitChangedMap.clear();
  gitChangedVersion = 0;
  emitSession();
  emitNotes();
  for (const fn of gitChangedListeners) fn();
}

// ---------- Deterministic StatusLine slot deduplication ----------

export interface GlobalStatusBarPinnedFlags {
  pinnedAccount: boolean;
  pinnedBranch: boolean;
  pinnedUsage: boolean;
  pinnedModel: boolean;
  pinnedDir: boolean;
}

/**
 * Filter built-in StatusLine `items` when rendered inside GlobalStatusBar's center custom slot so
 * fields already promoted into interactive Left/Right buttons are not duplicated.
 * Custom `template` strings and shell/native ANSI commands are NEVER stripped.
 */
export function filterDedupedStatusLineItems(
  cfg: Pick<StatusLineSettings, 'items' | 'template'>,
  pinned: GlobalStatusBarPinnedFlags,
): string[] {
  if (cfg.template.trim().length > 0) return [];
  const skip = new Set<string>(['tool']);
  if (pinned.pinnedAccount) skip.add('account');
  if (pinned.pinnedBranch) skip.add('branch');
  if (pinned.pinnedUsage) {
    skip.add('context');
    skip.add('tokens');
    skip.add('cost');
  }
  if (pinned.pinnedModel) skip.add('model');
  if (pinned.pinnedDir) {
    skip.add('dir');
    skip.add('cwd');
  }
  return cfg.items.filter((id) => !skip.has(id));
}
