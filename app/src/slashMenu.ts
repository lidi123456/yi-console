import { fuzzyScore } from './fuzzy.ts';
import type { IconName } from './components/Icon';
import type { SlashCommand, Snippet } from './types';
import type { WorktreeChoice } from './worktreePickerModel';

/** One entry rendered in a `/` or `@` composer popup menu. */
export interface SlashPopItem {
  key: string;
  label: string;
  desc?: string;
  searchExtra?: string;
  group: string;
  icon: IconName;
  apply: () => void;
}

/** Maximum number of entries rendered and keyboard-navigable in the portaled slash popup. */
export const MAX_SLASH_POPUP_ITEMS = 80;

/**
 * Display-only exclusion list for non-skill, non-console native tool commands on the New Session
 * page (session lifecycle commands that have no meaning before a session exists).
 * Never suppresses skills (`kind === 'skill'`), internal console commands (`kind === 'console'`),
 * or manually typed user input.
 */
export const PRE_SESSION_EXCLUDED_TOOL_COMMANDS: ReadonlySet<string> = new Set([
  'clear',
  'compact',
  'reset',
  'new',
  'exit',
  'quit',
  'resume',
  'rewind',
  'fork',
  'export',
  'rename',
]);

/**
 * Match a leading `/query` token from index 0 up to `caret` (never in the middle of text or on
 * subsequent lines, matching `Composer.tsx`).
 */
export function matchSlashTrigger(text: string, caret: number): string | null {
  const safeCaret = Math.max(0, Math.min(caret, text.length));
  const before = text.slice(0, safeCaret);
  const m = /^\/(\S*)$/.exec(before);
  return m ? m[1] : null;
}

/**
 * Compute text + caret when clicking the toolbar `/` button:
 * - Empty input or regular text (e.g. prefilled handoff prompt): prepends `/` at index 0 and
 *   places the caret at 1 so the menu opens while preserving existing text.
 * - Text already starting with `/...`: avoids duplicating `/` and places the caret at the end of
 *   the leading `/token` so the existing trigger reopens cleanly.
 */
export function computeSlashButtonText(text: string): { nextText: string; nextCaret: number } {
  const existing = /^\/(\S*)/.exec(text);
  if (existing) {
    return { nextText: text, nextCaret: existing[0].length };
  }
  return { nextText: '/' + text, nextCaret: 1 };
}

/**
 * Replace `trigger` immediately preceding `caret` with `replacement`.
 * Re-verifies that `text.slice(caret - trigger.length, caret) === trigger` so asynchronous edits
 * (e.g. file drops or IME flushes) cannot corrupt unrelated text. Pads one trailing space when
 * inserting non-whitespace directly before non-whitespace text (e.g. a snippet before a handoff
 * prompt).
 */
export function applySlashReplacement(
  text: string,
  caret: number,
  trigger: string,
  replacement: string,
): { nextText: string; nextCaret: number } | null {
  const start = caret - trigger.length;
  if (start < 0 || caret > text.length || text.slice(start, caret) !== trigger) {
    return null;
  }
  const after = text.slice(caret);
  const needsSpace =
    replacement.length > 0 &&
    !/\s$/.test(replacement) &&
    after.length > 0 &&
    !/^\s/.test(after);
  const inserted = needsSpace ? replacement + ' ' : replacement;
  const nextText = text.slice(0, start) + inserted + after;
  return { nextText, nextCaret: start + inserted.length };
}

/**
 * Matching for `/` commands: name prefix > word start in name > name contains > displayName >
 * description contains > name subsequence; descriptions aren't fuzzy-matched, or everything would match.
 */
export function cmdScore(label: string, desc: string, q: string, extra?: string): number {
  const name = label.toLowerCase();
  const query = q.toLowerCase();
  if (name.startsWith(query)) return 5000 - name.length;
  if (new RegExp(`[\\s:_-]${query.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}`).test(name)) {
    return 4000 - name.length;
  }
  const i = name.indexOf(query);
  if (i >= 0) return 3000 - i;
  if (extra) {
    const alt = extra.toLowerCase();
    if (alt.startsWith(query)) return 2500 - alt.length;
    const j = alt.indexOf(query);
    if (j >= 0) return 2000 - j;
  }
  if (desc.toLowerCase().includes(query)) return 1000;
  return query.length >= 2 && fuzzyScore(name, query) >= 0 ? 500 - name.length : -1;
}

