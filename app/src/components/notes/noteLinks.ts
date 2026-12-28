// Shared Obsidian-compatible wikilink, alias, and anchor (`#Heading`, `#^block-id`) resolution helpers.
// Used consistently across NotesView, NoteTabPane, RichNoteEditor, WikilinkPreview, and NoteQuickSwitcher.

import type { NoteBlock, NoteMeta, OutlinkRef, OutlineHeading } from '../../notes';

export interface ParsedWikilinkTarget {
  pageTarget: string;
  heading?: string;
  blockId?: string;
}

export interface NoteJumpRequest {
  line?: number;
  heading?: string;
  blockId?: string;
  seq: number;
}

/** Parse `Page#Heading`, `Page#^block-id`, `#Heading`, or `#^block-id` cleanly. */
export function parseWikilinkTarget(raw: string): ParsedWikilinkTarget {
  const trimmed = raw.trim();
  const hashIdx = trimmed.indexOf('#');
  if (hashIdx < 0) {
    return { pageTarget: trimmed };
  }
  const pageTarget = trimmed.slice(0, hashIdx).trim();
  const frag = trimmed.slice(hashIdx + 1).trim();
  if (!frag) return { pageTarget };
  if (frag.startsWith('^')) {
    const bid = frag.slice(1).trim();
    return bid ? { pageTarget, blockId: bid } : { pageTarget };
  }
  return { pageTarget, heading: frag };
}

function stripExtLower(s: string): string {
  return s.toLowerCase().replace(/\.(md|ipynb|html?|canvas)$/i, '');
}

/** Resolve a page target (path, title, alias, or suffix) against known outlinks and vault note list. */
export function resolveNoteMetaByTarget(
  pageTarget: string,
  allNotes: readonly NoteMeta[],
  outlinks?: readonly OutlinkRef[],
): NoteMeta | null {
  const raw = pageTarget.trim().replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
  if (!raw) return null;
  const clean = raw.toLowerCase();
  const cleanStem = stripExtLower(clean);

  // 1. Authoritative backend-resolved outlink match
  if (outlinks?.length) {
    const ol = outlinks.find((o) => {
      if (!o.resolvedPath) return false;
      const ot = o.target.split('#')[0].trim().replace(/\\/g, '/').toLowerCase();
      return ot === clean || stripExtLower(ot) === cleanStem;
    });
    if (ol?.resolvedPath) {
      const hit = allNotes.find((n) => !n.inTrash && n.path.toLowerCase() === ol.resolvedPath!.toLowerCase());
      if (hit) return hit;
    }
  }

  const active = allNotes.filter((n) => !n.inTrash);
  const hasExplicitExt = /\.(md|ipynb|html?|canvas)$/i.test(clean);
  // 2. Exact path match (check full path with extension before stem-stripped path)
  const byExactPath = active.find((n) => n.path.toLowerCase() === clean);
  if (byExactPath) return byExactPath;
  if (!hasExplicitExt) {
    const byStemPath = active.find((n) => stripExtLower(n.path) === cleanStem);
    if (byStemPath) return byStemPath;
  }

  if (!clean.includes('/')) {
    // 3. Exact title match (prefer shortest path)
    const byTitle = active
      .filter((n) => n.title.toLowerCase() === cleanStem)
      .sort((a, b) => a.path.split('/').length - b.path.split('/').length || a.path.length - b.path.length)[0];
    if (byTitle) return byTitle;
  }

  // 4. Frontmatter alias match (supports aliases with `/` such as `CI/CD` or `UI/UX`)
  const byAlias = active
    .filter((n) => (n.aliases ?? []).some((a) => a.trim().toLowerCase() === clean))
    .sort((a, b) => a.path.split('/').length - b.path.split('/').length || a.path.length - b.path.length)[0];
  if (byAlias) return byAlias;

  // 5. Path suffix match
  const suffix = `/${hasExplicitExt ? clean : cleanStem}`;
  const bySuffix = active
    .filter((n) => (hasExplicitExt ? n.path.toLowerCase().endsWith(suffix) : stripExtLower(n.path).endsWith(suffix)))
    .sort((a, b) => a.path.length - b.path.length)[0];
  return bySuffix ?? null;
}

/** Check whether a wikilink target resolves to an existing note or same-page anchor. */
export function isWikilinkResolved(
  rawTarget: string,
  allNotes: readonly NoteMeta[],
  outlinks?: readonly OutlinkRef[],
): boolean {
  const parsed = parseWikilinkTarget(rawTarget);
  if (!parsed.pageTarget) {
    return Boolean(parsed.heading || parsed.blockId);
  }
  return resolveNoteMetaByTarget(parsed.pageTarget, allNotes, outlinks) !== null;
}

function normHeading(s: string): string {
  return s.trim().replace(/\s+/g, ' ').toLowerCase();
}

