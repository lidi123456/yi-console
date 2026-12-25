/** Minimum `.session-split` width (px) to render main chat and FilePanel side by side on desktop. */
export const NARROW_SPLIT_OVERLAY_PX = 720;

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
  readonly length?: number;
  key?(index: number): string | null;
}

export interface SavedFilePanelTabs {
  tabs: string[];
  current: string | null;
}

export interface FilePanelTabsKeyOptions {
  standalone?: boolean;
  baseCwd?: string;
  hostId?: string;
  sessionId?: string;
}

/** Normalize a workspace directory path for deterministic FilePanel storage keys (matches `filepanel/utils.ts` `norm`). */
export function normFilePanelDir(dir: string): string {
  const s = dir.replace(/\\/g, '/').replace(/\/+$/, '');
  return /^[a-z]:/i.test(s) ? s.toLowerCase() : s;
}

export function filePanelOpenKey(sessionKey: string): string {
  return `file-panel-${sessionKey}`;
}

export function filePanelFullKey(sessionKey: string): string {
  return `file-panel-full-${sessionKey}`;
}

export function filePanelCwdKey(sessionKey: string): string {
  return `file-panel-cwd-${sessionKey}`;
}

export function filePanelTreeOpenKey(sessionKey: string): string {
  return `wp-tree-${sessionKey}`;
}

export function filePanelViewKey(sessionKey: string): string {
  return `wp-view-${sessionKey}`;
}

/** Per-session + per-directory key for FilePanel open tabs (and in-memory untitled drafts). */
export function filePanelTabsKey(sessionKey: string, cwd: string): string {
  return `wp-open-${sessionKey}::${normFilePanelDir(cwd)}`;
}

/** Legacy standalone `Files` session tabs key (already per-session; read-only fallback during migration). */
export function legacyStandaloneFilePanelTabsKey(hostId: string, sessionId: string): string {
  return `wp-open-s-${hostId}/${sessionId}`;
}

/** Per-session + per-directory key for FilePanel expanded folder paths. */
export function filePanelExpandedKey(sessionKey: string, cwd: string): string {
  return `wp-exp-${sessionKey}::${normFilePanelDir(cwd)}`;
}

/** Per-session + per-directory + per-scope key for Combined Diff "Viewed" state. */
export function filePanelViewedKey(sessionKey: string, cwd: string, scopeTag: string): string {
  return `wt-viewed-${sessionKey}::${normFilePanelDir(cwd)}::${scopeTag}`;
}

function defaultStorage(): StorageLike | null {
  try {
    return typeof localStorage !== 'undefined' ? localStorage : null;
  } catch {
    return null;
  }
}

function shouldUseLegacyStandaloneTabsKey(cwd: string, opts?: FilePanelTabsKeyOptions): boolean {
  return (
    !!opts?.standalone &&
    !!opts.hostId &&
    !!opts.sessionId &&
    (!opts.baseCwd || normFilePanelDir(cwd) === normFilePanelDir(opts.baseCwd))
  );
}

function parseSavedTabs(raw: string | null): SavedFilePanelTabs | null {
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object' || !Array.isArray(parsed.tabs)) return null;
    const tabs = parsed.tabs.filter((x: unknown): x is string => typeof x === 'string');
    const current = typeof parsed.current === 'string' ? parsed.current : null;
    return { tabs, current };
  } catch {
    return null;
  }
}

/**
 * Read a session's persisted FilePanel open tabs for `cwd`.
 * Regular sessions never fall back to legacy shared `wp-open-<host>/<cwd>` keys so cross-session tabs cannot leak.
 * Standalone `Files` sessions transparently read their legacy per-session `wp-open-s-<host>/<session>` key when on baseCwd.
 */
export function readFilePanelTabs(
  sessionKey: string,
  cwd: string,
  opts?: FilePanelTabsKeyOptions,
  storage: StorageLike | null = defaultStorage(),
): SavedFilePanelTabs | null {
  if (!storage) return null;
  try {
    const primary = parseSavedTabs(storage.getItem(filePanelTabsKey(sessionKey, cwd)));
    if (primary) return primary;
    if (shouldUseLegacyStandaloneTabsKey(cwd, opts)) {
      return parseSavedTabs(storage.getItem(legacyStandaloneFilePanelTabsKey(opts!.hostId!, opts!.sessionId!)));
    }
    return null;
  } catch {
    return null;
  }
}

