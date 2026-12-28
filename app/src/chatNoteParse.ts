// Pure DOM-free parsers for `yi-note://` chat links, cross-agent `notes_call` artifact metadata,
// and local vault path matching. Kept free of React/browser/transport imports so Node unit tests
// can import and verify directly.

export interface ParsedNoteHref {
  vaultId: string;
  path: string;
  anchor?: string;
}

export interface NoteArtifactCardMeta {
  vaultId: string;
  path: string;
  title: string;
  docKind: 'markdown' | 'notebook' | 'html' | 'canvas';
  artifactType?: string;
  noteUrl: string;
  action: string;
  pendingId?: string;
  undoId?: string;
}

export interface SessionNoteActivityLike {
  action: 'created' | 'updated' | 'deleted' | 'pending_write';
  sessionId: string;
  pendingId?: string;
  undoId?: string;
  dismissed?: boolean;
  src?: string;
  seq?: number;
}

/**
 * Select note activities that should appear above the chat composer for `sessionId`.
 * Non-destructive AI note writes (`created` / `updated`) are omitted above the composer because
 * they are already surfaced inline via `.chat-artifact-card` items, `yi-note://` chips, or the
 * tool step group (and Notes AI Side-Chat keeps its own undo card in `NoteAiSidePane`).
 * Actionable confirm-mode `pending_write` proposals (deduplicated per `(src, pendingId)`, keeping
 * the newest entry) and destructive `deleted` moves-to-Trash (which have no inline artifact card
 * and expose 1-click Undo) remain visible.
 */
export function filterSessionComposerNoteActivities<T extends SessionNoteActivityLike>(
  activities: readonly T[],
  sessionId: string,
): T[] {
  const out: T[] = [];
  const seenPending = new Set<string>();
  for (const a of activities) {
    if (a.sessionId !== sessionId) continue;
    if (a.action === 'pending_write' && a.pendingId) {
      const key = `${a.src ?? ''}\0${a.pendingId}`;
      if (seenPending.has(key)) continue;
      seenPending.add(key);
      if (a.dismissed) continue;
      out.push(a);
    } else if (a.action === 'deleted') {
      if (a.dismissed) continue;
      out.push(a);
    }
  }
  return out;
}

/**
 * Prepend a newly received note activity while replacing any prior `pending_write` entries for
 * the same `(src, pendingId)` so confirm-mode stacked edits never render duplicate cards.
 */
export function upsertNoteActivity<T extends SessionNoteActivityLike>(
  activities: readonly T[],
  item: T,
  maxItems = 60,
): T[] {
  const base =
    item.action === 'pending_write' && item.pendingId
      ? activities.filter(
          (a) =>
            !(
              a.action === 'pending_write' &&
              a.pendingId === item.pendingId &&
              (a.src ?? '') === (item.src ?? '')
            ),
        )
      : activities;
  return [item, ...base].slice(0, maxItems);
}

/**
 * Dismiss stale `pending_write` activities for `src` that were recorded at or before `reqSeq`
 * (a local monotonic sequence captured before sending `notes.bootstrap`) and are no longer
 * present in `livePendingIds`. Newer activities (`seq > reqSeq`) are preserved so in-flight
 * bootstrap responses never prune freshly queued proposals.
 */
export function reconcilePendingNoteActivities<T extends SessionNoteActivityLike>(
  activities: readonly T[],
  src: string,
  livePendingIds: ReadonlySet<string>,
  reqSeq: number,
): T[] {
  let changed = false;
  const next = activities.map((a) => {
    if (
      !a.dismissed &&
      a.action === 'pending_write' &&
      a.pendingId &&
      (a.src ?? '') === src &&
      typeof a.seq === 'number' &&
      a.seq <= reqSeq &&
      !livePendingIds.has(a.pendingId)
    ) {
      changed = true;
      return { ...a, dismissed: true };
    }
    return a;
  });
  return changed ? next : (activities as T[]);
}

export interface LocalVaultEntry {
  id: string;
  rootPath: string;
}

export const NOTE_ARTIFACT_WRITE_ACTIONS: ReadonlySet<string> = new Set([
  'create_artifact',
  'create_html',
  'create_canvas',
  'patch_canvas',
  'create',
  'create_notebook',
  'update_notebook',
  'update',
  'patch_text',
  'append',
  'daily',
]);

