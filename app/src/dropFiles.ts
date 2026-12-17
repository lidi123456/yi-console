/** Dragging a file or tab from the file panel to the composer: the payload is `@relative-path ` */
export const DRAG_REF = 'application/x-yi-console-ref';

export interface DroppedLocalEntry {
  path: string;
  isDir: boolean;
}

export interface ExtractedDropEntry {
  file: File;
  isDirHint: boolean;
}

export interface ComposerDropPlan {
  localPaths: (string | undefined)[];
  dirHints: boolean[];
  shouldOpenInPanel: boolean;
}

export type ChatDropItem =
  | { kind: 'open-local'; path: string }
  | { kind: 'error-dir'; name: string }
  | { kind: 'upload-and-open'; file: File };

/** True on mobile OS webviews (Android / iOS); narrow desktop windows still return false */
export function isMobilePlatform(): boolean {
  return typeof navigator !== 'undefined' && /Android|iPhone|iPad|iPod/i.test(navigator.userAgent);
}

export function isMacPlatform(): boolean {
  return typeof navigator !== 'undefined' && /Macintosh|Mac OS X/i.test(navigator.userAgent);
}

/**
 * True when the desktop shell should use the native Tauri `pick_files` dialog for local hosts
 * instead of `<input type="file">` (macOS / Linux webviews cannot resolve `<input type="file">`
 * selections back to original local disk paths like Windows WebView2 `AdditionalObjects` does).
 */
export function shouldUseNativeFilePicker(isLocalHost: boolean): boolean {
  if (!isLocalHost || typeof window === 'undefined') return false;
  if (!('__TAURI_INTERNALS__' in window) || isMobilePlatform()) return false;
  return !getWebView2Bridge();
}

const IMAGE_EXT_MIME: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
};

/** Return the inline multimodal image MIME type for a file path, or null for non-image files. */
export function imageMimeForPath(path: string): string | null {
  const name = baseName(path);
  const dot = name.lastIndexOf('.');
  if (dot <= 0) return null;
  return IMAGE_EXT_MIME[name.slice(dot + 1).toLowerCase()] ?? null;
}

/**
 * Heuristic for macOS WKWebView when Finder copies files and WebKit omits `'Files'` from
 * `clipboardData.types`, leaving only bare newline-separated filename(s) in `text/plain`.
 * Returns false for URLs, paths with separators, or ordinary prose so normal text paste has zero delay.
 */
