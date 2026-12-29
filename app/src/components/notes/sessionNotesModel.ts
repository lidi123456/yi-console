// Pure data helpers for the Master-Detail Session Notes workbench modal:
// format classification, leading duplicate H1 stripping, interactive checklist extraction,
// and multi-note filtering/grouping/vault-suggestions.

import type { NoteMeta, NoteSessionLink } from '../../notes';

export type SessionNoteKind = 'markdown' | 'notebook' | 'html' | 'canvas';
export type SessionNoteFilterKind = 'all' | SessionNoteKind;

export interface LinkedSessionNoteEntry {
  link: NoteSessionLink;
  note: NoteMeta | null;
}

export interface ChecklistItem {
  line: number;
  checked: boolean;
  text: string;
}

export function isNotebookPath(path: string | undefined): boolean {
  return Boolean(path && /\.ipynb$/i.test(path.trim()));
}

export function isHtmlPath(path: string | undefined): boolean {
  return Boolean(path && /\.html?$/i.test(path.trim()));
}

export function isCanvasPath(path: string | undefined): boolean {
  return Boolean(path && /\.canvas$/i.test(path.trim()));
}

export function sessionNoteKind(
  meta: Pick<NoteMeta, 'docKind' | 'path'> | null | undefined,
  fallbackPath?: string,
): SessionNoteKind {
  const p = meta?.path ?? fallbackPath;
  if (meta?.docKind === 'notebook' || isNotebookPath(p)) return 'notebook';
  if (meta?.docKind === 'html' || isHtmlPath(p)) return 'html';
  if (meta?.docKind === 'canvas' || isCanvasPath(p)) return 'canvas';
  return 'markdown';
}

export function sessionNoteLinkKey(vaultId: string, relPath: string): string {
  return `${vaultId}\0${relPath}`;
}

export function isArtifactRole(role: string | undefined): boolean {
  return (role ?? '').trim().toLowerCase() === 'artifact';
}

