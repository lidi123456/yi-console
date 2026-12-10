// In-memory unsaved note draft model and reactive store.
// Kept DOM-free so serialization, frontmatter patching, smart title inference, and draft lifecycle
// are thoroughly unit-tested in Node.
// Drafts survive in-session view switches (Notes <-> Chat) without touching local disk or localStorage
// until the user explicitly saves them.

import type { NoteDetail, NotePriority, NoteStatus, OutlineHeading } from '../../notes';
import { splitFrontmatter } from './noteDiff.ts';
import { extractNoteHeadings } from './noteSearch.ts';

export const DRAFT_PATH_PREFIX = '__draft__:';

export interface NoteDraft {
  /** Virtual note path, always `${DRAFT_PATH_PREFIX}${seq}` */
  id: string;
  src: string;
  vaultId: string;
  /** Target vault-relative folder (`''` = vault root) */
  folder: string;
  /** Inline note title (`''` for blank draft, or prefilled for templates like `PRD - 2026-12-08`) */
  title: string;
  /** Exact leading YAML frontmatter block (`''` when none) so body `---` rules are never misclassified as YAML */
  frontmatterPrefix: string;
  /** Markdown body without leading YAML frontmatter */
  body: string;
  /** Frontmatter properties object */
  properties: Record<string, unknown>;
  /** Full raw Markdown (`frontmatterPrefix + body`) kept in sync across Live/Source/Properties edits */
  raw: string;
  /** Monotonic display sequence for "Untitled 1", "Untitled 2" fallback labels */
  seq: number;
  /** Starts false (even for prefilled templates); flips to true only on user content/title/property edit */
  dirty: boolean;
  createdAt: number;
  updatedAt: number;
}

export function isDraftNotePath(path: string | null | undefined): path is string {
  return Boolean(path && path.startsWith(DRAFT_PATH_PREFIX));
}

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function needsYamlQuotes(s: string): boolean {
  if (!s) return true;
  if (/^\s|\s$/.test(s)) return true;
  if (s.startsWith('-')) return true;
  if (/^(true|false|null|yes|no|on|off|~)$/i.test(s)) return true;
  if (/^[-+]?(?:0|[1-9]\d*)(?:\.\d+)?$/.test(s)) return true;
  return /[:#[\]{},&*!|>'"%@`?\n\r]/.test(s);
}

function formatYamlScalar(v: unknown): string {
  if (typeof v === 'boolean' || typeof v === 'number') return String(v);
  const s = String(v);
  if (!needsYamlQuotes(s)) return s;
  return `"${s
    .replace(/\\/g, '\\\\')
    .replace(/"/g, '\\"')
    .replace(/\r/g, '\\r')
    .replace(/\n/g, '\\n')}"`;
}

function cleanValue(v: unknown): unknown {
  if (v === null || v === undefined) return undefined;
  if (typeof v === 'string') return v.trim() === '' ? undefined : v;
  if (Array.isArray(v)) {
    const items = v
      .map((item) => (typeof item === 'string' ? item.trim() : cleanValue(item)))
      .filter((item) => item !== undefined && item !== '');
    return items.length > 0 ? items : undefined;
  }
  if (isPlainObject(v)) {
    const nested = cleanProperties(v);
    return Object.keys(nested).length > 0 ? nested : undefined;
  }
  return v;
}

function cleanProperties(props: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(props)) {
    const key = k.trim();
    if (!key) continue;
    const cleaned = cleanValue(v);
    if (cleaned !== undefined) out[key] = cleaned;
  }
  return out;
}

function appendYamlEntry(lines: string[], key: string, value: unknown, indent: number): void {
  const pad = ' '.repeat(indent);
  if (Array.isArray(value)) {
    lines.push(`${pad}${key}:`);
    appendYamlArrayItems(lines, value, indent + 2);
  } else if (isPlainObject(value)) {
    lines.push(`${pad}${key}:`);
    for (const [ck, cv] of Object.entries(value)) {
      appendYamlEntry(lines, ck, cv, indent + 2);
    }
  } else {
    lines.push(`${pad}${key}: ${formatYamlScalar(value)}`);
  }
}

