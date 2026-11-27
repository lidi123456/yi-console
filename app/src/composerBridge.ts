/** Insert text into the session input box (Composer listens for it) */
export const INSERT_COMPOSER = 'yi-console:insert-composer';

export interface CopiedRef {
  plain: string;
  ref: string;
}

/**
 * Files "copied" in the file panel: put the relative path on the clipboard (pasting elsewhere gives the path)
 * and remember it; when exactly that text is pasted into the input box, turn it into an @reference.
 */
let copiedRef: CopiedRef | null = null;

export function getCopiedRef(): CopiedRef | null {
  return copiedRef;
}

export function setCopiedRef(next: CopiedRef | null): void {
  copiedRef = next;
}

export function toB64(buf: ArrayBuffer): string {
  const u = new Uint8Array(buf);
  let bin = '';
  for (let i = 0; i < u.length; i += 0x8000) bin += String.fromCharCode(...u.subarray(i, i + 0x8000));
  return btoa(bin);
}