/** Persist a session's FilePanel open tabs for `cwd`, removing the key when empty to avoid localStorage bloat. */
export function writeFilePanelTabs(
  sessionKey: string,
  cwd: string,
  tabs: readonly string[],
  current: string | null,
  opts?: FilePanelTabsKeyOptions,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) return;
  try {
    const k = filePanelTabsKey(sessionKey, cwd);
    if (tabs.length === 0) storage.removeItem(k);
    else storage.setItem(k, JSON.stringify({ tabs: [...tabs], current }));
    if (shouldUseLegacyStandaloneTabsKey(cwd, opts)) {
      storage.removeItem(legacyStandaloneFilePanelTabsKey(opts!.hostId!, opts!.sessionId!));
    }
  } catch {
    /* ignore storage failures */
  }
}

/** Read a session's persisted FilePanel expanded folder paths for `cwd` (never falls back to legacy shared `wp-exp-<host>/<cwd>`). */
export function readFilePanelExpanded(
  sessionKey: string,
  cwd: string,
  storage: StorageLike | null = defaultStorage(),
): string[] {
  if (!storage) return [];
  try {
    const raw = storage.getItem(filePanelExpandedKey(sessionKey, cwd));
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((x: unknown): x is string => typeof x === 'string') : [];
  } catch {
    return [];
  }
}

/** Persist a session's FilePanel expanded folder paths for `cwd`, removing the key when empty. */
export function writeFilePanelExpanded(
  sessionKey: string,
  cwd: string,
  dirs: readonly string[],
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) return;
  try {
    const k = filePanelExpandedKey(sessionKey, cwd);
    if (dirs.length === 0) storage.removeItem(k);
    else storage.setItem(k, JSON.stringify([...dirs]));
  } catch {
    /* ignore storage failures */
  }
}

/** Read a session's persisted Combined Diff "Viewed" fingerprint map for `(cwd, scopeTag)`. */
export function readFilePanelViewed(
  sessionKey: string,
  cwd: string,
  scopeTag: string,
  storage: StorageLike | null = defaultStorage(),
): Record<string, string> {
  if (!storage) return {};
  try {
    const raw = storage.getItem(filePanelViewedKey(sessionKey, cwd, scopeTag));
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {};
    const out: Record<string, string> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (typeof v === 'string') out[k] = v;
    }
    return out;
  } catch {
    return {};
  }
}

/** Persist a session's Combined Diff "Viewed" fingerprint map, removing the key when empty. */
export function writeFilePanelViewed(
  sessionKey: string,
  cwd: string,
  scopeTag: string,
  viewed: Record<string, string>,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) return;
  try {
    const k = filePanelViewedKey(sessionKey, cwd, scopeTag);
    if (Object.keys(viewed).length === 0) storage.removeItem(k);
    else storage.setItem(k, JSON.stringify(viewed));
  } catch {
    /* ignore storage failures */
  }
}

function removeKeysByPrefixes(storage: StorageLike, prefixes: readonly string[]): void {
  if (typeof storage.length !== 'number' || typeof storage.key !== 'function') return;
  const toRemove: string[] = [];
  for (let i = 0; i < storage.length; i++) {
    const k = storage.key(i);
    if (k && prefixes.some((p) => k.startsWith(p))) toRemove.push(k);
  }
  for (const k of toRemove) storage.removeItem(k);
}

/** Clear all persisted per-session FilePanel keys when a session is deleted. */
export function clearFilePanelSessionStorage(
  hostId: string,
  sessionId: string,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) return;
  const sessionKey = `${hostId}::${sessionId}`;
  try {
    const exactKeys = [
      filePanelOpenKey(sessionKey),
      filePanelFullKey(sessionKey),
      filePanelCwdKey(sessionKey),
      filePanelTreeOpenKey(sessionKey),
      filePanelViewKey(sessionKey),
      `wp-web-prof-${sessionKey}`,
      legacyStandaloneFilePanelTabsKey(hostId, sessionId),
    ];
    for (const k of exactKeys) storage.removeItem(k);
    removeKeysByPrefixes(storage, [
      `wp-open-${sessionKey}::`,
      `wp-exp-${sessionKey}::`,
      `wt-viewed-${sessionKey}::`,
    ]);
  } catch {
    /* ignore storage failures */
  }
}