/** Unicode CJK punctuation, quotes, and ellipsis delimiters that terminate unbracketed `yi-note://` URLs. */
export const NOTE_URL_CJK_DELIMITERS =
  '\uFF0C\u3002\uFF1B\uFF1A\uFF01\uFF1F\u3001\uFF08\uFF09\u3010\u3011\u300A\u300B\u300C\u300D\u300E\u300F\u201C\u201D\u2018\u2019\u2026';

/** Shared character-class body of delimiters that cannot appear in an unbracketed `yi-note://` URL candidate. */
export const NOTE_URL_EXCLUDED_CHARS = `\\s<>\\}\\]\`'"*\\\\${NOTE_URL_CJK_DELIMITERS}`;

const NOTE_SCHEME_RE = /^yi-note:\/\//i;
const NOTE_URL_SCAN_RE = new RegExp(`yi-note:\\/\\/[^${NOTE_URL_EXCLUDED_CHARS}]+`, 'gi');

/** Trim trailing ASCII sentence punctuation (`.,;:!?`) and unbalanced closing parentheses `)` from a candidate `yi-note://` URL. */
export function trimNoteUrlCandidate(raw: string): string {
  let out = raw;
  while (out.length > 0) {
    if (/[.,;:!?]$/.test(out)) {
      out = out.slice(0, -1);
      continue;
    }
    if (out.endsWith(')')) {
      let opens = 0;
      let closes = 0;
      for (let i = 0; i < out.length; i++) {
        if (out[i] === '(') opens++;
        else if (out[i] === ')') closes++;
      }
      if (closes > opens) {
        out = out.slice(0, -1);
        continue;
      }
    }
    break;
  }
  return out;
}

/** True when `vaultId` passes strict vault identifier validation matching `parseNoteTab` and backend `vault.rs`. */
export function isValidNoteVaultId(vaultId: string): boolean {
  if (!vaultId || vaultId !== vaultId.trim()) return false;
  if (vaultId === '.' || vaultId === '..') return false;
  if (/[. ]$/.test(vaultId)) return false;
  return !/[\/\\\0:\r\n]/.test(vaultId);
}

/** True when a single decoded relative path segment is safe across Unix and Windows filesystems. */
export function isValidNoteSegment(seg: string): boolean {
  if (!seg || seg === '.' || seg === '..') return false;
  if (/[. ]$/.test(seg)) return false;
  return !/[\/\\\0:\r\n]/.test(seg);
}

/** True when a path targets a Jupyter notebook (`.ipynb`). */
export function isNotebookNotePath(relPath: string): boolean {
  return /\.ipynb$/i.test(relPath.trim());
}

/** True when a path targets an HTML artifact (`.html` / `.htm`). */
export function isHtmlNotePath(relPath: string): boolean {
  return /\.html?$/i.test(relPath.trim());
}

/** Derive a concise human-readable title from a vault-relative note path. */
export function noteTitleFromPath(relPath: string): string {
  const clean = relPath.replace(/\\/g, '/').replace(/\/+$/, '');
  const base = clean.split('/').pop() ?? clean;
  return base.replace(/\.(md|ipynb|html?|canvas)$/i, '') || base;
}

/** Normalize and strictly validate a vault-relative path, rejecting traversal, empty segments, drive prefixes, and null bytes. */
function normalizeAndValidateRelPath(rawPath: string): string | null {
  const trimmed = rawPath.trim();
  if (!trimmed || /[\0\r\n]/.test(trimmed)) return null;
  if (trimmed.startsWith('/') || trimmed.startsWith('\\') || /^[a-zA-Z]:/.test(trimmed)) return null;
  const norm = trimmed.replace(/\\/g, '/');
  const segs = norm.split('/');
  if (segs.length === 0) return null;
  for (const seg of segs) {
    if (!isValidNoteSegment(seg)) return null;
  }
  return segs.join('/');
}

function encodeNotePathComponent(seg: string): string {
  return encodeURIComponent(seg).replace(/[()]/g, (c) => (c === '(' ? '%28' : '%29'));
}

/** Build a canonical `yi-note://<vaultId>/<encoded-rel-path>[#<encoded-anchor>]` URL. */
export function buildNoteUrl(vaultId: string, relPath: string, anchor?: string): string {
  const cleanVault = (vaultId || 'default').trim() || 'default';
  const encodedRel = relPath
    .replace(/\\/g, '/')
    .replace(/^\/+|\/+$/g, '')
    .split('/')
    .filter(Boolean)
    .map(encodeNotePathComponent)
    .join('/');
  const base = `yi-note://${encodeNotePathComponent(cleanVault)}/${encodedRel}`;
  const cleanAnchor = anchor?.trim();
  return cleanAnchor ? `${base}#${encodeNotePathComponent(cleanAnchor)}` : base;
}

