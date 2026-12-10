// Pure frontmatter splitter and Myers line-diff hunk engine for Notes AI inline diff review.

import { diffLines } from 'diff';

export interface SplitFrontmatter {
  /** Exact leading YAML frontmatter block including closing `---` and trailing newline (empty if none). */
  prefix: string;
  /** Markdown body text after frontmatter. */
  body: string;
  /** Number of lines in `prefix` (0 if no frontmatter). */
  prefixLines: number;
}

/**
 * Validate that text between two `---` lines looks like YAML frontmatter mappings/comments
 * rather than Markdown prose between horizontal rules (kept in sync with `crates/notes/src/markdown.rs`).
 */
function looksLikeYamlFrontmatter(yamlBlock: string): boolean {
  if (yamlBlock.trim().length === 0) return false;
  let hasMapping = false;
  let inBlockScalar = false;
  for (const rawLine of yamlBlock.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const indented = rawLine.startsWith(' ') || rawLine.startsWith('\t');
    if (inBlockScalar) {
      if (indented) continue;
      inBlockScalar = false;
    }
    if (indented) {
      if (!hasMapping) return false;
      continue;
    }
    if (trimmed.startsWith('- ') || trimmed === '-') {
      if (!hasMapping) return false;
      continue;
    }
    const colon = trimmed.indexOf(':');
    if (colon <= 0) return false;
    const key = trimmed.slice(0, colon).trim();
    const after = trimmed.slice(colon + 1);
    const validKey =
      key.length > 0 &&
      ((key.startsWith('"') && key.endsWith('"')) ||
        (key.startsWith("'") && key.endsWith("'")) ||
        !/[\s:#[\]{},&*!|>'"%@`]/.test(key));
    const validSep = after.length === 0 || after.startsWith(' ') || after.startsWith('\t');
    if (!validKey || !validSep) return false;
    hasMapping = true;
    const valTrim = after.trim();
    if (valTrim === '|' || valTrim === '|-' || valTrim === '|+' || valTrim === '>' || valTrim === '>-' || valTrim === '>+') {
      inBlockScalar = true;
    }
  }
  return hasMapping;
}

/** Losslessly split leading YAML frontmatter from Markdown body without altering line endings. */
export function splitFrontmatter(raw: string): SplitFrontmatter {
  const bom = raw.startsWith('\uFEFF') ? '\uFEFF' : '';
  const content = bom ? raw.slice(1) : raw;
  const open = /^---[ \t]*\r?\n/.exec(content);
  if (!open) {
    return { prefix: '', body: raw, prefixLines: 0 };
  }
  const rest = content.slice(open[0].length);
  // Handle empty frontmatter `---\n---`
  const emptyClose = /^(?:---|\.\.\.)[ \t]*(?:\r?\n|$)/.exec(rest);
  if (emptyClose) {
    const prefix = bom + open[0] + emptyClose[0];
    const body = raw.slice(prefix.length);
    const prefixLines = prefix.replace(/\r?\n$/, '').split(/\r?\n/).length;
    return { prefix, body, prefixLines };
  }
  const m = /^([\s\S]*?)\r?\n(?:---|\.\.\.)[ \t]*(?:\r?\n|$)/.exec(rest);
  if (!m || !looksLikeYamlFrontmatter(m[1])) {
    return { prefix: '', body: raw, prefixLines: 0 };
  }
  const prefix = bom + open[0] + m[0];
  const body = raw.slice(prefix.length);
  const prefixLines = prefix.replace(/\r?\n$/, '').split(/\r?\n/).length;
  return { prefix, body, prefixLines };
}

export interface SplitLiveDoc {
  /** Exact leading YAML + optional leading `# H1` prefix hidden from the Live Preview body editor. */
  prefix: string;
  /** Markdown body text shown inside Live Preview / Read canvas after YAML and promoted `# H1`. */
  body: string;
  /** Number of lines in `prefix` before `body` starts. */
  prefixLines: number;
  /** True when a leading `# H1` line was promoted to the top page title above PropertiesPanel. */
  hasLeadingH1: boolean;
}

/**
 * Losslessly split YAML frontmatter and an optional leading `# H1` line (already displayed as the top
 * canvas H1 above PropertiesPanel) so Live Preview and Read modes never duplicate the note title.
 * When `promoteLeadingH1` is false, only YAML frontmatter is split off so newly typed `# H1` lines stay in the body.
 */
export function splitLiveDoc(raw: string, promoteLeadingH1 = true): SplitLiveDoc {
  const fm = splitFrontmatter(raw);
  if (!promoteLeadingH1) {
    return { prefix: fm.prefix, body: fm.body, prefixLines: fm.prefixLines, hasLeadingH1: false };
  }
  const h1 = /^([ \t]*\r?\n)*(# [^\r\n]+(?:\r?\n[ \t]*\r?\n|\r?\n|$))/.exec(fm.body);
  if (!h1) {
    return { prefix: fm.prefix, body: fm.body, prefixLines: fm.prefixLines, hasLeadingH1: false };
  }
  const h1Block = h1[0];
  const prefix = fm.prefix + h1Block;
  const body = fm.body.slice(h1Block.length);
  const h1Lines = h1Block.replace(/\r?\n$/, '').split(/\r?\n/).length;
  return {
    prefix,
    body,
    prefixLines: fm.prefixLines + h1Lines,
    hasLeadingH1: true,
  };
}

/**
 * Combine newly persisted YAML frontmatter from `patchedRaw` with a newer in-flight draft body `latestRaw`.
 * Pass `oldFmPrefix` (the frontmatter prefix present before the property save started) so user-typed `---`
 * lines in a previously frontmatter-less draft are never misclassified as YAML frontmatter.
 */
export function mergeFrontmatterWithBody(patchedRaw: string, latestRaw: string, oldFmPrefix?: string): string {
  const newFm = splitFrontmatter(patchedRaw).prefix;
  const latestBody =
    oldFmPrefix !== undefined && latestRaw.startsWith(oldFmPrefix)
      ? latestRaw.slice(oldFmPrefix.length)
      : splitFrontmatter(latestRaw).body;
  return `${newFm}${latestBody}`;
}

export interface NoteDiffHunk {
  id: string;
  /** 1-based line range in the body (excluding frontmatter). */
  startLine: number;
  endLine: number;
  removed: string[];
  added: string[];
  /** Internal segment index in the diffLines output for selective accept/reject. */
  segStart: number;
  segEnd: number;
}

export interface NoteDiffSummary {
  hunks: NoteDiffHunk[];
  totalAdded: number;
  totalRemoved: number;
  frontmatterChanged: boolean;
}

function splitNonEmptyTail(value: string): string[] {
  const parts = value.split(/\r?\n/);
  if (parts.length > 1 && parts[parts.length - 1] === '') {
    parts.pop();
  }
  return parts;
}

/** Compute structured line-level diff hunks between current disk raw and AI-proposed raw. */
export function computeNoteDiff(currentRaw: string, proposedRaw: string): NoteDiffSummary {
  const cur = splitFrontmatter(currentRaw);
  const prop = splitFrontmatter(proposedRaw);
  const frontmatterChanged = cur.prefix !== prop.prefix;

  const parts = diffLines(cur.body, prop.body);
  const hunks: NoteDiffHunk[] = [];
  let totalAdded = 0;
  let totalRemoved = 0;
  let curLine = 1;
  let i = 0;

  while (i < parts.length) {
    const p = parts[i];
    if (!p.added && !p.removed) {
      curLine += splitNonEmptyTail(p.value).length;
      i++;
      continue;
    }
    const segStart = i;
    const startLine = curLine;
    const removed: string[] = [];
    const added: string[] = [];
    while (i < parts.length && (parts[i].added || parts[i].removed)) {
      const lines = splitNonEmptyTail(parts[i].value);
      if (parts[i].removed) {
        removed.push(...lines);
        curLine += lines.length;
      } else if (parts[i].added) {
        added.push(...lines);
      }
      i++;
    }
    totalAdded += added.length;
    totalRemoved += removed.length;
    hunks.push({
      id: `h-${segStart}-${startLine}`,
      startLine,
      endLine: Math.max(startLine, startLine + Math.max(removed.length, added.length) - 1),
      removed,
      added,
      segStart,
      segEnd: i,
    });
  }

  return { hunks, totalAdded, totalRemoved, frontmatterChanged };
}

/**
 * Apply ONLY one selected hunk from `proposedRaw` onto `currentRaw`.
 * Returns the new `currentRaw` (leaving other hunks untouched so remaining hunks stay reviewable).
 */
export function applySingleDiffHunk(currentRaw: string, proposedRaw: string, hunkId: string): string {
  const cur = splitFrontmatter(currentRaw);
  const prop = splitFrontmatter(proposedRaw);
  const summary = computeNoteDiff(currentRaw, proposedRaw);
  const target = summary.hunks.find((h) => h.id === hunkId);
  if (!target) return currentRaw;

  const parts = diffLines(cur.body, prop.body);
  let outBody = '';
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    const inTarget = i >= target.segStart && i < target.segEnd;
    if (inTarget) {
      if (!p.removed) outBody += p.value;
    } else {
      if (!p.added) outBody += p.value;
    }
  }
  return cur.prefix + outBody;
}

/**
 * Reject ONLY one selected hunk inside `proposedRaw` (replacing that hunk back with `currentRaw`'s lines).
 */
export function rejectSingleDiffHunk(currentRaw: string, proposedRaw: string, hunkId: string): string {
  const cur = splitFrontmatter(currentRaw);
  const prop = splitFrontmatter(proposedRaw);
  const summary = computeNoteDiff(currentRaw, proposedRaw);
  const target = summary.hunks.find((h) => h.id === hunkId);
  if (!target) return proposedRaw;

  const parts = diffLines(cur.body, prop.body);
  let outBody = '';
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    const inTarget = i >= target.segStart && i < target.segEnd;
    if (inTarget) {
      if (!p.added) outBody += p.value;
    } else {
      if (!p.removed) outBody += p.value;
    }
  }
  return prop.prefix + outBody;
}