function normHeadingText(s: string): string {
  return s
    .replace(/[`*_~]/g, '')
    .replace(/\s+/g, ' ')
    .trim()
    .toLowerCase();
}

/**
 * Strips a leading Markdown `# H1` when it duplicates the note title already rendered
 * in the document header. If the H1 carries a parenthetical or separated suffix
 * (e.g. `# Title (v4 — Approved)`), preserves that suffix as a calm subtitle.
 */
export function stripDuplicateLeadingHeading(
  body: string,
  title: string,
): { displayBody: string; subtitle: string | null } {
  if (!body || !title.trim()) return { displayBody: body, subtitle: null };
  const lines = body.split(/\r?\n/);
  let firstIdx = 0;
  while (firstIdx < lines.length && lines[firstIdx].trim() === '') firstIdx++;
  if (firstIdx >= lines.length) return { displayBody: body, subtitle: null };

  const match = /^#\s+(.+?)\s*#*$/.exec(lines[firstIdx]);
  if (!match) return { displayBody: body, subtitle: null };

  const rawHeading = match[1].trim();
  const normHead = normHeadingText(rawHeading);
  const normTitle = normHeadingText(title);
  if (!normTitle || !normHead) return { displayBody: body, subtitle: null };

  const restLines = lines.slice(firstIdx + 1);
  while (restLines.length > 0 && restLines[0].trim() === '') restLines.shift();

  if (normHead === normTitle) {
    return { displayBody: restLines.join('\n'), subtitle: null };
  }

  if (normHead.startsWith(normTitle)) {
    // Recover the raw suffix after the matching title prefix.
    const rawTrimmed = rawHeading.replace(/^[`*_~]+/, '').trim();
    const rawTitleTrim = title.trim();
    let suffixRaw = '';
    if (rawTrimmed.toLowerCase().startsWith(rawTitleTrim.toLowerCase())) {
      suffixRaw = rawTrimmed.slice(rawTitleTrim.length).trim();
    } else {
      return { displayBody: body, subtitle: null };
    }
    if (!suffixRaw) {
      return { displayBody: restLines.join('\n'), subtitle: null };
    }
    // Accept ASCII/fullwidth parenthetical `(suffix)` or `-` / `:` separators.
    let subtitle: string | null = null;
    const paren = /^[(\uff08](.+)[)\uff09]$/.exec(suffixRaw);
    if (paren) {
      subtitle = paren[1].trim();
    } else if (/^(?:[-\u2013\u2014:|\u00b7]|\uff1a)\s*(.+)$/.test(suffixRaw)) {
      subtitle = suffixRaw.replace(/^(?:[-\u2013\u2014:|\u00b7]|\uff1a)\s*/, '').trim();
    }
    if (subtitle) {
      return { displayBody: restLines.join('\n'), subtitle };
    }
  }

  return { displayBody: body, subtitle: null };
}

function parseFenceMarker(trimmed: string): { ch: '`' | '~'; len: number } | null {
  const first = trimmed[0];
  if (first !== '`' && first !== '~') return null;
  let len = 0;
  while (len < trimmed.length && trimmed[len] === first) len++;
  return len >= 3 ? { ch: first, len } : null;
}

/**
 * Extracts Markdown task checkboxes outside fenced code blocks with 1-based physical line numbers.
 * Mirrors `crates/notes/src/markdown.rs::count_checks` (nested fence char/length matching + optional `>` blockquote prefixes).
 */
export function extractCheckboxes(body: string, frontmatterLines: number): ChecklistItem[] {
  const checkboxes: ChecklistItem[] = [];
  if (!body) return checkboxes;
  const bodyLines = body.split(/\r?\n/);
  let inFence = false;
  let fenceChar: '`' | '~' = '`';
  let fenceLen = 0;

  for (let i = 0; i < bodyLines.length; i++) {
    const trimmed = bodyLines[i].trimStart();
    const fence = parseFenceMarker(trimmed);
    if (fence) {
      if (!inFence) {
        inFence = true;
        fenceChar = fence.ch;
        fenceLen = fence.len;
        continue;
      } else if (fence.ch === fenceChar && fence.len >= fenceLen && trimmed.slice(fence.len).trim() === '') {
        inFence = false;
        continue;
      }
    }
    if (inFence) continue;
    const m = /^(?:[ \t]*>[ \t]*)*[ \t]*(?:[-*+]|\d+[.)])\s+\[([ xX])\]\s*(.*)$/.exec(bodyLines[i]);
    if (m) {
      checkboxes.push({
        line: frontmatterLines + i + 1,
        checked: m[1] === 'x' || m[1] === 'X',
        text: m[2],
      });
    }
  }
  return checkboxes;
}

export interface SessionNotesPartition {
  filteredLinked: LinkedSessionNoteEntry[];
  artifacts: LinkedSessionNoteEntry[];
  references: LinkedSessionNoteEntry[];
  showGroups: boolean;
  availableKinds: SessionNoteKind[];
  vaultMatches: NoteMeta[];
  recentSuggestions: NoteMeta[];
}

function matchesSearch(
  queryLow: string,
  title: string,
  path: string,
  aliases?: string[],
  tags?: string[],
): boolean {
  if (!queryLow) return true;
  if (title.toLowerCase().includes(queryLow)) return true;
  if (path.toLowerCase().includes(queryLow)) return true;
  if (aliases?.some((a) => a.toLowerCase().includes(queryLow))) return true;
  if (tags?.some((tg) => tg.toLowerCase().includes(queryLow))) return true;
  return false;
}

/**
 * Filters and groups linked notes plus computes vault search matches and single-note fallback suggestions.
 */
export function partitionSessionNotes(
  items: LinkedSessionNoteEntry[],
  vaultNotes: NoteMeta[],
  query: string,
  kindFilter: SessionNoteFilterKind,
  projectName?: string,
): SessionNotesPartition {
  const qLow = query.trim().toLowerCase();
  const linkedKeys = new Set(items.map((it) => sessionNoteLinkKey(it.link.vaultId, it.link.relPath)));

  const kindSet = new Set<SessionNoteKind>();
  for (const it of items) {
    kindSet.add(sessionNoteKind(it.note, it.link.relPath));
  }
  const kindOrder: SessionNoteKind[] = ['markdown', 'html', 'notebook', 'canvas'];
  const availableKinds = kindOrder.filter((k) => kindSet.has(k));

  const filteredLinked = items.filter((it) => {
    const kind = sessionNoteKind(it.note, it.link.relPath);
    if (!qLow && kindFilter !== 'all' && kind !== kindFilter) return false;
    const title = it.note?.title || it.link.relPath;
    return matchesSearch(qLow, title, it.link.relPath, it.note?.aliases, it.note?.tags);
  });

  const artifacts: LinkedSessionNoteEntry[] = [];
  const references: LinkedSessionNoteEntry[] = [];
  for (const it of filteredLinked) {
    if (isArtifactRole(it.link.role)) artifacts.push(it);
    else references.push(it);
  }
  const showGroups = artifacts.length > 0 && references.length > 0;

  const unlinkedVault = vaultNotes.filter(
    (n) => !n.inTrash && !linkedKeys.has(sessionNoteLinkKey(n.vaultId, n.path)),
  );

  const vaultMatches = qLow
    ? unlinkedVault
        .filter((n) => matchesSearch(qLow, n.title, n.path, n.aliases, n.tags))
        .slice(0, 12)
    : [];

  let recentSuggestions: NoteMeta[] = [];
  if (!qLow && items.length <= 1 && unlinkedVault.length > 0) {
    const projLow = (projectName ?? '').trim().toLowerCase();
    const sorted = [...unlinkedVault].sort((a, b) => {
      if (projLow) {
        const aMatch = (a.project ?? '').toLowerCase() === projLow || a.path.toLowerCase().includes(projLow) ? 1 : 0;
        const bMatch = (b.project ?? '').toLowerCase() === projLow || b.path.toLowerCase().includes(projLow) ? 1 : 0;
        if (aMatch !== bMatch) return bMatch - aMatch;
      }
      return (b.updatedAt ?? 0) - (a.updatedAt ?? 0);
    });
    recentSuggestions = sorted.slice(0, 3);
  }

  return {
    filteredLinked,
    artifacts,
    references,
    showGroups,
    availableKinds,
    vaultMatches,
    recentSuggestions,
  };
}
