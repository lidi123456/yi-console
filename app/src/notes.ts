// Unified Notes frontend store & source-aware RPC client.
// On desktop / yi-web, `notes.*` runs locally in the ClientHub extension (`crates/notes`, src === '').
// On phones / remote browsers, commands transparently route to a connected desktop via `client.call`
// (reusing the same desktop source discovery as `bots.ts`).

import { useSyncExternalStore } from 'react';
import { reconcilePendingNoteActivities, upsertNoteActivity } from './chatNoteParse';
import {
  extractMcpToolNames,
  hasCurrentNotesMcp,
  isNotesMcpExplicitlyDisabled,
  mergeSessionNotesMcp,
  sideChatNotesClientMcp,
  stripNotesMcpInstructions,
} from './notesMcpSync';
import { rpcErrorDetail } from './rpcError';
import { hubCall, rpc } from './transport';
import { agentCaps, type AgentInfo, type SessionClientMcp, type SessionInfo } from './types';
import { lsGet, lsSet } from './util';

export {
  hasCurrentNotesMcp,
  isNotesMcpExplicitlyDisabled,
  mergeSessionNotesMcp,
  sideChatNotesClientMcp,
  stripNotesMcpInstructions,
};

type HostAgentsLookup = (hostId: string) => readonly AgentInfo[] | undefined;
let hostAgentsLookup: HostAgentsLookup | null = null;

/** Registered by store.ts at startup so notes.ts can check live agent MCP capabilities without a circular import. */
export function registerNotesHostAgentsLookup(fn: HostAgentsLookup) {
  hostAgentsLookup = fn;
}

export interface RemoteDesktopClient {
  key: string;
  hostId: string;
  clientId: string;
  name: string;
}

let ownClientId: string | null = null;
let remoteDesktops: RemoteDesktopClient[] = [];
const remoteDesktopLoads = new Map<string, Promise<void>>();

export function remoteDesktopKey(hostId: string, clientId: string): string {
  return `${hostId}|${clientId}`;
}

function splitDesktopKey(src: string): [string, string] {
  const i = src.indexOf('|');
  return [src.slice(0, i), src.slice(i + 1)];
}

export function isOwnDesktopClient(clientId: string | null | undefined): boolean {
  return !!clientId && !!ownClientId && clientId === ownClientId;
}

export function registerOwnClientId(clientId: string) {
  if (!clientId) return;
  if (ownClientId === clientId && !remoteDesktops.some((x) => x.clientId === clientId)) return;
  ownClientId = ownClientId ?? clientId;
  remoteDesktops = remoteDesktops.filter((x) => x.clientId !== clientId);
  emit();
}

export function refreshRemoteDesktopHost(hostId: string): Promise<void> {
  const running = remoteDesktopLoads.get(hostId);
  if (running) return running;
  const p = rpc<{ clientId: string; name: string }[]>(hostId, 'clients.list')
    .catch(() => [] as { clientId: string; name: string }[])
    .then((clients) => {
      const found = clients.filter((c) => c.clientId !== ownClientId);
      const keep = remoteDesktops.filter((r) => r.hostId !== hostId);
      const mine: RemoteDesktopClient[] = found.map((c) => ({
        key: remoteDesktopKey(hostId, c.clientId),
        hostId,
        clientId: c.clientId,
        name: c.name,
      }));
      remoteDesktops = [...keep, ...mine];
      emit();
    })
    .finally(() => remoteDesktopLoads.delete(hostId));
  remoteDesktopLoads.set(hostId, p);
  return p;
}

export function dropRemoteDesktopHost(hostId: string) {
  if (remoteDesktops.some((r) => r.hostId === hostId)) {
    remoteDesktops = remoteDesktops.filter((r) => r.hostId !== hostId);
    emit();
  }
}

/**
 * A remote desktop's host id as seen from this client: the desktop's `local` is the host we reach it through, any
 * other host X is the forwarded `<host id>~X` (shared with paired phones).
 */
export function mapHost(src: string, desktopHost: string, known: (id: string) => boolean): string | null {
  if (!src) return desktopHost;
  const [hostId] = splitDesktopKey(src);
  if (desktopHost === 'local') return hostId;
  const fwd = `${hostId}~${desktopHost}`;
  if (known(fwd)) return fwd;
  return hostId === 'local' && known(desktopHost) ? desktopHost : null;
}