function appendYamlArrayItems(lines: string[], items: unknown[], indent: number): void {
  const pad = ' '.repeat(indent);
  for (const item of items) {
    if (Array.isArray(item)) {
      lines.push(`${pad}-`);
      appendYamlArrayItems(lines, item, indent + 2);
    } else if (isPlainObject(item)) {
      const entries = Object.entries(item);
      if (entries.length === 0) {
        lines.push(`${pad}- {}`);
      } else {
        const [firstKey, firstVal] = entries[0];
        if (Array.isArray(firstVal) || isPlainObject(firstVal)) {
          lines.push(`${pad}- ${firstKey}:`);
          if (Array.isArray(firstVal)) appendYamlArrayItems(lines, firstVal, indent + 4);
          else {
            for (const [nk, nv] of Object.entries(firstVal)) appendYamlEntry(lines, nk, nv, indent + 4);
          }
        } else {
          lines.push(`${pad}- ${firstKey}: ${formatYamlScalar(firstVal)}`);
        }
        for (let i = 1; i < entries.length; i++) {
          appendYamlEntry(lines, entries[i][0], entries[i][1], indent + 2);
        }
      }
    } else {
      lines.push(`${pad}- ${formatYamlScalar(item)}`);
    }
  }
}

/** Serialize draft frontmatter properties into a leading YAML block (empty string if no properties). */
export function serializeDraftFrontmatter(properties: Record<string, unknown>): string {
  const clean = cleanProperties(properties);
  const entries = Object.entries(clean);
  if (entries.length === 0) return '';
  const lines: string[] = ['---'];
  for (const [k, v] of entries) {
    appendYamlEntry(lines, k, v, 0);
  }
  lines.push('---', '');
  return lines.join('\n');
}

export function draftToRawMarkdown(properties: Record<string, unknown>, body: string): string {
  return `${serializeDraftFrontmatter(properties)}${body}`;
}

/**
 * Strip specific top-level keys (such as `title`, `created`, `updated`) from an existing raw YAML
 * frontmatter prefix while preserving comments, key ordering, and nested YAML structures verbatim.
 */
export function stripFrontmatterKeys(prefix: string, keysToDrop: readonly string[]): string {
  if (!prefix || keysToDrop.length === 0) return prefix;
  const drop = new Set(keysToDrop);
  const lines = prefix.split(/\r?\n/);
  const trailingNewline = prefix.endsWith('\n');
  if (trailingNewline && lines[lines.length - 1] === '') lines.pop();
  if (lines.length < 2 || lines[0].trim() !== '---') return prefix;

  const out: string[] = [lines[0]];
  let skippingBlock = false;
  let bodyLinesCount = 0;

  for (let i = 1; i < lines.length; i++) {
    const line = lines[i];
    const trimmed = line.trim();
    if (trimmed === '---' || trimmed === '...') {
      out.push(line);
      break;
    }
    const isTopLevel = line.length > 0 && !/^\s/.test(line) && !trimmed.startsWith('#');
    if (isTopLevel) {
      const m = /^([A-Za-z0-9_.-]+)\s*:/.exec(line);
      if (m && drop.has(m[1])) {
        skippingBlock = true;
        continue;
      }
      skippingBlock = false;
    } else if (skippingBlock) {
      // Skip indented continuation lines belonging to a dropped top-level key
      if (trimmed === '' || /^\s/.test(line)) continue;
      skippingBlock = false;
    }
    if (trimmed && !trimmed.startsWith('#')) bodyLinesCount++;
    out.push(line);
  }

  if (bodyLinesCount === 0) return '';
  return `${out.join('\n')}${trailingNewline ? '\n' : ''}`;
}