/**
 * Parse a `yi-note://<vaultId>/<url-encoded-rel-path>[#<url-encoded-anchor>]` URL.
 * Rejects malformed encoding, empty/unsafe vault IDs, empty segments (`//`), `.`/`..`,
 * trailing dots/spaces, colons/drive prefixes, backslashes, and null bytes.
 */
export function parseNoteHref(href: string): ParsedNoteHref | null {
  if (typeof href !== 'string') return null;
  const trimmed = href.trim();
  if (!NOTE_SCHEME_RE.test(trimmed)) return null;

  let body = trimmed.slice('yi-note://'.length);
  let anchor: string | undefined;
  const hashIdx = body.indexOf('#');
  if (hashIdx >= 0) {
    const rawAnchor = body.slice(hashIdx + 1);
    body = body.slice(0, hashIdx);
    if (rawAnchor) {
      let decodedAnchor: string;
      try {
        decodedAnchor = decodeURIComponent(rawAnchor);
      } catch {
        decodedAnchor = rawAnchor;
      }
      if (/[\0\r\n]/.test(decodedAnchor)) return null;
      const cleanAnchor = decodedAnchor.trim();
      if (cleanAnchor) anchor = cleanAnchor;
    }
  }

  const slash = body.indexOf('/');
  if (slash <= 0 || slash >= body.length - 1) return null;

  let vaultId: string;
  try {
    vaultId = decodeURIComponent(body.slice(0, slash));
  } catch {
    return null;
  }
  if (!isValidNoteVaultId(vaultId)) return null;

  const rawSegs = body.slice(slash + 1).split('/');
  const decodedSegs: string[] = [];
  for (const rawSeg of rawSegs) {
    if (!rawSeg) return null;
    let seg: string;
    try {
      seg = decodeURIComponent(rawSeg);
    } catch {
      return null;
    }
    if (!isValidNoteSegment(seg)) return null;
    decodedSegs.push(seg);
  }
  if (decodedSegs.length === 0) return null;

  const path = decodedSegs.join('/');
  return anchor !== undefined ? { vaultId, path, anchor } : { vaultId, path };
}

function asRecord(v: unknown): Record<string, unknown> | null {
  return v !== null && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : null;
}

function strField(obj: Record<string, unknown> | null | undefined, key: string): string {
  if (!obj) return '';
  const v = obj[key];
  return typeof v === 'string' ? v.trim() : '';
}

function tryParseJson(raw: string): { ok: true; value: unknown } | { ok: false } {
  const t = raw.trim();
  if (!t) return { ok: false };
  const first = t[0];
  if (first !== '{' && first !== '[' && first !== '"') return { ok: false };
  try {
    return { ok: true, value: JSON.parse(t) };
  } catch {
    return { ok: false };
  }
}

function unwrapJsonObject(val: unknown, maxDepth = 3): Record<string, unknown> | null {
  let cur: unknown = val;
  for (let i = 0; i < maxDepth && typeof cur === 'string'; i++) {
    const parsed = tryParseJson(cur);
    if (!parsed.ok) return null;
    cur = parsed.value;
  }
  return asRecord(cur);
}

interface OutputCollector {
  isError: boolean;
  objects: Record<string, unknown>[];
  texts: string[];
}

function collectOutputParts(val: unknown, depth: number, out: OutputCollector): void {
  if (val == null || depth > 6) return;
  if (typeof val === 'string') {
    if (!val.trim()) return;
    out.texts.push(val);
    const parsed = tryParseJson(val);
    if (parsed.ok && parsed.value !== val) {
      collectOutputParts(parsed.value, depth + 1, out);
    }
    return;
  }
  if (Array.isArray(val)) {
    for (const item of val) {
      collectOutputParts(item, depth + 1, out);
    }
    return;
  }
  const rec = asRecord(val);
  if (!rec) return;
  if (rec.isError === true || rec.is_error === true) {
    out.isError = true;
    return;
  }
  out.objects.push(rec);

  // Unwrap MCP content arrays (`{ content: [{ type: 'text', text }] }`) and item-array envelopes (`{ items: [{ Text / Json }] }`).
  if (Array.isArray(rec.content)) collectOutputParts(rec.content, depth + 1, out);
  if (Array.isArray(rec.items)) collectOutputParts(rec.items, depth + 1, out);
  for (const key of ['Text', 'text', 'Json', 'json', 'output', 'result'] as const) {
    const child = rec[key];
    if (child !== undefined && child !== null) {
      collectOutputParts(child, depth + 1, out);
    }
  }
}

