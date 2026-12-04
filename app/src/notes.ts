// Unified Notes frontend store & source-aware RPC client.
// On desktop / yi-web, `notes.*` runs locally in the ClientHub extension (`crates/notes`, src === '').
// On phones / remote browsers, commands transparently route to a connected desktop via `client.call`
// (reusing the same desktop source discovery as `bots.ts`).

import { useSyncExternalStore } from 'react';
import { hubCall, rpc } from './transport';
import { botsState, registerOwnClientId } from './bots';

export type NoteStatus = 'todo' | 'in_progress' | 'in_review' | 'done' | 'archived';
export type NotePriority = 'low' | 'medium' | 'high';
export type NotesWritePolicy = 'direct' | 'confirm' | 'readonly';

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
}

export interface NoteDetail {
  meta: NoteMeta;
  raw: string;
  body: string;
  properties: Record<string, unknown>;
  outline: OutlineHeading[];
  outlinks: OutlinkRef[];
  backlinks: BacklinkHit[];
  frontmatterLines: number;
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
  summary: string;
  hostId: string;
  sessionId: string;
  createdAt: number;
}

export interface SearchHit {
  meta: NoteMeta;
  score: number;
  snippet: string;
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
  activities: NoteActivityEvent[];
  quickCapture: QuickCapturePrefill | null;
  quickSwitcherOpen: boolean;
}

let state: NotesStoreState = {
  localAvailable: false,
  activeSrc: '',
  bootstrap: null,
  version: 0,
  activities: [],
  quickCapture: null,
  quickSwitcherOpen: false,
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
  return botsState().remotes.map((r) => ({ key: r.key, name: r.name }));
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
  if (!target) {
    return hubCall<T>(cmd, args);
  }
  const sep = target.indexOf('|');
  if (sep <= 0 || sep >= target.length - 1) {
    return Promise.reject(new Error(`Invalid remote Notes desktop source: ${target}`));
  }
  const hostId = target.slice(0, sep);
  const clientId = target.slice(sep + 1);
  return rpc<T>(hostId, 'client.call', { clientId, cmd, args });
}

let bootInflight: Promise<NotesBootstrap | null> | null = null;

export async function refreshNotesBootstrap(src?: string): Promise<NotesBootstrap | null> {
  if (bootInflight && src === undefined) return bootInflight;
  const run = (async () => {
    // Try local desktop engine first unless an explicit remote source is requested
    if (src === undefined || src === '') {
      try {
        const boot = await hubCall<NotesBootstrap>('notes.bootstrap', {});
        if (boot?.clientId) registerOwnClientId(boot.clientId);
        update({ localAvailable: true, activeSrc: '', bootstrap: boot, version: state.version + 1 });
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
    try {
      const boot = await notesCall<NotesBootstrap>('notes.bootstrap', {}, target);
      update({ activeSrc: target, bootstrap: boot, version: state.version + 1 });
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

export function onNotesChanged(src: string) {
  const cur = effectiveNotesSrc();
  if (cur === src || cur === null) {
    update({ version: state.version + 1 });
    void refreshNotesBootstrap(src || undefined);
  }
}

export function onNotesActivity(ev: Record<string, unknown>, src: string) {
  const item: NoteActivityEvent = {
    id: `na-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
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
  const next = [item, ...state.activities].slice(0, 60);
  update({ activities: next, version: state.version + 1 });
}

export function dismissNoteActivity(id: string) {
  update({ activities: state.activities.map((a) => (a.id === id ? { ...a, dismissed: true } : a)) });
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

/** Return `yi_notes` ClientMcp spec if the notes engine is available and MCP is enabled. */
export function getNotesClientMcpSpec(): ClientMcpSpec | null {
  return state.bootstrap?.mcpSpec ?? null;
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
  update({ version: state.version + 1 });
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