function unescapeDoubleQuotedYaml(inner: string): string {
  return inner.replace(/\\([\\nrt"])/g, (_, ch: string) => {
    if (ch === 'n') return '\n';
    if (ch === 'r') return '\r';
    if (ch === 't') return '\t';
    return ch;
  });
}

function parseYamlScalar(raw: string): unknown {
  const s = raw.trim();
  if (!s) return '';
  if (s === 'true') return true;
  if (s === 'false') return false;
  if (s === 'null' || s === '~') return null;
  if (
    (s.startsWith('"') && s.endsWith('"') && s.length >= 2) ||
    (s.startsWith("'") && s.endsWith("'") && s.length >= 2)
  ) {
    const inner = s.slice(1, -1);
    return s[0] === '"' ? unescapeDoubleQuotedYaml(inner) : inner.replace(/''/g, "'");
  }
  if (s.startsWith('[') && s.endsWith(']')) {
    const inner = s.slice(1, -1).trim();
    if (!inner) return [];
    return inner
      .split(',')
      .map((part) => parseYamlScalar(part))
      .filter((x) => x !== '' && x !== null);
  }
  return s;
}

/** Lightweight parser for YAML frontmatter edited in Source mode on an unsaved draft. */
export function parseDraftFrontmatter(prefix: string): Record<string, unknown> {
  if (!prefix) return {};
  const lines = prefix.split(/\r?\n/);
  const out: Record<string, unknown> = {};
  let currentListKey: string | null = null;

  for (let i = 1; i < lines.length; i++) {
    const line = lines[i];
    const trimmed = line.trim();
    if (trimmed === '---' || trimmed === '...') break;
    if (!trimmed || trimmed.startsWith('#')) continue;

    const listMatch = /^\s+-\s+(.*)$/.exec(line);
    if (listMatch && currentListKey) {
      const val = parseYamlScalar(listMatch[1]);
      const arr = Array.isArray(out[currentListKey]) ? (out[currentListKey] as unknown[]) : [];
      if (val !== '' && val !== null) arr.push(val);
      out[currentListKey] = arr;
      continue;
    }

    // Ignore indented nested-object lines after top-level keys rather than misparsing them as top-level
    if (/^\s/.test(line)) continue;

    currentListKey = null;
    const kv = /^([A-Za-z0-9_.-]+)\s*:\s*(.*)$/.exec(line);
    if (!kv) continue;
    const key = kv[1];
    const valStr = kv[2].trim();
    if (!valStr) {
      out[key] = [];
      currentListKey = key;
    } else {
      const parsed = parseYamlScalar(valStr);
      if (parsed !== null && parsed !== '') out[key] = parsed;
    }
  }
  return cleanProperties(out);
}

/**
 * Apply an editor raw-markdown update to a draft.
 * Pass `preserveFrontmatterBoundary: true` for Live WYSIWYG / Read edits so user-typed `---` horizontal
 * rules inside a frontmatter-less body are NEVER misclassified as YAML frontmatter.
 */
export function patchDraftFromRaw(
  draft: NoteDraft,
  nextRaw: string,
  opts?: { preserveFrontmatterBoundary?: boolean },
): NoteDraft {
  if (nextRaw === draft.raw) return draft;
  if (opts?.preserveFrontmatterBoundary && nextRaw.startsWith(draft.frontmatterPrefix)) {
    const body = nextRaw.slice(draft.frontmatterPrefix.length);
    return {
      ...draft,
      raw: nextRaw,
      body,
      dirty: true,
      updatedAt: Date.now(),
    };
  }
  const nextFm = splitFrontmatter(nextRaw);
  const nextProps =
    nextFm.prefix !== draft.frontmatterPrefix ? parseDraftFrontmatter(nextFm.prefix) : draft.properties;
  return {
    ...draft,
    frontmatterPrefix: nextFm.prefix,
    raw: nextRaw,
    body: nextFm.body,
    properties: nextProps,
    dirty: true,
    updatedAt: Date.now(),
  };
}

/** Apply a PropertiesPanel patch to a draft, keeping `frontmatterPrefix` and `raw` synchronized. */
export function patchDraftProperties(draft: NoteDraft, patch: Record<string, unknown>): NoteDraft {
  const merged: Record<string, unknown> = { ...draft.properties };
  for (const [k, v] of Object.entries(patch)) {
    if (v === null || v === undefined || v === '' || (Array.isArray(v) && v.length === 0)) {
      delete merged[k];
    } else {
      merged[k] = v;
    }
  }
  const nextProps = cleanProperties(merged);
  const nextPrefix = serializeDraftFrontmatter(nextProps);
  const nextRaw = `${nextPrefix}${draft.body}`;
  return {
    ...draft,
    frontmatterPrefix: nextPrefix,
    properties: nextProps,
    raw: nextRaw,
    dirty: true,
    updatedAt: Date.now(),
  };
}

/** Toggle a Markdown task list checkbox in-memory (used by Read mode on an unsaved draft). */
export function toggleDraftCheckboxLine(draft: NoteDraft, lineNumber1Based: number, checked: boolean): NoteDraft {
  const lines = draft.raw.split('\n');
  const idx = lineNumber1Based - 1;
  if (idx < 0 || idx >= lines.length) return draft;
  const line = lines[idx];
  const nextLine = line.replace(
    /^(\s*(?:>\s*)*(?:[-*+]|\d+[.)])\s+\[)[ xX](\])/,
    `$1${checked ? 'x' : ' '}$2`,
  );
  if (nextLine === line) return draft;
  lines[idx] = nextLine;
  return patchDraftFromRaw(draft, lines.join('\n'), { preserveFrontmatterBoundary: true });
}