function resolveDocKind(
  rawKind: string,
  relPath: string,
  action: string,
  inputArgs?: Record<string, unknown>,
): 'markdown' | 'notebook' | 'html' | 'canvas' {
  if (rawKind === 'notebook') return 'notebook';
  if (rawKind === 'html') return 'html';
  if (rawKind === 'canvas') return 'canvas';
  if (rawKind === 'markdown') return 'markdown';
  if (isNotebookNotePath(relPath) || action === 'create_notebook' || action === 'update_notebook') {
    return 'notebook';
  }
  const fmt = strField(inputArgs, 'format').toLowerCase();
  if (/\.canvas$/i.test(relPath) || action === 'create_canvas' || action === 'patch_canvas' || fmt === 'canvas') {
    return 'canvas';
  }
  if (isHtmlNotePath(relPath) || action === 'create_html' || fmt === 'html' || fmt === 'htm') {
    return 'html';
  }
  return 'markdown';
}

function buildMetaFromObject(
  obj: Record<string, unknown>,
  inputArgs: Record<string, unknown>,
  action: string,
  fallbackPendingId: string,
  fallbackUndoId: string,
): NoteArtifactCardMeta | null {
  const art = asRecord(obj.artifact);
  const noteMeta = asRecord(asRecord(obj.note)?.meta) ?? asRecord(obj.meta);

  const rawNoteUrl = strField(art, 'noteUrl') || strField(obj, 'noteUrl');
  const parsedNoteUrl = rawNoteUrl ? parseNoteHref(rawNoteUrl) : null;

  const rawPath =
    strField(art, 'path') ||
    strField(noteMeta, 'path') ||
    strField(obj, 'path') ||
    strField(obj, 'relPath') ||
    parsedNoteUrl?.path ||
    '';
  if (!rawPath) return null;

  const cleanPath = normalizeAndValidateRelPath(rawPath);
  if (!cleanPath) return null;

  const vaultId =
    strField(art, 'vaultId') ||
    strField(noteMeta, 'vaultId') ||
    strField(obj, 'vaultId') ||
    parsedNoteUrl?.vaultId ||
    strField(inputArgs, 'vaultId') ||
    'default';
  if (!isValidNoteVaultId(vaultId)) return null;

  const title =
    strField(art, 'title') ||
    strField(noteMeta, 'title') ||
    strField(obj, 'title') ||
    strField(inputArgs, 'title') ||
    noteTitleFromPath(cleanPath);
  const docKind = resolveDocKind(
    strField(art, 'docKind') || strField(noteMeta, 'docKind') || strField(obj, 'docKind'),
    cleanPath,
    action,
    inputArgs,
  );
  const artifactType =
    strField(art, 'artifactType') ||
    strField(art, 'artifact_type') ||
    strField(noteMeta, 'artifactType') ||
    strField(obj, 'artifactType') ||
    strField(inputArgs, 'artifactType') ||
    strField(inputArgs, 'artifact_type') ||
    undefined;
  const noteUrl =
    parsedNoteUrl && parsedNoteUrl.vaultId === vaultId && parsedNoteUrl.path === cleanPath
      ? rawNoteUrl
      : buildNoteUrl(vaultId, cleanPath);
  const pendingId = strField(obj, 'pendingId') || strField(art, 'pendingId') || fallbackPendingId || undefined;
  const undoId = strField(obj, 'undoId') || strField(art, 'undoId') || fallbackUndoId || undefined;

  return {
    vaultId,
    path: cleanPath,
    title,
    docKind,
    ...(artifactType ? { artifactType } : {}),
    noteUrl,
    action,
    ...(pendingId ? { pendingId } : {}),
    ...(undoId ? { undoId } : {}),
  };
}

