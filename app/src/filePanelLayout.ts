/** Minimum `.session-split` width (px) to render main chat and FilePanel side by side on desktop. */
export const NARROW_SPLIT_OVERLAY_PX = 720;

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

export function filePanelOpenKey(sessionKey: string): string {
  return `file-panel-${sessionKey}`;
}

export function filePanelFullKey(sessionKey: string): string {
  return `file-panel-full-${sessionKey}`;
}

function defaultStorage(): StorageLike | null {
  try {
    return typeof localStorage !== 'undefined' ? localStorage : null;
  } catch {
    return null;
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