/** Localized description lookup for Yi Console internal slash commands (`kind === 'console'`). */
export function consoleSlashDesc(
  c: SlashCommand,
  subagentDesc: string,
): string | undefined {
  const known: Record<string, string> = {
    subagent: subagentDesc,
  };
  return known[c.name.toLowerCase()] ?? c.description;
}

export interface BuildSlashMenuOptions {
  snippets: readonly Snippet[];
  builtin: readonly SlashPopItem[];
  commands: readonly SlashCommand[];
  query: string;
  labels: {
    snippets: string;
    toolCommands: string;
    skills: string;
    yiConsole?: string;
  };
  consoleDesc: (c: SlashCommand) => string | undefined;
  onApplySnippet: (snippet: Snippet) => void;
  onApplyCommand: (cmd: SlashCommand) => void;
  /** Optional lowercase tool command names excluded from the Tool Commands group (never affects skills or console commands). */
  excludeToolNames?: ReadonlySet<string>;
}

/**
 * Assemble, group, deduplicate, and rank `/` slash menu items consistently across both
 * `Composer.tsx` and `NewSession.tsx`.
 */
export function buildSlashMenuItems(opts: BuildSlashMenuOptions): SlashPopItem[] {
  const {
    snippets,
    builtin: rawBuiltin,
    commands,
    query,
    labels,
    consoleDesc,
    onApplySnippet,
    onApplyCommand,
    excludeToolNames,
  } = opts;
  const yiConsoleGroup = labels.yiConsole ?? 'Yi Console';
  const builtin = [...rawBuiltin];
  const builtinLower = new Set(builtin.map((b) => b.label.toLowerCase()));

  const snip: SlashPopItem[] = snippets.map((s, i) => ({
    key: `s-${i}`,
    label: s.name,
    desc: s.text.replace(/\s+/g, ' ').slice(0, 80),
    group: labels.snippets,
    icon: 'file',
    apply: () => onApplySnippet(s),
  }));

  const consoleRaw = commands.filter(
    (c) => c.kind === 'console' && !builtinLower.has(c.name.toLowerCase()),
  );
  const consoleCmds: SlashPopItem[] = consoleRaw.map((c) => ({
    key: `c-${c.name}`,
    label: c.name + (c.hint ? ` ${c.hint}` : ''),
    desc: consoleDesc(c),
    searchExtra: c.displayName,
    group: yiConsoleGroup,
    icon: 'bot',
    apply: () => onApplyCommand(c),
  }));
  if (consoleCmds.length > 0) {
    const modelIdx = builtin.findIndex((b) => b.key === 'b-model');
    builtin.splice(modelIdx >= 0 ? modelIdx : 0, 0, ...consoleCmds);
  }

  const consoleNames = new Set(consoleRaw.map((c) => c.name.toLowerCase()));
  const nonBuiltin = commands.filter((c) => {
    const lower = c.name.toLowerCase();
    return c.kind !== 'console' && !consoleNames.has(lower) && !builtinLower.has(lower);
  });

  const toToolItem = (c: SlashCommand, group: string): SlashPopItem => ({
    key: `t-${c.name}`,
    label: c.name + (c.hint ? ` ${c.hint}` : ''),
    desc: c.description,
    searchExtra: c.displayName,
    group,
    icon: 'terminal',
    apply: () => onApplyCommand(c),
  });

  const tool: SlashPopItem[] = nonBuiltin
    .filter((c) => c.kind !== 'skill' && !(excludeToolNames?.has(c.name.toLowerCase()) ?? false))
    .map((c) => toToolItem(c, labels.toolCommands));
  const skills: SlashPopItem[] = nonBuiltin
    .filter((c) => c.kind === 'skill')
    .map((c) => toToolItem(c, labels.skills));

  const all = [...snip, ...builtin, ...tool, ...skills];
  if (!query) return all;
  return all
    .map((it) => ({ it, s: cmdScore(it.label, it.desc ?? '', query, it.searchExtra) }))
    .filter((x) => x.s >= 0)
    .sort((a, b) => b.s - a.s)
    .map((x) => x.it);
}