/** Reverse of `mapHost`: this client's host id -> the id the remote desktop uses; null when unreachable. */
export function unmapHost(src: string, clientHost: string): string | null {
  if (!src) return clientHost;
  const [hostId] = splitDesktopKey(src);
  if (clientHost === hostId) return 'local';
  if (clientHost.startsWith(`${hostId}~`)) return clientHost.slice(hostId.length + 1);
  return hostId === 'local' ? clientHost : null;
}

export type NoteStatus = 'todo' | 'in_progress' | 'in_review' | 'done' | 'archived';
export type NotePriority = 'low' | 'medium' | 'high';
export type NotesWritePolicy = 'direct' | 'confirm' | 'readonly';
export type NoteDocKind = 'markdown' | 'notebook' | 'html';
export type ArtifactGroupBy = 'project' | 'date' | 'flat';
export type ArtifactWriteMode = 'direct' | 'followPolicy';

export interface VaultConfig {
  id: string;
  name: string;
  rootPath: string;
  isDefault: boolean;
  dailyFolder: string;
  dailyFormat: string;
  attachmentFolder: string;
  createdAt: number;
  isObsidian: boolean;
  available: boolean;
}

export interface NotesSettings {
  mcpEnabled: boolean;
  writePolicy: NotesWritePolicy;
  activeVaultId?: string;
  artifactEnabled?: boolean;
  artifactVaultId?: string;
  artifactFolder?: string;
  artifactGroupBy?: ArtifactGroupBy;
  artifactWriteMode?: ArtifactWriteMode;
  allowArtifactsInPlan?: boolean;
}

export interface NoteSessionLink {
  id: string;
  vaultId: string;
  relPath: string;
  hostId: string;
  sessionId: string;
  role: string;
  titleSnapshot: string;
  toolSnapshot: string;
  createdAt: number;
}

export interface OutlineHeading {
  level: number;
  text: string;
  line: number;
}

export interface OutlinkRef {
  raw: string;
  target: string;
  alias?: string;
  heading?: string;
  resolvedPath?: string;
  line: number;
}

export interface BacklinkHit {
  sourcePath: string;
  sourceTitle: string;
  line: number;
  snippet: string;
}

export interface NoteMeta {
  vaultId: string;
  path: string;
  folder: string;
  title: string;
  excerpt: string;
  status?: NoteStatus;
  priority?: NotePriority;
  project?: string;
  due?: string;
  pinned: boolean;
  tags: string[];
  checksDone: number;
  checksTotal: number;
  createdAt: number;
  updatedAt: number;
  sizeBytes: number;
  etag: string;
  sessions: NoteSessionLink[];
  inTrash: boolean;
  docKind?: NoteDocKind;
  cellCount?: number;
  kernelLang?: string;
  artifactType?: string;
}

export interface NoteDetail {
  meta: NoteMeta;
  raw: string;
  body: string;
  properties: Record<string, unknown>;
  outline: OutlineHeading[];
  outlinks: OutlinkRef[];
  backlinks: BacklinkHit[];
  unlinkedMentions?: BacklinkHit[];
  frontmatterLines: number;
}

export interface GraphNode {
  path: string;
  title: string;
  folder: string;
  tags: string[];
  status?: NoteStatus;
  linkCount: number;
  isFocus: boolean;
}

export interface GraphEdge {
  source: string;
  target: string;
}

export interface VaultGraph {
  nodes: GraphNode[];
  edges: GraphEdge[];
}

export interface FolderNode {
  path: string;
  name: string;
  noteCount: number;
  children: FolderNode[];
}

export interface TagCount {
  tag: string;
  count: number;
}

export interface ProjectCount {
  project: string;
  count: number;
}

export interface PendingWrite {
  pendingId: string;
  vaultId: string;
  op: string;
  relPath: string;
  proposedRaw?: string;
  baseEtag?: string;
  assetRelPath?: string;
  proposedAssetBase64?: string;
  baseAssetSha256?: string;
  summary: string;
  hostId: string;
  sessionId: string;
  linkRole?: string;
  docKind?: NoteDocKind;
  createdAt: number;
}