/**
 * Extract persistent Note/Artifact card metadata from a `notes_call` tool invocation using a 3-tier
 * cross-agent resilient strategy:
 * 1. Parse structured `toolOutput` (raw JSON string, double-encoded JSON string, `{ items: [{ Text / Json }] }`,
 *    or MCP `{ content: [{ type: 'text', text }] }`) reading top-level `artifact` or `note.meta` / `path` fields.
 * 2. Regex-scan raw/unwrapped `toolOutput` text for `yi-note://...` URLs and validate via `parseNoteHref`.
 * 3. Fall back to `toolInput.args` (`vaultId || 'default'`, `path`, `title`).
 */
export function extractNoteArtifactMeta(toolInput: unknown, toolOutput: unknown): NoteArtifactCardMeta | null {
  const inp = unwrapJsonObject(toolInput);
  if (!inp) return null;

  const candidates = [
    inp,
    unwrapJsonObject(inp.params),
    unwrapJsonObject(inp.arguments),
    unwrapJsonObject(inp.input),
  ];
  const inner = candidates.find((c) => c !== null && strField(c, 'action') !== '') ?? null;
  if (!inner) return null;

  const action = strField(inner, 'action');
  if (!NOTE_ARTIFACT_WRITE_ACTIONS.has(action)) return null;

  const inputArgs = unwrapJsonObject(inner.args) ?? inner;

  const collected: OutputCollector = { isError: false, objects: [], texts: [] };
  collectOutputParts(toolOutput, 0, collected);
  if (collected.isError) return null;

  let foundPendingId = '';
  let foundUndoId = '';
  for (const obj of collected.objects) {
    if (!foundPendingId) foundPendingId = strField(obj, 'pendingId');
    if (!foundUndoId) foundUndoId = strField(obj, 'undoId');
  }

  // Tier 1: Prefer objects carrying the compact top-level `artifact` header, then fallback fields.
  const artifactObjects = collected.objects.filter((o) => asRecord(o.artifact) !== null);
  const otherObjects = collected.objects.filter((o) => asRecord(o.artifact) === null);
  for (const obj of [...artifactObjects, ...otherObjects]) {
    const meta = buildMetaFromObject(obj, inputArgs, action, foundPendingId, foundUndoId);
    if (meta) return meta;
  }

  // Tier 2: Regex-scan output text (handles truncated JSON or prose responses containing `yi-note://...`).
  for (const text of collected.texts) {
    NOTE_URL_SCAN_RE.lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = NOTE_URL_SCAN_RE.exec(text)) !== null) {
      if (match.index > 0 && /[a-zA-Z0-9_-]/.test(text[match.index - 1])) continue;
      const candidate = trimNoteUrlCandidate(match[0]);
      if (!candidate) continue;
      const parsed = parseNoteHref(candidate);
      if (!parsed) continue;
      const title = strField(inputArgs, 'title') || noteTitleFromPath(parsed.path);
      const docKind = resolveDocKind('', parsed.path, action, inputArgs);
      const artifactType = strField(inputArgs, 'artifactType') || strField(inputArgs, 'artifact_type') || undefined;
      return {
        vaultId: parsed.vaultId,
        path: parsed.path,
        title,
        docKind,
        ...(artifactType ? { artifactType } : {}),
        noteUrl: buildNoteUrl(parsed.vaultId, parsed.path, parsed.anchor),
        action,
        ...(foundPendingId ? { pendingId: foundPendingId } : {}),
        ...(foundUndoId ? { undoId: foundUndoId } : {}),
      };
    }
  }

  // Tier 3: Fallback to `toolInput.args` (`vaultId || 'default'`, `path`, `title`).
  const rawInputPath = strField(inputArgs, 'path') || strField(inputArgs, 'relPath');
  if (!rawInputPath) return null;
  const cleanPath = normalizeAndValidateRelPath(rawInputPath);
  if (!cleanPath) return null;
  const vaultId = strField(inputArgs, 'vaultId') || 'default';
  if (!isValidNoteVaultId(vaultId)) return null;
  const title = strField(inputArgs, 'title') || noteTitleFromPath(cleanPath);
  const docKind = resolveDocKind(strField(inputArgs, 'docKind'), cleanPath, action);
  const artifactType = strField(inputArgs, 'artifactType') || strField(inputArgs, 'artifact_type') || undefined;

  return {
    vaultId,
    path: cleanPath,
    title,
    docKind,
    ...(artifactType ? { artifactType } : {}),
    noteUrl: buildNoteUrl(vaultId, cleanPath),
    action,
    ...(foundPendingId ? { pendingId: foundPendingId } : {}),
    ...(foundUndoId ? { undoId: foundUndoId } : {}),
  };
}