/**
 * Resolve the effective working directory used both for previewing pre-session slash commands
 * (via synchronous worktree snapshot) and for submitting `session.create` (via `resolveForSubmit`).
 * Note: when `choice.kind === 'new'`, the target worktree does not exist yet so pre-session
 * command preview reads `mainDir` and the created session switches to the real worktree checkout.
 */
export function resolveEffectiveNewSessionCwd(opts: {
  cwd: string;
  wtEnabled: boolean;
  isGitRepo: boolean;
  choice: WorktreeChoice;
  mainDir: string;
  curLinkedWt: { path: string; branch?: string | null } | null;
}): string {
  const { cwd, wtEnabled, isGitRepo, choice, mainDir, curLinkedWt } = opts;
  if (!wtEnabled) return cwd.trim();
  if (choice.kind === 'existing') return choice.path;
  if (choice.kind === 'new' && isGitRepo) return mainDir;
  if (choice.kind === 'main' && isGitRepo && curLinkedWt) return mainDir;
  return cwd.trim();
}

export interface SlashPopoverRect {
  left: number;
  right: number;
  top: number;
  bottom: number;
  width: number;
}

export interface SlashPopoverViewport {
  width: number;
  height: number;
  /** Visual viewport height (narrower when mobile soft keyboard is open); defaults to `height`. */
  visualHeight?: number;
  /** Visual viewport top offset (`window.visualViewport.offsetTop`); defaults to `0`. */
  visualTop?: number;
}

export interface SlashPopoverLayout {
  placement: 'above' | 'below';
  left: number;
  width: number;
  top?: number;
  bottom?: number;
  maxHeight: number;
}

/**
 * Pure viewport-clamped geometry for a `position: fixed` portaled slash command popup anchored
 * to a composer card (escaping `.page.ns-page { overflow-y: auto }` clipping while remaining
 * accurate when mobile soft keyboards shrink `window.visualViewport`).
 */
export function computeSlashPopoverLayout(
  anchor: SlashPopoverRect,
  viewport: SlashPopoverViewport,
  opts: { gap?: number; margin?: number; insetX?: number; preferredAbove?: number; maxHeightCap?: number } = {},
): SlashPopoverLayout {
  const gap = opts.gap ?? 6;
  const margin = opts.margin ?? 8;
  const insetX = opts.insetX ?? 8;
  const preferredAbove = opts.preferredAbove ?? 240;
  const maxHeightCap = opts.maxHeightCap ?? 360;

  const vw = Math.max(0, viewport.width);
  const vh = Math.max(0, viewport.height);
  const visTop = viewport.visualTop ?? 0;
  const visHeight = Math.max(0, viewport.visualHeight ?? vh);
  const visBottom = visTop + visHeight;

  const maxAvailW = Math.max(120, vw - margin * 2);
  const desiredW = Math.max(200, anchor.width - insetX * 2);
  const width = Math.round(Math.min(desiredW, maxAvailW));
  const rawLeft = anchor.left + insetX;
  const left = Math.round(Math.max(margin, Math.min(rawLeft, Math.max(margin, vw - width - margin))));

  const spaceAbove = Math.max(0, anchor.top - visTop - gap - margin);
  const spaceBelow = Math.max(0, visBottom - anchor.bottom - gap - margin);
  const openAbove = spaceAbove >= preferredAbove || spaceAbove >= spaceBelow;

  if (openAbove) {
    const maxHeight = Math.round(Math.min(maxHeightCap, spaceAbove));
    const bottom = Math.round(Math.max(margin, vh - (anchor.top - gap)));
    return { placement: 'above', left, width, bottom, maxHeight };
  }
  const maxHeight = Math.round(Math.min(maxHeightCap, spaceBelow));
  const top = Math.round(Math.max(visTop + margin, anchor.bottom + gap));
  return { placement: 'below', left, width, top, maxHeight };
}
