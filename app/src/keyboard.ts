/** Shared cross-platform keyboard and IME composition helpers (macOS vs Windows/Linux). */

export interface PlatformNavigatorLike {
  platform?: string;
  userAgent?: string;
}

/** True on macOS / iOS / iPadOS where Command (Meta) is the primary shortcut modifier. */
export function isMacPlatform(nav?: PlatformNavigatorLike | null): boolean {
  const n = nav ?? (typeof navigator !== 'undefined' ? navigator : null);
  if (!n) return false;
  return /Mac|iPhone|iPad|iPod/i.test(n.platform ?? '') || /Macintosh|Mac OS X/i.test(n.userAgent ?? '');
}

export interface ImeEventLike {
  isComposing?: boolean;
  keyCode?: number;
  nativeEvent?: {
    isComposing?: boolean;
    keyCode?: number;
  };
}

/**
 * True while a CJK/dead-key IME composition is active or confirming.
 * macOS WKWebView / Safari fires `compositionend` BEFORE the confirming Enter `keydown`,
 * leaving `isComposing === false` while `keyCode === 229` still identifies the IME key.
 */
export function isImeComposing(e: ImeEventLike | null | undefined): boolean {
  if (!e) return false;
  const ne = e.nativeEvent;
  return Boolean(e.isComposing || ne?.isComposing || e.keyCode === 229 || ne?.keyCode === 229);
}

export interface ModKeyEventLike {
  ctrlKey?: boolean;
  metaKey?: boolean;
}

/**
 * True when ONLY the platform's primary shortcut modifier is held:
 * - macOS: Cmd (`metaKey && !ctrlKey`), leaving `Ctrl+*` free for terminal / Cocoa bindings.
 * - Windows / Linux: Ctrl (`ctrlKey && !metaKey`).
 */
export function isPrimaryMod(e: ModKeyEventLike | null | undefined, mac = isMacPlatform()): boolean {
  if (!e) return false;
  return mac ? Boolean(e.metaKey && !e.ctrlKey) : Boolean(e.ctrlKey && !e.metaKey);
}

/** True when neither Ctrl nor Meta is pressed. */
export function hasNoPrimaryOrCtrlMod(e: ModKeyEventLike | null | undefined): boolean {
  return Boolean(e && !e.ctrlKey && !e.metaKey);
}

/** Human-readable primary modifier label (`⌘` on macOS, `Ctrl+` elsewhere). */
export function primaryModPrefix(mac = isMacPlatform()): string {
  return mac ? '⌘' : 'Ctrl+';
}

/** Human-readable Alt/Option modifier label (`⌥` on macOS, `Alt+` elsewhere). */
export function altModPrefix(mac = isMacPlatform()): string {
  return mac ? '⌥' : 'Alt+';
}

/** Format a shortcut chord cleanly for the current OS (e.g. `fmtShortcut('K')` -> `⌘K` / `Ctrl+K`). */
export function fmtShortcut(
  key: string,
  opts?: { mod?: boolean; shift?: boolean; alt?: boolean; ctrl?: boolean; mac?: boolean },
): string {
  const mac = opts?.mac ?? isMacPlatform();
  const parts: string[] = [];
  if (opts?.ctrl) parts.push(mac ? '⌃' : 'Ctrl');
  if (opts?.alt) parts.push(mac ? '⌥' : 'Alt');
  if (opts?.shift) parts.push(mac ? '⇧' : 'Shift');
  if (opts?.mod) parts.push(mac ? '⌘' : 'Ctrl');
  parts.push(key);
  return mac ? parts.join('') : parts.join('+');
}