function hostSessionExactPrefixes(hostId: string): string[] {
  return [
    `file-panel-${hostId}::`,
    `file-panel-full-${hostId}::`,
    `file-panel-cwd-${hostId}::`,
    `wp-tree-${hostId}::`,
    `wp-view-${hostId}::`,
    `wp-web-prof-${hostId}::`,
  ];
}

function hostSessionScopedPrefixes(hostId: string): string[] {
  return [
    `wp-open-${hostId}::`,
    `wp-exp-${hostId}::`,
    `wt-viewed-${hostId}::`,
  ];
}

/** Reconcile one host's persisted per-session FilePanel keys against its full `session.list`, removing keys for deleted sessions. */
export function pruneFilePanelHostStorage(
  hostId: string,
  liveSessionIds: Iterable<string>,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage || typeof storage.length !== 'number' || typeof storage.key !== 'function') return;
  try {
    const live = new Set(liveSessionIds);
    const exactPrefixes = hostSessionExactPrefixes(hostId);
    const scopedPrefixes = hostSessionScopedPrefixes(hostId);
    const legacyStandalonePrefix = `wp-open-s-${hostId}/`;
    const toRemove: string[] = [];
    for (let i = 0; i < storage.length; i++) {
      const k = storage.key(i);
      if (!k) continue;
      let sid: string | null = null;
      for (const p of exactPrefixes) {
        if (k.startsWith(p)) {
          sid = k.slice(p.length);
          break;
        }
      }
      if (sid === null) {
        for (const p of scopedPrefixes) {
          if (k.startsWith(p)) {
            const rest = k.slice(p.length);
            const sep = rest.indexOf('::');
            if (sep > 0) sid = rest.slice(0, sep);
            break;
          }
        }
      }
      if (sid === null && k.startsWith(legacyStandalonePrefix)) {
        sid = k.slice(legacyStandalonePrefix.length);
      }
      if (sid !== null && !live.has(sid)) {
        toRemove.push(k);
      }
    }
    for (const k of toRemove) storage.removeItem(k);
  } catch {
    /* ignore storage failures */
  }
}

/** Clear all persisted per-session and legacy FilePanel keys belonging to a removed host. */
export function clearFilePanelHostStorage(
  hostId: string,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) return;
  try {
    removeKeysByPrefixes(storage, [
      ...hostSessionExactPrefixes(hostId),
      ...hostSessionScopedPrefixes(hostId),
      `wp-open-s-${hostId}/`,
      `wp-open-${hostId}/`,
      `wp-exp-${hostId}/`,
    ]);
  } catch {
    /* ignore storage failures */
  }
}

/** Read a session's explicit user-chosen FilePanel maximize state. */
export function readFilePanelFull(sessionKey: string, storage: StorageLike | null = defaultStorage()): boolean {
  if (!storage) return false;
  try {
    const raw = storage.getItem(filePanelFullKey(sessionKey));
    return raw ? JSON.parse(raw) === true : false;
  } catch {
    return false;
  }
}

/** Persist a session's explicit FilePanel maximize state (clears storage key when false). */
export function writeFilePanelFull(sessionKey: string, full: boolean, storage: StorageLike | null = defaultStorage()): void {
  if (!storage) return;
  try {
    const k = filePanelFullKey(sessionKey);
    if (full) storage.setItem(k, 'true');
    else storage.removeItem(k);
  } catch {
    /* ignore storage failures */
  }
}

/** Compute effective FilePanel maximize state when mounting or switching to a session. */
export function resolveInitialPanelFull(opts: {
  open: boolean;
  savedFull: boolean;
  standalone: boolean;
  narrowOverlay: boolean;
}): boolean {
  return !opts.standalone && opts.open && (opts.savedFull || opts.narrowOverlay);
}

/** Compute effective FilePanel maximize state when opening or focusing the panel (e.g. file link, View Changes, Cmd+P). */
export function resolvePanelFullOnOpen(opts: {
  wasFull: boolean;
  savedFull: boolean;
  standalone: boolean;
  narrowOverlay: boolean;
}): boolean {
  return !opts.standalone && (opts.wasFull || opts.savedFull || opts.narrowOverlay);
}
