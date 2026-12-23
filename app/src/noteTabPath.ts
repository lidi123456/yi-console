// Virtual tab path helpers for opening Yi Console Notes inside the Session right-side FilePanel.
// Canonical format: `note:<encodedVaultId>/<encodedRelPath>` (never includes `#anchor` so jumping to
// different headings/cells inside the same note always reuses one tab).

export const NOTE_PREFIX = 'note:';

export interface ParsedNoteTab {
  vaultId: string;
  path: string;
}

/** True when `tabPath` is a right-panel Notes virtual tab key (`note:<vaultId>/<encodedRelPath>`). */
export function isNoteTab(tabPath: string | null | undefined): boolean {
  return !!tabPath && tabPath.startsWith(NOTE_PREFIX) && tabPath.length > NOTE_PREFIX.length;
}

function encodeNoteSegments(relPath: string): string {
  return relPath
    .replace(/\\/g, '/')
    .replace(/^\/+|\/+$/g, '')
    .split('/')
    .filter(Boolean)
    .map((seg) => encodeURIComponent(seg))
    .join('/');
}

/** Build a canonical `note:` virtual tab key for `(vaultId, relPath)`. */
export function noteTabPath(vaultId: string, relPath: string): string {
  const cleanVault = (vaultId || 'default').trim() || 'default';
  const encodedRel = encodeNoteSegments(relPath);
  return `${NOTE_PREFIX}${encodeURIComponent(cleanVault)}/${encodedRel}`;
}

/** Parse a `note:` virtual tab key back into `{ vaultId, path }`, rejecting malformed, non-canonical, or escaping paths. */
export function parseNoteTab(tabPath: string | null | undefined): ParsedNoteTab | null {
  if (!isNoteTab(tabPath)) return null;
  const body = tabPath!.slice(NOTE_PREFIX.length);
  const slash = body.indexOf('/');
  if (slash <= 0 || slash >= body.length - 1) return null;
  let vaultId: string;
  try {
    vaultId = decodeURIComponent(body.slice(0, slash)).trim();
  } catch {
    return null;
  }
  if (!vaultId || vaultId === '.' || vaultId === '..' || /[\/\\\0:]/.test(vaultId)) {
    return null;
  }
  const rawSegs = body.slice(slash + 1).split('/');
  const decodedSegs: string[] = [];
  for (const raw of rawSegs) {
    // Reject empty segments (`//`, trailing `/`) so tab keys stay strictly canonical
    if (!raw) return null;
    let seg: string;
    try {
      seg = decodeURIComponent(raw);
    } catch {
      return null;
    }
    if (
      !seg ||
      seg === '.' ||
      seg === '..' ||
      seg.replace(/[. ]+$/, '') === '' ||
      /[\/\\\0:]/.test(seg)
    ) {
      return null;
    }
    decodedSegs.push(seg);
  }
  if (decodedSegs.length === 0) return null;
  return { vaultId, path: decodedSegs.join('/') };
}

/** Derive a short human-readable display label for a `note:` virtual tab key. */
export function noteTabLabel(tabPath: string): string {
  const parsed = parseNoteTab(tabPath);
  if (!parsed) return tabPath;
  const base = parsed.path.split('/').pop() ?? parsed.path;
  return base.replace(/\.(md|ipynb|html?)$/i, '') || base;
}