export interface SearchHit {
  meta: NoteMeta;
  score: number;
  snippet: string;
}

export interface NoteHistoryEntry {
  undoId: string;
  kind: string;
  actor: string;
  createdAt: number;
  preview: string;
  bytes: number;
}

export interface NotesListResult {
  vault: VaultConfig;
  notes: NoteMeta[];
  folders: FolderNode[];
  tags: TagCount[];
  projects: ProjectCount[];
  counts: { all: number; todos: number; pinned: number; inbox: number; trash: number };
}

export interface ClientMcpSpec {
  name: string;
  clientId: string;
  tools: unknown[];
  offline?: Record<string, string>;
  instructions?: string;
}

export interface NotesBootstrap {
  vaults: VaultConfig[];
  activeVaultId: string;
  settings: NotesSettings;
  pending: PendingWrite[];
  totalNotes: number;
  activeTodos: number;
  clientId: string;
  mcpSpec: ClientMcpSpec | null;
}

export interface NoteActivityEvent {
  id: string;
  seq: number;
  src: string;
  hostId: string;
  sessionId: string;
  action: 'created' | 'updated' | 'deleted' | 'pending_write';
  vaultId: string;
  path: string;
  title: string;
  summary: string;
  undoId?: string;
  pendingId?: string;
  ts: number;
  dismissed?: boolean;
}

export interface QuickCapturePrefill {
  title?: string;
  body?: string;
  project?: string;
  folder?: string;
  asTodo?: boolean;
  tags?: string[];
  linkHostId?: string;
  linkSessionId?: string;
}

interface NotesStoreState {
  localAvailable: boolean;
  activeSrc: string;
  bootstrap: NotesBootstrap | null;
  version: number;
  assetRev: number;
  activities: NoteActivityEvent[];
  quickCapture: QuickCapturePrefill | null;
  quickSwitcherOpen: boolean;
  focusRail: boolean;
}

let state: NotesStoreState = {
  localAvailable: false,
  activeSrc: '',
  bootstrap: null,
  version: 0,
  assetRev: 0,
  activities: [],
  quickCapture: null,
  quickSwitcherOpen: false,
  focusRail: lsGet<boolean>('notes-focus-rail', false),
};

const listeners = new Set<() => void>();
function emit() {
  for (const fn of listeners) fn();
}

function update(patch: Partial<NotesStoreState>) {
  state = { ...state, ...patch };
  emit();
}

export function useNotesState<T>(sel: (s: NotesStoreState) => T): T {
  return useSyncExternalStore(
    (cb) => {
      listeners.add(cb);
      return () => listeners.delete(cb);
    },
    () => sel(state),
  );
}

export function getNotesState(): NotesStoreState {
  return state;
}

export function listRemoteDesktopSources(): { key: string; name: string }[] {
  return remoteDesktops.map((r) => ({ key: r.key, name: r.name }));
}

/** Resolve the effective source: '' when local desktop engine is active, else first remote desktop source. */
export function effectiveNotesSrc(explicit?: string): string | null {
  if (explicit !== undefined) return explicit;
  if (state.localAvailable) return '';
  const remotes = listRemoteDesktopSources();
  if (state.activeSrc && remotes.some((r) => r.key === state.activeSrc)) {
    return state.activeSrc;
  }
  return remotes.length > 0 ? remotes[0].key : null;
}

export function notesCall<T = unknown>(cmd: string, args: Record<string, unknown> = {}, src?: string): Promise<T> {
  const target = src !== undefined ? src : effectiveNotesSrc();
  if (target === null) {
    return Promise.reject(new Error('Desktop Notes engine is offline'));
  }
  let p: Promise<T>;
  if (!target) {
    p = hubCall<T>(cmd, args);
  } else {
    const sep = target.indexOf('|');
    if (sep <= 0 || sep >= target.length - 1) {
      return Promise.reject(new Error(`Invalid remote Notes desktop source: ${target}`));
    }
    const hostId = target.slice(0, sep);
    const clientId = target.slice(sep + 1);
    p = rpc<T>(hostId, 'client.call', { clientId, cmd, args });
  }
  if (cmd === 'notes.resolvePending' && typeof args.pendingId === 'string' && args.pendingId) {
    const pid = args.pendingId;
    return p.then(
      (res) => {
        dismissNoteActivityByPendingId(pid, target);
        return res;
      },
      (err) => {
        if (rpcErrorDetail(err)?.key === 'notes.pendingNotFound') {
          dismissNoteActivityByPendingId(pid, target);
        }
        throw err;
      },
    );
  }
  return p;
}