function normalizeAbsFsPath(raw: string): { path: string; isWin: boolean } | null {
  let p = raw.trim();
  if (!p || /[\0\r\n]/.test(p)) return null;
  // Strip Windows verbatim path prefix `\\?\` or `//?/`
  if (/^(?:\\\\\?\\|\/\/\?\/)[a-zA-Z]:/.test(p)) {
    p = p.slice(4);
  }
  p = p.replace(/\\/g, '/');
  // Normalize URL-style Windows paths like `/D:/Vault/note.md` -> `D:/Vault/note.md`
  if (/^\/[a-zA-Z]:\//.test(p)) {
    p = p.slice(1);
  }

  let prefix = '';
  let isWin = false;
  let rest = '';
  if (/^[a-zA-Z]:(?:\/|$)/.test(p)) {
    isWin = true;
    prefix = `${p[0]}:/`;
    rest = p.length > 2 ? p.slice(3) : '';
  } else if (p.startsWith('/')) {
    prefix = '/';
    rest = p.slice(1);
  } else {
    return null;
  }

  const stack: string[] = [];
  for (const seg of rest.split('/')) {
    if (!seg || seg === '.') continue;
    if (seg === '..') {
      if (stack.length === 0) return null;
      stack.pop();
    } else {
      stack.push(seg);
    }
  }
  return { path: prefix + stack.join('/'), isWin };
}

function isReservedVaultSegment(seg: string): boolean {
  const trimmed = seg.replace(/[. ]+$/, '');
  const lower = trimmed.toLowerCase();
  if (lower === '.git' || lower === '.obsidian' || lower === '.trash' || lower === '.yi-notes') {
    return true;
  }
  if (trimmed.includes('~')) {
    const upper = trimmed.toUpperCase().replace(/^\.+/, '');
    const tilde = upper.indexOf('~');
    if (tilde > 0) {
      const prefix = upper.slice(0, tilde);
      const suffix = upper.slice(tilde + 1);
      if (/^\d+$/.test(suffix) && /^(?:OBSIDI|OBSID|YI-NOT|YI-NO|YINOTE|YINOT|GIT|TRASH)$/.test(prefix)) {
        return true;
      }
    }
  }
  return false;
}

/**
 * Check whether an absolute filesystem path sits strictly inside a mounted local vault and points
 * to a `.md` or `.ipynb` note outside reserved folders (`.obsidian/`, `.trash/`, `.git/`, `.yi-notes/`).
 * Prefers the most specific (longest `rootPath`) vault when vaults are nested.
 */
export function matchLocalVaultPath(
  absPath: string,
  vaults: readonly LocalVaultEntry[],
): { vaultId: string; path: string } | null {
  if (!absPath || /[\\/]$/.test(absPath.trim()) || !vaults?.length) return null;
  const absNorm = normalizeAbsFsPath(absPath);
  if (!absNorm) return null;

  let best: { vaultId: string; path: string; rootLen: number } | null = null;
  for (const v of vaults) {
    if (!v || !isValidNoteVaultId(v.id) || !v.rootPath) continue;
    const rootNorm = normalizeAbsFsPath(v.rootPath);
    if (!rootNorm || rootNorm.isWin !== absNorm.isWin) continue;

    const rootPrefix = rootNorm.path.endsWith('/') ? rootNorm.path : `${rootNorm.path}/`;
    const matched = rootNorm.isWin
      ? absNorm.path.toLowerCase().startsWith(rootPrefix.toLowerCase())
      : absNorm.path.startsWith(rootPrefix);
    if (!matched) continue;

    const rel = absNorm.path.slice(rootPrefix.length);
    if (!rel || !/\.(md|ipynb)$/i.test(rel)) continue;

    const segs = rel.split('/');
    let valid = true;
    for (const seg of segs) {
      if (!isValidNoteSegment(seg) || isReservedVaultSegment(seg)) {
        valid = false;
        break;
      }
    }
    if (!valid) continue;

    if (!best || rootPrefix.length > best.rootLen) {
      best = { vaultId: v.id, path: rel, rootLen: rootPrefix.length };
    }
  }
  return best ? { vaultId: best.vaultId, path: best.path } : null;
}