function slugHeading(s: string): string {
  return s
    .trim()
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s-]/gu, '')
    .replace(/\s+/g, '-')
    .replace(/-+/g, '-');
}

/** Resolve a `#Heading` or `#^block-id` anchor to a 1-based file line number. */
export function resolveNoteAnchorLine(
  anchor: { heading?: string; blockId?: string },
  outline: readonly OutlineHeading[],
  blocks?: readonly NoteBlock[],
): number | null {
  if (anchor.blockId && blocks?.length) {
    const bid = anchor.blockId.trim().toLowerCase();
    const hit = blocks.find((b) => b.id.toLowerCase() === bid);
    if (hit) return hit.startLine;
  }
  if (anchor.heading) {
    const wanted = normHeading(anchor.heading);
    const wantedSlug = slugHeading(anchor.heading);
    const exact = outline.find((h) => normHeading(h.text) === wanted);
    if (exact) return exact.line;
    const bySlug = outline.find((h) => slugHeading(h.text) === wantedSlug);
    if (bySlug) return bySlug.line;
    const partial = outline.find((h) => normHeading(h.text).includes(wanted));
    if (partial) return partial.line;
  }
  return null;
}

/** Format a wikilink replacement preserving matched alias display text (`[[Title|Alias]]` vs `[[Title]]`). */
export function formatWikilinkForTerm(targetTitle: string, matchedTerm?: string | null): string {
  const cleanTitle = targetTitle.trim();
  const cleanTerm = matchedTerm?.trim();
  if (cleanTerm && cleanTerm.toLowerCase() !== cleanTitle.toLowerCase()) {
    return `[[${cleanTitle}|${cleanTerm}]]`;
  }
  return `[[${cleanTitle}]]`;
}

/** Replace one plain-text occurrence of `term` on a line (outside code spans and links) with `replacement`. */
export function replacePlainTermInLine(line: string, term: string, replacement: string): string | null {
  const needle = term.trim();
  if (!needle) return null;
  const masked = new Array<boolean>(line.length).fill(false);
  let i = 0;
  while (i < line.length) {
    if (line[i] === '`') {
      const start = i;
      i++;
      while (i < line.length && line[i] !== '`') i++;
      const end = Math.min(line.length, i + 1);
      for (let k = start; k < end; k++) masked[k] = true;
      i = end;
      continue;
    }
    if (line[i] === '[' && line[i + 1] === '[') {
      const close = line.indexOf(']]', i + 2);
      if (close >= 0) {
        const end = close + 2;
        for (let k = i; k < end; k++) masked[k] = true;
        i = end;
        continue;
      }
    }
    if (line[i] === '[' || (line[i] === '!' && line[i + 1] === '[')) {
      const open = line[i] === '!' ? i + 1 : i;
      const cb = line.indexOf(']', open + 1);
      if (cb >= 0 && line[cb + 1] === '(') {
        const cp = line.indexOf(')', cb + 2);
        if (cp >= 0) {
          for (let k = i; k <= cp; k++) masked[k] = true;
          i = cp + 1;
          continue;
        }
      }
    }
    i++;
  }

  const lowerLine = line.toLowerCase();
  const lowerNeedle = needle.toLowerCase();
  const asciiBoundary = /^[\x00-\x7f]+$/.test(lowerNeedle);
  let from = 0;
  while (from <= lowerLine.length - lowerNeedle.length) {
    const pos = lowerLine.indexOf(lowerNeedle, from);
    if (pos < 0) break;
    const end = pos + lowerNeedle.length;
    let insideMasked = false;
    for (let k = pos; k < end; k++) {
      if (masked[k]) {
        insideMasked = true;
        break;
      }
    }
    if (!insideMasked) {
      if (!asciiBoundary) {
        return line.slice(0, pos) + replacement + line.slice(end);
      }
      const leftOk = pos === 0 || !/[a-zA-Z0-9]/.test(line[pos - 1]);
      const rightOk = end >= line.length || !/[a-zA-Z0-9]/.test(line[end]);
      if (leftOk && rightOk) {
        return line.slice(0, pos) + replacement + line.slice(end);
      }
    }
    from = pos + 1;
  }
  return null;
}

/** Extract a display label for a wikilink, rendering `Target#Heading` as `Target › #Heading` when no alias is set. */
export function formatWikilinkDisplay(target: string, alias?: string | null): string {
  const cleanAlias = alias?.trim();
  if (cleanAlias) return cleanAlias;
  const parsed = parseWikilinkTarget(target);
  if (!parsed.pageTarget) {
    if (parsed.blockId) return `^${parsed.blockId}`;
    if (parsed.heading) return `#${parsed.heading}`;
    return target;
  }
  if (parsed.blockId) return `${parsed.pageTarget} › ^${parsed.blockId}`;
  if (parsed.heading) return `${parsed.pageTarget} › #${parsed.heading}`;
  return parsed.pageTarget;
}