let bootInflight: Promise<NotesBootstrap | null> | null = null;
let bootPendingRefresh = false;
let nextActivitySeq = 0;
let boardBridgeKey: string | null = null;
let boardBridgeHeartbeat: number | null = null;

function ensureBoardBridgeRegistered() {
  if (typeof window === 'undefined') return;
  if (!boardBridgeKey) {
    boardBridgeKey = `ui-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
    const key = boardBridgeKey;
    boardBridgeHeartbeat = window.setInterval(() => {
      void hubCall('notes.boardBridgeReady', { clientKey: key, ready: true }).catch(() => {});
    }, 30_000);
    window.addEventListener('beforeunload', () => {
      if (boardBridgeHeartbeat !== null) {
        window.clearInterval(boardBridgeHeartbeat);
        boardBridgeHeartbeat = null;
      }
      void hubCall('notes.boardBridgeReady', { clientKey: key, ready: false }).catch(() => {});
    });
  }
  void hubCall('notes.boardBridgeReady', { clientKey: boardBridgeKey, ready: true }).catch(() => {});
}

export async function refreshNotesBootstrap(src?: string): Promise<NotesBootstrap | null> {
  if (bootInflight && src === undefined) {
    bootPendingRefresh = true;
    return bootInflight;
  }
  const run = (async () => {
    // Try local desktop engine first unless an explicit remote source is requested
    if (src === undefined || src === '') {
      const localReqSeq = nextActivitySeq;
      try {
        const boot = await hubCall<NotesBootstrap>('notes.bootstrap', {});
        if (boot?.clientId) registerOwnClientId(boot.clientId);
        ensureBoardBridgeRegistered();
        const livePendingIds = new Set((boot?.pending ?? []).map((p) => p.pendingId));
        const activities = reconcilePendingNoteActivities(state.activities, '', livePendingIds, localReqSeq);
        update({ localAvailable: true, activeSrc: '', bootstrap: boot, activities, version: state.version + 1 });
        return boot;
      } catch {
        // Not available locally (e.g. mobile); fall through to remote desktop source
        if (src === '') {
          update({ localAvailable: false });
          return null;
        }
      }
    }
    const remotes = listRemoteDesktopSources();
    const activeValid = state.activeSrc && remotes.some((r) => r.key === state.activeSrc) ? state.activeSrc : '';
    const target = src || activeValid || remotes[0]?.key;
    if (!target) {
      update({ activeSrc: '', bootstrap: null, version: state.version + 1 });
      return null;
    }
    const remoteReqSeq = nextActivitySeq;
    try {
      const boot = await notesCall<NotesBootstrap>('notes.bootstrap', {}, target);
      const livePendingIds = new Set((boot?.pending ?? []).map((p) => p.pendingId));
      const activities = reconcilePendingNoteActivities(state.activities, target, livePendingIds, remoteReqSeq);
      update({ activeSrc: target, bootstrap: boot, activities, version: state.version + 1 });
      return boot;
    } catch {
      if (!state.localAvailable && state.activeSrc === target) {
        update({ activeSrc: '', bootstrap: null, version: state.version + 1 });
      }
      return null;
    }
  })();
  if (src === undefined) {
    bootInflight = run;
    run.finally(() => {
      if (bootInflight === run) bootInflight = null;
      if (bootPendingRefresh) {
        bootPendingRefresh = false;
        void refreshNotesBootstrap();
      }
    });
  }
  return run;
}

export function onNotesRemoteHostDisconnected(hostId: string) {
  if (state.localAvailable) return;
  if (state.activeSrc.startsWith(`${hostId}|`)) {
    update({ activeSrc: '', bootstrap: null, version: state.version + 1 });
    void refreshNotesBootstrap();
  }
}

export function setNotesSource(src: string) {
  update({ activeSrc: src });
  void refreshNotesBootstrap(src);
}

export function onNotesChanged(src: string, ev?: Record<string, unknown>) {
  if (ev?.kind === 'asset' && typeof ev.vaultId === 'string' && typeof ev.path === 'string' && ev.path) {
    invalidateNoteAsset(ev.vaultId, ev.path, src);
  }
  const cur = effectiveNotesSrc();
  if (cur === src || cur === null) {
    update({ version: state.version + 1 });
    void refreshNotesBootstrap(src || undefined);
  }
}

export function onNotesActivity(ev: Record<string, unknown>, src: string) {
  const seq = ++nextActivitySeq;
  const item: NoteActivityEvent = {
    id: `na-${Date.now()}-${seq}-${Math.random().toString(36).slice(2, 7)}`,
    seq,
    src,
    hostId: String(ev.hostId ?? ''),
    sessionId: String(ev.sessionId ?? ''),
    action: (ev.action as NoteActivityEvent['action']) ?? 'updated',
    vaultId: String(ev.vaultId ?? 'default'),
    path: String(ev.path ?? ''),
    title: String(ev.title ?? ''),
    summary: String(ev.summary ?? ''),
    undoId: typeof ev.undoId === 'string' ? ev.undoId : undefined,
    pendingId: typeof ev.pendingId === 'string' ? ev.pendingId : undefined,
    ts: typeof ev.ts === 'number' ? ev.ts : Date.now(),
  };
  const next = upsertNoteActivity(state.activities, item, 60);
  update({ activities: next, version: state.version + 1 });
}

export function dismissNoteActivity(id: string) {
  update({ activities: state.activities.map((a) => (a.id === id ? { ...a, dismissed: true } : a)) });
}

export function dismissNoteActivityByPendingId(pendingId: string, src?: string) {
  const matches = (a: NoteActivityEvent) =>
    a.pendingId === pendingId && (src === undefined || a.src === src);
  if (!pendingId || !state.activities.some((a) => !a.dismissed && matches(a))) return;
  update({
    activities: state.activities.map((a) => (matches(a) ? { ...a, dismissed: true } : a)),
  });
}

export function openQuickCapture(prefill: QuickCapturePrefill = {}) {
  update({ quickCapture: prefill });
}

export function closeQuickCapture() {
  update({ quickCapture: null });
}

export function openQuickSwitcher() {
  update({ quickSwitcherOpen: true });
}

export function closeQuickSwitcher() {
  update({ quickSwitcherOpen: false });
}

export function setNotesFocusRail(next: boolean) {
  lsSet('notes-focus-rail', next);
  update({ focusRail: next });
}

export function toggleNotesFocusRail() {
  setNotesFocusRail(!state.focusRail);
}

/** Return `yi_notes` ClientMcp spec if the notes engine is available and MCP is enabled. */
export function getNotesClientMcpSpec(): ClientMcpSpec | null {
  return state.bootstrap?.mcpSpec ?? null;
}

/** True when Notes bootstrap has loaded and `settings.mcpEnabled` is explicitly disabled (`false`). */
export function isNotesMcpDisabled(): boolean {
  return isNotesMcpExplicitlyDisabled(state.bootstrap?.settings);
}

/** Return `[yi_notes]` ClientMcp payload (instructions stripped) for creating a side chat / review / copilot,
 *  or `undefined` when Notes MCP is disabled/offline or the target agent lacks MCP support. */
export function getSideChatNotesClientMcp(
  hostId: string,
  agentId: string,
  supportsMcp?: boolean,
): SessionClientMcp[] | undefined {
  const spec = getNotesClientMcpSpec();
  if (!spec) return undefined;
  const canMcp = supportsMcp ?? agentCaps(agentId, hostAgentsLookup?.(hostId)).mcp;
  return sideChatNotesClientMcp(spec, canMcp);
}

const syncedNotesMcp = new Map<string, string>();

/**
 * Silently backfill or refresh `yi_notes` ClientMcp on an existing structured chat session (via `session.setClientMcp`).
 * Deduplicated per `(hostId, sessionId, specSignature)` so opening or streaming a session never spams RPCs,
 * without caching ineligible states (such as terminal mode or passive Bot views).
 */
export async function ensureSessionNotesMcp(
  hostId: string,
  info: (Pick<SessionInfo, 'id' | 'mode' | 'tool' | 'bot' | 'clientMcp'> &
    Partial<Pick<SessionInfo, 'agent' | 'acpAgentId' | 'sideChat' | 'review' | 'collab'>>) |
    null |
    undefined,
  opts?: { onCite?: boolean; supportsMcp?: boolean },
): Promise<boolean> {
  if (!hostId || !info?.id) return false;
  const spec = getNotesClientMcpSpec();
  if (!spec) return false;
  const supportsMcp = opts?.supportsMcp ?? agentCaps(info, hostAgentsLookup?.(hostId)).mcp;
  const key = `${hostId}|${info.id}`;
  const sig = `${spec.clientId}|${extractMcpToolNames(spec.tools).join(',')}`;
  if (hasCurrentNotesMcp(info, spec)) {
    syncedNotesMcp.set(key, sig);
    return false;
  }
  const next = mergeSessionNotesMcp(info, spec, { ...opts, supportsMcp });
  if (!next) {
    return false;
  }
  if (!opts?.onCite && syncedNotesMcp.get(key) === sig) return false;
  syncedNotesMcp.set(key, sig);
  try {
    await rpc(hostId, 'session.setClientMcp', { sessionId: info.id, clientMcp: next });
    return true;
  } catch {
    if (opts?.onCite) syncedNotesMcp.delete(key);
    return false;
  }
}

/** Desktop-only native OS folder picker for mounting local / Obsidian vaults. */
export async function pickLocalFolder(): Promise<string | null> {
  if (!('__TAURI_INTERNALS__' in window)) return null;
  try {
    const { invoke } = await import('@tauri-apps/api/core');
    const path = await invoke<string | null>('pick_folder');
    return path || null;
  } catch {
    return null;
  }
}

/** Cache of vault image assets (`src::vaultId::notePath::relPath` -> dataUrl). */
const assetCache = new Map<string, string>();
let assetRev = 0;

export function isExcalidrawAsset(src: string): boolean {
  const clean = src.split(/[?#]/)[0].trim().toLowerCase();
  return clean.endsWith('.excalidraw.png');
}

export function getNoteAssetRev(): number {
  return assetRev;
}

export function invalidateNoteAsset(vaultId: string, relPath: string, src?: string) {
  const effSrc = effectiveNotesSrc(src) ?? '';
  const norm = relPath.replace(/\\/g, '/').trim();
  const base = norm.split('/').pop() ?? norm;
  const prefix = `${effSrc}::${vaultId}::`;
  for (const key of Array.from(assetCache.keys())) {
    if (!key.startsWith(prefix)) continue;
    const keyRel = key.slice(key.lastIndexOf('::') + 2).replace(/\\/g, '/').trim();
    if (keyRel === norm || keyRel.endsWith(`/${base}`) || keyRel === base) {
      assetCache.delete(key);
    }
  }
  assetRev += 1;
  update({ version: state.version + 1, assetRev });
}

export async function loadNoteAssetUrl(
  vaultId: string,
  relPath: string,
  notePath?: string,
  src?: string,
): Promise<string | null> {
  const effSrc = effectiveNotesSrc(src) ?? '';
  const key = `${effSrc}::${vaultId}::${notePath ?? ''}::${relPath}`;
  const hit = assetCache.get(key);
  if (hit) return hit;
  try {
    const res = await notesCall<{ dataUrl: string }>('notes.asset', { vaultId, relPath, notePath }, src);
    if (res?.dataUrl) {
      if (assetCache.size > 120) {
        const first = assetCache.keys().next().value;
        if (first) assetCache.delete(first);
      }
      assetCache.set(key, res.dataUrl);
      return res.dataUrl;
    }
  } catch {
    // Missing or unsupported image
  }
  return null;
}

/** Always fetch fresh raw binary Blob of a vault asset (used to restore embedded `.excalidraw.png` scenes). */
export async function loadNoteAssetBlob(
  vaultId: string,
  relPath: string,
  notePath?: string,
  src?: string,
): Promise<Blob | null> {
  try {
    const res = await notesCall<{ mimeType: string; dataBase64: string }>(
      'notes.asset',
      { vaultId, relPath, notePath },
      src,
    );
    if (!res?.dataBase64) return null;
    const bin = atob(res.dataBase64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return new Blob([bytes], { type: res.mimeType || 'image/png' });
  } catch {
    return null;
  }
}