export function looksLikeFinderFilenamePaste(plain: string): boolean {
  const trimmed = plain.trim();
  if (!trimmed || trimmed.length > 4096) return false;
  const lines = trimmed.split(/\r?\n/).filter(Boolean);
  if (lines.length === 0 || lines.length > 20) return false;
  return lines.every((line) => {
    const l = line.trim();
    if (!l || l.length > 255) return false;
    if (/^https?:\/\//i.test(l) || /[\\/\t]/.test(l)) return false;
    return /\.[A-Za-z0-9]{1,12}$/.test(l);
  });
}

/** Match newline-separated bare filenames from `text/plain` against OS clipboard entries (NFC-normalized). */
export function matchClipboardEntriesToPlainNames(
  plain: string,
  entries: readonly DroppedLocalEntry[],
): DroppedLocalEntry[] | null {
  const lines = plain
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
  if (!lines.length || entries.length !== lines.length) return null;
  const matched = matchDroppedEntriesByName(
    lines.map((name) => ({ name })),
    entries,
  );
  if (!matched || matched.some((m) => !m)) return null;
  return matched as DroppedLocalEntry[];
}

/** Read OS clipboard file/folder entries via Tauri (`clipboard_entries`). Returns `[]` on web/mobile/error. */
export async function readClipboardEntries(): Promise<DroppedLocalEntry[]> {
  if (typeof window === 'undefined' || !('__TAURI_INTERNALS__' in window) || isMobilePlatform()) {
    return [];
  }
  try {
    const { invoke } = await import('@tauri-apps/api/core');
    const entries = await invoke<DroppedLocalEntry[]>('clipboard_entries');
    return Array.isArray(entries) ? entries.filter((e) => Boolean(e?.path)) : [];
  } catch {
    return [];
  }
}

/** Open the native multi-file picker on desktop via Tauri (`pick_files`). Returns `[]` on cancel/error. */
export async function pickNativeLocalFiles(imageOnly = false): Promise<string[]> {
  if (typeof window === 'undefined' || !('__TAURI_INTERNALS__' in window) || isMobilePlatform()) {
    return [];
  }
  try {
    const { invoke } = await import('@tauri-apps/api/core');
    const paths = await invoke<string[]>('pick_files', { imageOnly });
    return Array.isArray(paths) ? paths.filter(Boolean) : [];
  } catch {
    return [];
  }
}

/** True when this desktop shell can resolve dropped OS files directly to local disk paths (Windows WebView2 or macOS Tauri) */
export function supportsLocalDropPaths(): boolean {
  if (typeof window === 'undefined' || !('__TAURI_INTERNALS__' in window) || isMobilePlatform()) {
    return false;
  }
  return Boolean(getWebView2Bridge()) || isMacPlatform();
}

const baseName = (p: string) => p.split(/[\\/]/).filter(Boolean).pop() ?? p;

/** True when a drag carries OS/external files and is NOT an internal file-panel reference drag */
export function hasExternalFiles(dt: Pick<DataTransfer, 'types'> | null | undefined): boolean {
  if (!dt?.types) return false;
  const types = Array.from(dt.types);
  return types.includes('Files') && !types.includes(DRAG_REF);
}

/** Synchronously snapshot dropped File objects and directory hints before the browser clears DataTransfer */
export function extractDroppedEntries(dt: DataTransfer | null | undefined): ExtractedDropEntry[] {
  if (!dt) return [];
  const out: ExtractedDropEntry[] = [];
  if (dt.items && dt.items.length > 0) {
    for (const item of Array.from(dt.items)) {
      if (item.kind !== 'file') continue;
      const entry = (item as DataTransferItem & { webkitGetAsEntry?: () => { isDirectory?: boolean } | null }).webkitGetAsEntry?.();
      const file = item.getAsFile();
      if (file) out.push({ file, isDirHint: Boolean(entry?.isDirectory) });
    }
  }
  if (out.length > 0) return out;
  return Array.from(dt.files ?? []).map((file) => ({ file, isDirHint: false }));
}

/** Whether a saved tab path points to another session's temporary upload directory */
export function isOtherSessionUpload(path: string, sessionId: string): boolean {
  const m = /[\\/]uploads[\\/]([^\\/]+)[\\/]files[\\/]/i.exec(path);
  return !!m && m[1] !== sessionId;
}

/**
 * Match OS drag-pasteboard entries (macOS) against dropped File objects by basename.
 * Requires an exact 1-to-1 count and name match so stale pasteboard entries never mis-bind.
 */
export function matchDroppedEntriesByName<T extends { name: string }>(
  files: readonly T[],
  entries: readonly DroppedLocalEntry[],
): (DroppedLocalEntry | null)[] | null {
  if (!files.length || entries.length !== files.length) return null;
  const used = new Array<boolean>(entries.length).fill(false);
  const out: DroppedLocalEntry[] = [];
  for (const f of files) {
    const targetName = f.name.normalize('NFC');
    let idx = -1;
    for (let j = 0; j < entries.length; j++) {
      if (!used[j] && entries[j]?.path && baseName(entries[j].path).normalize('NFC') === targetName) {
        idx = j;
        break;
      }
    }
    if (idx < 0) return null;
    used[idx] = true;
    out.push(entries[idx]);
  }
  return out;
}

/**
 * Classify Composer drops:
 * - In chat mode (`inlineImages: true`, default), images stay inline multimodal attachments.
 * - On a local host with resolved disk paths, non-image files and local directories (and images when
 *   `inlineImages: false`, e.g. terminal mode) use their original disk path directly without copying.
 * - `dirHints[i]` stays true for directories so callers avoid opening external folders in FilePanel
 *   and still reject unresolved/remote folders.
 */
export function planComposerDrop<T extends { name: string; type: string }>(
  files: readonly T[],
  opts: {
    isLocalHost: boolean;
    resolved: (DroppedLocalEntry | null)[] | null;
    dirHints?: readonly boolean[];
    imageTypes: readonly string[];
    openInPanel: boolean;
    inlineImages?: boolean;
  },
): ComposerDropPlan {
  const inlineImages = opts.inlineImages ?? true;
  const localPaths: (string | undefined)[] = [];
  const dirHints: boolean[] = [];
  for (let i = 0; i < files.length; i++) {
    const f = files[i];
    const isImage = opts.imageTypes.includes(f.type);
    const entry = opts.isLocalHost ? opts.resolved?.[i] ?? null : null;
    const isDir = entry ? entry.isDir : Boolean(opts.dirHints?.[i]);
    dirHints.push(isDir);
    if (!(inlineImages && isImage) && entry?.path) {
      localPaths.push(entry.path);
    } else {
      localPaths.push(undefined);
    }
  }
  return {
    localPaths,
    dirHints,
    shouldOpenInPanel: opts.openInPanel,
  };
}

/** Classify Chat-area drops: all files (including images) and local directories open in FilePanel without modifying Composer */
export function planChatDrop<T extends { name: string; type: string }>(
  files: readonly T[],
  opts: {
    isLocalHost: boolean;
    resolved: (DroppedLocalEntry | null)[] | null;
    dirHints?: readonly boolean[];
  },
): ChatDropItem[] {
  const out: ChatDropItem[] = [];
  for (let i = 0; i < files.length; i++) {
    const f = files[i];
    const entry = opts.isLocalHost ? opts.resolved?.[i] ?? null : null;
    if (entry?.path) {
      out.push({ kind: 'open-local', path: entry.path });
    } else if (opts.dirHints?.[i]) {
      out.push({ kind: 'error-dir', name: f.name });
    } else {
      out.push({ kind: 'upload-and-open', file: f as unknown as File });
    }
  }
  return out;
}

interface DropPathsPayload {
  id: string;
  entries: (DroppedLocalEntry | null)[];
}

interface WebView2Bridge {
  postMessageWithAdditionalObjects?: (msg: string, objs: File[]) => void;
}

function getWebView2Bridge(): WebView2Bridge | null {
  if (typeof window === 'undefined') return null;
  const webview = (window as unknown as { chrome?: { webview?: WebView2Bridge } }).chrome?.webview;
  return typeof webview?.postMessageWithAdditionalObjects === 'function' ? webview : null;
}

const pendingDrops = new Map<string, (entries: (DroppedLocalEntry | null)[] | null) => void>();
let dropListenerPromise: Promise<void> | null = null;
let dropListenerReady = false;
let dropSeq = 0;

async function ensureDropListener(): Promise<void> {
  if (dropListenerReady) return;
  if (!dropListenerPromise) {
    dropListenerPromise = import('@tauri-apps/api/event')
      .then(({ listen }) =>
        listen<DropPathsPayload>('drop-paths', (ev) => {
          const resolve = pendingDrops.get(ev.payload?.id);
          if (!resolve) return;
          pendingDrops.delete(ev.payload.id);
          resolve(Array.isArray(ev.payload.entries) ? ev.payload.entries : null);
        }),
      )
      .then(() => {
        dropListenerReady = true;
      })
      .catch((err) => {
        dropListenerPromise = null;
        dropListenerReady = false;
        throw err;
      });
  }
  return dropListenerPromise;
}

/** Register the Windows WebView2 `"drop-paths"` listener at startup so drops post synchronously */
export function prewarmDropListener(): void {
  if (typeof window === 'undefined') return;
  if (!('__TAURI_INTERNALS__' in window) || isMobilePlatform()) return;
  if (!getWebView2Bridge()) return;
  void ensureDropListener().catch(() => {});
}

type WebView2BatchResult =
  | { kind: 'ok'; entries: (DroppedLocalEntry | null)[] }
  | { kind: 'threw' }
  | { kind: 'timeout' };

function postWebView2Batch(
  webview: WebView2Bridge,
  files: File[],
  timeoutMs: number,
): Promise<WebView2BatchResult> {
  const id = `drop-${++dropSeq}`;
  return new Promise<WebView2BatchResult>((resolve) => {
    const timer = setTimeout(() => {
      if (!pendingDrops.has(id)) return;
      pendingDrops.delete(id);
      resolve({ kind: 'timeout' });
    }, timeoutMs);

    pendingDrops.set(id, (entries) => {
      clearTimeout(timer);
      if (entries && entries.length === files.length) {
        resolve({ kind: 'ok', entries });
      } else {
        resolve({ kind: 'timeout' });
      }
    });

    try {
      // Must send a JSON string (not a plain JS object): wry's earlier WebMessageReceived handler calls
      // TryGetWebMessageAsString()? and returns E_INVALIDARG on non-strings, aborting WebView2 event dispatch.
      webview.postMessageWithAdditionalObjects!(JSON.stringify({ __yiDropPaths: id }), files);
    } catch {
      clearTimeout(timer);
      pendingDrops.delete(id);
      resolve({ kind: 'threw' });
    }
  });
}

async function resolveViaWebView2(
  webview: WebView2Bridge,
  files: File[],
  timeoutMs: number,
): Promise<(DroppedLocalEntry | null)[] | null> {
  // Fast path when prewarmed: call postMessageWithAdditionalObjects synchronously before any await
  if (!dropListenerReady) {
    try {
      await ensureDropListener();
    } catch {
      return null;
    }
  }
  const batch = await postWebView2Batch(webview, files, timeoutMs);
  if (batch.kind === 'ok') return batch.entries;
  // Only fall back per file when WebView2 threw synchronously (e.g. a mixed batch with a non-disk/virtual File),
  // not on timeout, so real disk files in the batch still resolve to their original paths.
  if (batch.kind !== 'threw' || files.length <= 1) return null;
  const singles = await Promise.all(files.map((f) => postWebView2Batch(webview, [f], timeoutMs)));
  const merged = singles.map((r) => (r.kind === 'ok' ? r.entries[0] ?? null : null));
  return merged.some(Boolean) ? merged : null;
}

/**
 * Resolve real local disk paths for dropped (or picker-selected) File objects in the desktop app:
 * - Windows (Tauri WebView2): sends the `File` objects via `chrome.webview.postMessageWithAdditionalObjects`
 *   using a JSON string message and receives `ICoreWebView2File::Path` entries over `"drop-paths"`.
 * - macOS (Tauri): invokes `dropped_files` to read `NSPasteboardNameDrag` and matches by basename
 *   (skipped when `fromPicker` is true).
 * Returns null on browser (`yi-web`), mobile, unsupported environments, or timeout.
 */
export function resolveDroppedLocalPaths(
  files: File[],
  opts?: {
    timeoutMs?: number;
    fromPicker?: boolean;
    invokeDroppedFiles?: () => Promise<DroppedLocalEntry[]>;
  },
): Promise<(DroppedLocalEntry | null)[] | null> {
  if (typeof window === 'undefined' || !files.length) return Promise.resolve(null);
  if (!('__TAURI_INTERNALS__' in window) || isMobilePlatform()) return Promise.resolve(null);

  const webview = getWebView2Bridge();
  if (webview) {
    return resolveViaWebView2(webview, files, opts?.timeoutMs ?? 1500);
  }

  if (opts?.fromPicker || !isMacPlatform()) return Promise.resolve(null);

  const fetchEntries =
    opts?.invokeDroppedFiles ??
    (async () => {
      const { invoke } = await import('@tauri-apps/api/core');
      return invoke<DroppedLocalEntry[]>('dropped_files');
    });

  return fetchEntries()
    .then((entries) => (Array.isArray(entries) ? matchDroppedEntriesByName(files, entries) : null))
    .catch(() => null);
}

/** Test-only helper to simulate a `"drop-paths"` event in Node unit tests */
export function _deliverDropPathsForTest(payload: DropPathsPayload): void {
  const resolve = pendingDrops.get(payload.id);
  if (!resolve) return;
  pendingDrops.delete(payload.id);
  resolve(Array.isArray(payload.entries) ? payload.entries : null);
}

/** Test-only helper to control listener readiness without importing @tauri-apps/api/event */
export function _setDropListenerReadyForTest(ready: boolean): void {
  dropListenerReady = ready;
  dropListenerPromise = null;
}