/** Display title shown on the tab strip and breadcrumb while the draft is unsaved. */
export function deriveDraftTabTitle(draft: Pick<NoteDraft, 'title' | 'seq'>, untitledPrefix: string): string {
  const clean = draft.title.replace(/\r?\n/g, ' ').trim();
  if (clean) return clean;
  return `${untitledPrefix} ${draft.seq}`;
}

/**
 * Derive a smart default filename suggestion when the user clicks Save on a draft whose inline title is empty:
 * prefers the first meaningful non-empty body line (stripped of Markdown punctuation), falling back to `${fallback} ${seq}`.
 */
export function deriveDraftDefaultSaveTitle(
  draft: Pick<NoteDraft, 'title' | 'body' | 'seq'>,
  untitledFallback: string,
): string {
  const explicit = draft.title.replace(/\r?\n/g, ' ').trim();
  if (explicit) return explicit;
  for (const rawLine of draft.body.split(/\r?\n/)) {
    const cleaned = rawLine
      .trim()
      .replace(/^#+\s+/, '')
      .replace(/^>\s*(?:\[![A-Z]+\]\s*)?/, '')
      .replace(/^(?:[-*+]|\d+[.)])\s+(?:\[[ xX]\]\s+)?/, '')
      .replace(/[*_`~]/g, '')
      .replace(/[\\/:*?"<>|]+/g, '-')
      .replace(/^\.+/, '')
      .trim();
    if (cleaned) {
      return cleaned.slice(0, 60).trim();
    }
  }
  return `${untitledFallback} ${draft.seq}`;
}

const VALID_STATUSES = new Set<string>(['todo', 'in_progress', 'in_review', 'done', 'archived']);
const VALID_PRIORITIES = new Set<string>(['low', 'medium', 'high']);

/** Synthesize a `NoteDetail` object from an in-memory `NoteDraft` so `NoteDocumentPane`, `NoteEditor`, and `PropertiesPanel` render identically to saved notes. */
export function buildVirtualDraftDetail(draft: NoteDraft): NoteDetail {
  const prefixLines = draft.frontmatterPrefix
    ? draft.frontmatterPrefix.replace(/\r?\n$/, '').split(/\r?\n/).length
    : 0;
  const headings = extractNoteHeadings(draft.body);
  const outline: OutlineHeading[] = headings.map((h) => ({
    level: h.level,
    text: h.text,
    line: h.line + prefixLines,
  }));

  const rawTags = draft.properties.tags;
  const tags: string[] = Array.isArray(rawTags)
    ? rawTags.map((x) => String(x).replace(/^#/, '').trim()).filter(Boolean)
    : typeof rawTags === 'string'
      ? rawTags
          .split(/[,\s]+/)
          .map((x) => x.replace(/^#/, '').trim())
          .filter(Boolean)
      : [];

  let checksDone = 0;
  let checksTotal = 0;
  for (const line of draft.body.split(/\r?\n/)) {
    const m = /^\s*(?:[-*+]|\d+[.)])\s+\[([ xX])\]\s+/.exec(line);
    if (m) {
      checksTotal++;
      if (m[1].toLowerCase() === 'x') checksDone++;
    }
  }

  const rawStatus = typeof draft.properties.status === 'string' ? draft.properties.status : undefined;
  const rawPriority = typeof draft.properties.priority === 'string' ? draft.properties.priority : undefined;

  return {
    meta: {
      vaultId: draft.vaultId,
      path: draft.id,
      folder: draft.folder,
      title: draft.title,
      excerpt: '',
      status: rawStatus && VALID_STATUSES.has(rawStatus) ? (rawStatus as NoteStatus) : undefined,
      priority: rawPriority && VALID_PRIORITIES.has(rawPriority) ? (rawPriority as NotePriority) : undefined,
      project: typeof draft.properties.project === 'string' ? draft.properties.project : undefined,
      due: typeof draft.properties.due === 'string' ? draft.properties.due : undefined,
      pinned: Boolean(draft.properties.pinned),
      tags,
      checksDone,
      checksTotal,
      createdAt: draft.createdAt,
      updatedAt: draft.updatedAt,
      sizeBytes: draft.raw.length,
      etag: 'draft',
      sessions: [],
      inTrash: false,
    },
    raw: draft.raw,
    body: draft.body,
    properties: draft.properties,
    outline,
    outlinks: [],
    backlinks: [],
    unlinkedMentions: [],
    frontmatterLines: prefixLines,
  };
}

// ---- Module-level reactive store (survives Notes <-> Chat view switches) ----

const draftsById = new Map<string, NoteDraft>();
const rememberedDraftByVault = new Map<string, string>();
let draftSeq = 0;
let storeVersion = 0;
const listeners = new Set<() => void>();

function emitDraftStore() {
  storeVersion++;
  listeners.forEach((cb) => cb());
}

function vaultKey(src: string, vaultId: string): string {
  return `${src}::${vaultId}`;
}

export function createDraft(opts: {
  src: string;
  vaultId: string;
  folder?: string;
  title?: string;
  body?: string;
  properties?: Record<string, unknown>;
  /** Optional raw YAML frontmatter prefix preserved verbatim (e.g. from a vault template) */
  frontmatterPrefix?: string;
}): NoteDraft {
  const seq = ++draftSeq;
  const id = `${DRAFT_PATH_PREFIX}${seq}`;
  const now = Date.now();
  const properties = cleanProperties(opts.properties ?? {});
  const body = opts.body ?? '';
  const frontmatterPrefix =
    opts.frontmatterPrefix && opts.frontmatterPrefix.length > 0
      ? opts.frontmatterPrefix
      : serializeDraftFrontmatter(properties);
  const raw = `${frontmatterPrefix}${body}`;
  const draft: NoteDraft = {
    id,
    src: opts.src,
    vaultId: opts.vaultId,
    folder: (opts.folder ?? '').replace(/\\/g, '/').replace(/^\/+|\/+$/g, ''),
    title: opts.title ?? '',
    frontmatterPrefix,
    body,
    properties,
    raw,
    seq,
    dirty: false,
    createdAt: now,
    updatedAt: now,
  };
  draftsById.set(id, draft);
  emitDraftStore();
  return draft;
}

export function getDraft(id: string | null | undefined): NoteDraft | null {
  if (!id || !isDraftNotePath(id)) return null;
  return draftsById.get(id) ?? null;
}

export function listDraftsForVault(src: string, vaultId: string): NoteDraft[] {
  const out: NoteDraft[] = [];
  for (const d of draftsById.values()) {
    if (d.src === src && d.vaultId === vaultId) out.push(d);
  }
  return out;
}

export function updateDraft(id: string, updater: (cur: NoteDraft) => NoteDraft): NoteDraft | null {
  const cur = draftsById.get(id);
  if (!cur) return null;
  const next = updater(cur);
  if (next === cur) return cur;
  draftsById.set(id, next);
  emitDraftStore();
  return next;
}

export function removeDraft(id: string): void {
  const cur = draftsById.get(id);
  if (!cur) return;
  draftsById.delete(id);
  const vk = vaultKey(cur.src, cur.vaultId);
  if (rememberedDraftByVault.get(vk) === id) {
    rememberedDraftByVault.delete(vk);
  }
  emitDraftStore();
}

export function setRememberedDraftPath(src: string, vaultId: string, path: string | null): void {
  const vk = vaultKey(src, vaultId);
  if (path && isDraftNotePath(path) && draftsById.has(path)) {
    rememberedDraftByVault.set(vk, path);
  } else {
    rememberedDraftByVault.delete(vk);
  }
}

export function getRememberedDraftPath(src: string, vaultId: string): string | null {
  const id = rememberedDraftByVault.get(vaultKey(src, vaultId)) ?? null;
  return id && draftsById.has(id) ? id : null;
}

export function subscribeDrafts(cb: () => void): () => void {
  listeners.add(cb);
  return () => listeners.delete(cb);
}

export function getDraftStoreVersion(): number {
  return storeVersion;
}

export function resetDraftStoreForTests(): void {
  draftsById.clear();
  rememberedDraftByVault.clear();
  draftSeq = 0;
  emitDraftStore();
}
