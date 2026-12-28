import { browserToolName, desktopToolName, type GatewayEvent } from '../../gatewayFold';
import { getT } from '../../i18n';
import { parseOutput } from '../../toolOutput';
import type { IconName } from '../Icon';
import type { Item } from './contexts';

const t = getT('chatView');

/** Texts of a gateway event, from the namespace of its gateway (literal calls, so i18n:check sees every key) */
export function gatewayText(ev: GatewayEvent) {
  const seconds = (ev.durationMs / 1000).toFixed(1);
  if (ev.kind === 'browser_use') {
    const tx = getT('browserUse');
    return {
      notes: { enable: tx('noteEnabled'), pause: tx('notePaused'), resume: tx('noteResumed'), stop: tx('noteStopped'), disable: tx('noteStopped'), headed: tx('noteHeaded'), headless: tx('noteHeadless') } as Record<string, string>,
      status: { running: tx('running'), completed: tx('completed'), failed: tx('failed'), control: tx('control'), unverified: tx('unverified'), interrupted: tx('interrupted') } as Record<string, string>,
      action: tx('action', { tool: ev.tool }),
      elapsed: tx('elapsed', { seconds }),
    };
  }
  const tx = getT('computerUse');
  return {
    notes: { enable: tx('noteEnabled'), pause: tx('notePaused'), resume: tx('noteResumed'), stop: tx('noteStopped'), disable: tx('noteStopped') } as Record<string, string>,
    status: { running: tx('running'), completed: tx('completed'), failed: tx('failed'), control: tx('control'), unverified: tx('unverified'), interrupted: tx('interrupted'), stopped: tx('stopped') } as Record<string, string>,
    action: tx('action', { tool: ev.tool }),
    elapsed: tx('elapsed', { seconds }),
  };
}

export function desktopControlText(ev: GatewayEvent) {
  const x = gatewayText(ev);
  return x.notes[ev.tool] ?? x.status.control;
}

/** Status worth flagging on a desktop tool row; a plain return is not proof, so "unverified" is shown too */
export function desktopStatus(ev?: GatewayEvent) {
  if (!ev) return null;
  const tx = getT('computerUse');
  if (ev.status === 'unverified') return tx('unverified');
  if (ev.status === 'interrupted') return tx('interrupted');
  if (ev.status === 'stopped') return tx('stopped');
  return null;
}

export const NORMAL_END = ['end_turn', 'completed', 'stop_sequence'];

export function reasonText(r: string) {
  switch (r) {
    case 'interrupted':
      return t('stopInterrupted');
    case 'cancelled':
      return t('stopCancelled');
    case 'max_tokens':
      return t('stopMaxTokens');
    case 'error':
      return t('stopError');
    case 'failed':
      return t('stopFailed');
    case 'refusal':
      return t('stopRefusal');
    default:
      return r;
  }
}

/** Tool display names: use Claude Code's names where possible so every tool shares one set */
export function toolName(name: string, input?: unknown) {
  const n = name.toLowerCase();
  if (n === 'powershell') return 'PowerShell';
  // MCP calls keep their own name: Claude's mcp__server__tool and Codex's server.tool (the substring guesses below
  // would misread them, e.g. yi_review contains "view", memory_read contains "read")
  if (n === 'toolsearch' || n.startsWith('mcp__') || /^[\w-]+\.[\w-]+$/.test(n)) return name;
  if (['bash', 'shell', 'execute', 'terminal', 'command'].some((x) => n.includes(x))) return 'Bash';
  if (n === 'write' || n === 'fs_write' || n === 'create' || n === 'write_file' || n === 'write_to_file') return 'Write';
  if (['edit', 'patch', 'notebook', 'str_replace', 'replace_file_content', 'sed_file'].some((x) => n.includes(x))) return 'Update';
  // Antigravity: read_url_content / search_web / grep_search / find_by_name / list_dir / subagent tools
  if (n === 'read_url_content') return 'Fetch';
  if (n === 'search_web') return 'Web Search';
  if (n === 'grep_search') return 'Grep';
  if (n === 'find_by_name') return 'Glob';
  if (n === 'list_dir' || n === 'ls' || n === 'list') return 'LS';
  if (['read', 'view'].some((x) => n.includes(x))) return 'Read';
  if (n === 'grep') return 'Grep';
  if (n === 'glob') return 'Glob';
  if (n.includes('websearch') || n.includes('web_search')) return 'Web Search';
  if (['fetch', 'web'].some((x) => n.includes(x))) return 'Fetch';
  if (['search', 'find', 'grep', 'glob'].some((x) => n.includes(x))) return 'Search';
  if (n === 'task' || n === 'agent' || n === 'invoke_subagent' || n === 'dispatch_agent' || n === 'subagent' || n === 'delegate' || n === 'spawn_agent') return 'Task';
  if (n === 'swarm') return 'Task';
  if (n === 'send_message' && input && typeof input === 'object' && ('Recipient' in input || 'recipient' in input)) return 'Task';
  if (n === 'ask_question' || n === 'run ask_question' || n === 'askuserquestion' || n === 'request_user_input' || n === 'question') return 'AskUserQuestion';
  if (n.includes('todo')) return t('todo');
  if (n === 'delete') return 'Delete';
  if (n === 'move') return 'Move';
  if (n === 'think') return 'Think';
  const obj = input && typeof input === 'object' ? (input as Record<string, unknown>) : null;
  if (obj && typeof obj.CommandLine === 'string') return 'Bash';
  return name;
}

export type ToolKind = 'bash' | 'read' | 'edit' | 'search' | 'other';
export function toolKind(shown: string, it: Item & { k: 'tool' }): ToolKind {
  if (shown === 'Bash' || shown === 'PowerShell') return 'bash';
  if (shown === 'Read' || shown === 'ReviewDiff') return 'read';
  if (shown === 'Update' || shown === 'Write' || shown === 'Delete' || shown === 'Move' || it.diffs.length > 0) return 'edit';
  if (shown === 'Grep' || shown === 'Glob' || shown === 'Search' || shown === 'LS') return 'search';
  return 'other';
}

/** Extract concise summary & readable detail for subagent/task calls (Claude/Codex/Antigravity) */
export function formatTaskPrompt(input: unknown): { summary: string; detail: string } {
  if (!input || typeof input !== 'object') return { summary: '', detail: '' };
  const o = input as Record<string, unknown>;
  // Antigravity batch invoke_subagent: { Subagents: [{ TypeName, Role, Prompt }], TaskMode }
  if (Array.isArray(o.Subagents) && o.Subagents.length > 0) {
    const items = o.Subagents.filter((x): x is Record<string, unknown> => !!x && typeof x === 'object');
    const summary = items
      .map((s) => {
        const role = String(s.Role ?? s.TypeName ?? '').trim();
        const prompt = String(s.Prompt ?? '').trim();
        return role ? (prompt ? `[${role}] ${prompt}` : role) : prompt;
      })
      .filter(Boolean)
      .join(' | ');
    const detail = items
      .map((s, i) => {
        const role = String(s.Role ?? '').trim();
        const type = String(s.TypeName ?? '').trim();
        const head = role && type && role !== type ? `${role} (${type})` : role || type || `#${i + 1}`;
        const prompt = String(s.Prompt ?? '').trim();
        return `[${head}]\n${prompt}`.trim();
      })
      .join('\n\n');
    return { summary, detail };
  }
  // Antigravity single invoke_subagent: { TypeName, Role, Prompt }
  if (typeof o.Role === 'string' || typeof o.TypeName === 'string' || typeof o.Prompt === 'string') {
    const role = String(o.Role ?? '').trim();
    const type = String(o.TypeName ?? '').trim();
    const shortRole = role || type;
    const fullRole = role && type && role !== type ? `${role} (${type})` : shortRole;
    const prompt = String(o.Prompt ?? o.prompt ?? o.description ?? '').trim();
    const summary = shortRole ? (prompt ? `[${shortRole}] ${prompt}` : shortRole) : prompt;
    const detail = fullRole ? (prompt ? `[${fullRole}]\n${prompt}` : `[${fullRole}]`) : prompt;
    return { summary, detail };
  }
  // Antigravity send_message: { Recipient, Message }
  if (typeof o.Recipient === 'string' || typeof o.recipient === 'string') {
    const recipient = String(o.Recipient ?? o.recipient ?? '').trim();
    const msg = String(o.Message ?? o.message ?? '').trim();
    const shortId = recipient.slice(0, 8);
    const summary = shortId ? `[→ ${shortId}] ${msg}`.trim() : msg;
    const detail = recipient ? `[→ ${recipient}]\n${msg}`.trim() : msg;
    return { summary, detail };
  }
  // Antigravity swarm: { action, name, brief, tasks }
  if (typeof o.brief === 'string' || typeof o.action === 'string') {
    const action = String(o.action ?? '').trim();
    const name = String(o.name ?? '').trim();
    const brief = String(o.brief ?? '').trim();
    const head = ['swarm', action, name].filter(Boolean).join(' ');
    const summary = brief ? `[${head}] ${brief}` : `[${head}]`;
    const tasks = Array.isArray(o.tasks) ? o.tasks.map((t, i) => `${i + 1}. ${String(t)}`).join('\n') : '';
    const detail = [summary, tasks].filter(Boolean).join('\n');
    return { summary, detail };
  }
  const fallback = String(o.description ?? o.prompt ?? o.task ?? '').trim();
  return { summary: fallback, detail: fallback };
}

/** Extract concise summary & readable detail for question tool calls (Claude/Codex/Cursor/Antigravity) */
export function formatQuestionPrompt(input: unknown): { summary: string; detail: string } {
  if (!input || typeof input !== 'object') return { summary: '', detail: '' };
  const qs = (input as { questions?: unknown }).questions;
  if (!Array.isArray(qs) || !qs.length) return { summary: '', detail: '' };
  const items = qs.filter((q): q is Record<string, unknown> => !!q && typeof q === 'object');
  if (!items.length) return { summary: '', detail: '' };
  const first = String(items[0].header ?? items[0].question ?? items[0].prompt ?? '').trim();
  const summary = items.length > 1 && first ? `${first} (+${items.length - 1})` : first;
  const detail = items
    .map((q, i) => {
      const qText = String(q.question ?? q.prompt ?? q.header ?? `#${i + 1}`).trim();
      const opts = Array.isArray(q.options)
        ? q.options
            .map((o) => (typeof o === 'string' ? o : o && typeof o === 'object' ? String((o as Record<string, unknown>).label ?? (o as Record<string, unknown>).text ?? '') : ''))
            .filter(Boolean)
        : [];
      return [qText, ...opts.map((o) => `  - ${o}`)].join('\n');
    })
    .join('\n\n');
  return { summary, detail };
}

/** Tools with no real name show their title as is. Only subagent / question titles (Antigravity's invoke_subagent /
 *  send_message / swarm / ask_question when a replay leaves the name out) are mapped, so other tools' titles stay as the tool wrote them */
export function isGenericTool(it: Item & { k: 'tool' }) {
  if ((it.name !== 'other' && it.name !== 'think') || !it.title || reviewToolName(it)) return false;
  const mapped = toolName(it.title, it.input);
  return mapped !== 'Task' && mapped !== 'AskUserQuestion';
}

/** Name shown for a tool call; a generic one maps to Task when its title is a subagent tool */
export function shownToolName(it: Item & { k: 'tool' }) {
  const review = reviewToolName(it);
  if (review) return REVIEW_SHOWN[review];
  return isGenericTool(it) ? it.title : toolName((it.name === 'other' || it.name === 'think') && it.title ? it.title : it.name, it.input);
}

/** Subagents' own tool calls: Antigravity's, read from their transcripts (`acp.rs` gives them `agy-sub:` ids), and
 *  Codex's, from their threads' notifications (`codex.rs`, `cx-sub:`) */
export const isSubagentTool = (it: Item & { k: 'tool' }) => it.id.startsWith('agy-sub:') || it.id.startsWith('cx-sub:');

/** Key argument in parentheses: paths relative to the working directory; Cursor titles carry prefixes like "Read xxx", strip them to avoid repetition */
const ARG_KEYS = ['command', 'pattern', 'query', 'file_path', 'notebook_path', 'path', 'url', 'description', 'skill', 'prompt', 'toolSummary', 'ImageName', 'Name'];

/** Key argument in parentheses: prefer common fields from the input (Cursor titles start out as just "Read File" / "Terminal"),
 *  then fall back to the title; if the title is a JSON blob, take the first short string */
export function toolArg(it: Item & { k: 'tool' }, shown: string, cwd?: string) {
  const review = reviewToolName(it);
  if (review) return reviewToolArg(it, review);
  if (shown === 'Task') {
    const sub = formatTaskPrompt(it.input).summary;
    if (sub) return sub.replace(/\s+/g, ' ');
  }
  if (shown === 'AskUserQuestion') {
    const sub = formatQuestionPrompt(it.input).summary;
    return sub.replace(/\s+/g, ' ');
  }
  const input: Record<string, unknown> = it.input && typeof it.input === 'object' ? { ...(it.input as Record<string, unknown>) } : {};
  // File-editing tools check the path first: Kiro's write also puts the operation type (strReplace / create) in command
  const keys = shown === 'Update' || shown === 'Write' ? ['file_path', 'notebook_path', 'path', ...ARG_KEYS] : ARG_KEYS;
  // Antigravity names its arguments in PascalCase (CommandLine, Path, TargetFile, DirectoryPath, SearchPath…)
  const pascal: Record<string, string[]> = {
    command: ['CommandLine', 'toolSummary'],
    path: ['Path', 'TargetFile', 'AbsolutePath', 'FilePath', 'DirectoryPath', 'SearchPath', 'SearchDirectory'],
    pattern: ['Pattern', 'Query'],
    query: ['Query', 'Pattern'],
    url: ['Url'],
    prompt: ['Prompt', 'Message'],
  };
  for (const [k, aliases] of Object.entries(pascal)) {
    if (input[k] === undefined) {
      const hit = aliases.find((a) => typeof input[a] === 'string' && input[a]);
      if (hit) input[k] = input[hit];
    }
  }
  const key = keys.find((k) => typeof input[k] === 'string' && input[k]);
  const opPath = Array.isArray(input.operations) ? (input.operations[0] as { path?: string } | undefined)?.path : undefined;
  let t = key ? String(input[key]) : opPath || it.title || it.diffs[0]?.path || '';
  // Codex commands come wrapped in /bin/bash -lc '…'; the title is the unwrapped version
  const bare = it.title.replace(/^`(.*)`$/s, '$1');
  if (key === 'command' && bare && !bare.startsWith('{') && t !== bare && t.includes(bare)) t = bare;
  if (!key && t.startsWith('{')) t = (Object.values(input).find((v) => typeof v === 'string' && v.length < 200) as string) ?? t;
  const low = t.toLowerCase();
  for (const w of [shown, it.name]) if (w && low.startsWith(w.toLowerCase() + ' ')) t = t.slice(w.length + 1);
  t = t.replace(/^(Reading|Running:?|Searching for|Writing|Editing|Executing)\s+/, '').replace(/^`(.*)`$/s, '$1').replace(/^"(.*?)"?$/s, '$1').replace(/\s+/g, ' ');
  if (cwd) {
    const base = cwd.replace(/[\\/]+$/, '');
    if (base) {
      const esc = base.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      t = t.replace(new RegExp(esc + '[\\\\/]', 'g'), '').replace(new RegExp(esc + '(?=$|[\\s"\'])', 'g'), '.');
    }
  }
  return t;
}

export function formatToolInput(it: Item & { k: 'tool' }, kind: string, shown: string): string {
  const inputObj = it.input && typeof it.input === 'object' ? (it.input as { command?: unknown; CommandLine?: unknown }) : undefined;
  const bashCmd = kind === 'bash' ? inputObj?.command ?? inputObj?.CommandLine : undefined;
  if (typeof bashCmd === 'string') return bashCmd;
  const taskDetail =
    shown === 'Task'
      ? formatTaskPrompt(it.input).detail
      : shown === 'AskUserQuestion'
        ? formatQuestionPrompt(it.input).detail
        : '';
  if (taskDetail) return taskDetail;
  const rawInput =
    it.input && typeof it.input === 'object' && !Array.isArray(it.input) && '_yiTaskId' in (it.input as Record<string, unknown>)
      ? Object.fromEntries(Object.entries(it.input as Record<string, unknown>).filter(([k]) => k !== '_yiTaskId'))
      : it.input;
  if (rawInput === undefined || rawInput === null) return '';
  if (typeof rawInput === 'string') return rawInput;
  if (typeof rawInput === 'object' && !Array.isArray(rawInput) && Object.keys(rawInput as Record<string, unknown>).length === 0) {
    return '';
  }
  return JSON.stringify(rawInput, null, 2);
}

// ---------- Compact style: consecutive thinking and tool calls fold into a group with a one-line summary title; click to see each step ----------

/** UI names for tools (used by the compact style) */
export function toolUiLabel(shown: string): string {
  switch (shown) {
    case 'Bash':
    case 'PowerShell':
      return t('toolBash');
    case 'Read':
      return t('toolRead');
    case 'Write':
      return t('toolWrite');
    case 'Update':
      return t('toolUpdate');
    case 'Grep':
      return t('toolGrep');
    case 'Glob':
      return t('toolGlob');
    case 'LS':
      return t('toolLS');
    case 'Search':
      return t('toolSearch');
    case 'Web Search':
      return t('toolWebSearch');
    case 'Fetch':
      return t('toolFetch');
    case 'Task':
      return t('toolTask');
    case 'AskUserQuestion':
      return t('toolAskUserQuestion');
    case 'Delete':
      return t('toolDelete');
    case 'Move':
      return t('toolMove');
    case 'Think':
      return t('toolThink');
    default:
      return shown;
  }
}

export const KIND_ICON: Record<ToolKind, IconName> = { bash: 'terminal', read: 'file', edit: 'edit', search: 'search', other: 'settings' };

export const baseName = (p: string) => p.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || p;

/** What to show for one tool call; parsing shared by both styles lives here */
export function toolView(it: Item & { k: 'tool' }, cwd?: string) {
  const generic = isGenericTool(it);
  let shown = shownToolName(it);
  if (shown === 'Write' && it.diffs.some((d) => d.oldText)) shown = 'Update';
  const kind = toolKind(shown, it);
  const arg = generic || shown === t('todo') ? '' : toolArg(it, shown, cwd);
  const parsed = parseOutput(it.result?.output ?? '');
  const err = !!it.result?.isError || (parsed.exitCode ?? 0) !== 0;
  if (it.desktop) {
    const desktopErr = err || it.desktop.status === 'failed' || it.desktop.status === 'stopped';
    return { shown, kind, arg: it.desktop.message, parsed, err: desktopErr, label: gatewayText(it.desktop).action };
  }
  const consoleInfo = consoleToolInfo(it);
  if (consoleInfo) return { shown, kind: consoleInfo.kind, arg: consoleInfo.arg, parsed, err, label: consoleInfo.label };
  const guide = guideToolInfo(it);
  if (guide) return { shown, kind: guide.kind, arg: guide.arg, parsed, err, label: guide.label };
  // A yi_browser or yi_computer_use call before its gateway event arrives (Codex shows the row first): label it the same way
  const browserTool = browserToolName(it);
  if (browserTool) {
    const label =
      browserTool === 'browser_call'
        ? getT('browserUse')('title')
        : getT('browserUse')('action', { tool: browserTool });
    return { shown, kind, arg: '', parsed, err, label };
  }
  const desktopTool = desktopToolName(it);
  if (desktopTool) {
    const label =
      desktopTool === 'desktop_call'
        ? getT('computerUse')('title')
        : getT('computerUse')('action', { tool: desktopTool });
    return { shown, kind, arg: '', parsed, err, label };
  }
  const memTool = memoryToolName(it);
  if (memTool) return { shown, kind, arg: memoryToolArg(it), parsed, err, label: memoryToolLabel(memTool) };
  const sessTool = sessionToolName(it);
  if (sessTool) return { shown, kind, arg: sessionToolArg(sessTool, it), parsed, err, label: sessionToolLabel(sessTool, it) };
  if (shown === 'ReviewDiff') return { shown, kind, arg, parsed, err, label: t('reviewToolDiff') };
  if (shown === 'ReviewScope') return { shown, kind, arg, parsed, err, label: t('reviewToolScope') };
  return { shown, kind, arg, parsed, err, label: generic ? it.title : toolUiLabel(shown) };
}

/** Shown names of the yi_review tools: reading and searching reuse Read / Grep, the diff and scope get their own.
 *  `review_read_file` / `review_grep` are no longer served but stay here so saved review sessions still render. */
const REVIEW_SHOWN: Record<string, string> = {
  review_read_file: 'Read',
  review_grep: 'Grep',
  review_diff: 'ReviewDiff',
  review_scope: 'ReviewScope',
};

/** The yi_review read-only tool a row calls across Claude / Codex / ACP providers. Checked before the substring
 *  guesses in `toolName`, which would read every `yi_review` name as Read because it contains "view" */
export function reviewToolName(it: Item & { k: 'tool' }): string | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_review__|yi_review\.|mcp_yi_review_|@yi_review\/)(review_(?:scope|diff|read_file|grep))$/.exec(s ?? '') ??
      /^(review_(?:scope|diff|read_file|grep)) \(yi_review\)$/.exec(s ?? '');
    if (m) return m[1];
  }
  return null;
}

/** Key argument of a yi_review call: the path (with line range or revision), the search pattern, the filter, or the page */
export function reviewToolArg(it: Item & { k: 'tool' }, tool: string): string {
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  const str = (k: string) => (typeof inner[k] === 'string' ? (inner[k] as string) : '');
  const num = (k: string) => (typeof inner[k] === 'number' ? (inner[k] as number) : undefined);
  const strList = (k: string) => (Array.isArray(inner[k]) ? (inner[k] as unknown[]).filter((x): x is string => typeof x === 'string' && !!x) : []);
  switch (tool) {
    case 'review_read_file': {
      const start = num('startLine');
      const end = num('endLine');
      const range = start !== undefined || end !== undefined ? `:${start ?? 1}${end !== undefined ? `-${end}` : ''}` : '';
      const rev = str('rev');
      return `${str('path')}${range}${rev ? ` @${rev}` : ''}`;
    }
    case 'review_grep': {
      const where = str('path') || str('glob');
      return where ? `${str('pattern')} · ${where}` : str('pattern');
    }
    case 'review_scope': {
      const parts = [str('path'), str('glob')].filter(Boolean);
      const offset = num('offset');
      if (offset) parts.push(t('reviewToolFromFile', { n: offset + 1 }));
      return parts.join(' · ');
    }
    case 'review_diff': {
      const list = strList('paths');
      const single = str('path');
      const files = single ? [single, ...list.filter((p) => p !== single)] : list;
      const target = files.length === 0 ? t('reviewToolAllChanges') : files.length === 1 ? files[0] : `${files[0]} (+${files.length - 1})`;
      const parts = [target];
      const fileOffset = num('fileOffset');
      if (fileOffset && files.length === 0) parts.push(t('reviewToolFromFile', { n: fileOffset + 1 }));
      const offset = num('offset');
      if (offset) parts.push(t('reviewToolFromOffset', { offset }));
      return parts.join(' · ');
    }
    default:
      return '';
  }
}

/** The yi_session tool a row calls across Claude / Codex / ACP providers (`session_guide`, `session_call`, or legacy read tools) */
export function sessionToolName(it: Item & { k: 'tool' }): string | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_session__|yi_session\.|mcp_yi_session_|@yi_session\/)?(session_(?:guide|call|read|list_related))$/.exec(s ?? '') ??
      /^(session_(?:guide|call|read|list_related)) \(yi_session\)$/.exec(s ?? '');
    if (m) return m[1];
  }
  return null;
}

function sessionToolInner(it: Item & { k: 'tool' }): Record<string, unknown> {
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  return (inp.params as Record<string, unknown> | undefined) ?? inp;
}

export function sessionToolLabel(tool: string, it: Item & { k: 'tool' }): string {
  if (tool === 'session_guide') return t('sessionToolGuide');
  if (tool === 'session_read') return t('sessionToolRead');
  if (tool === 'session_list_related') return t('sessionToolList');
  if (tool === 'session_call') {
    const action = typeof sessionToolInner(it).action === 'string' ? (sessionToolInner(it).action as string).trim() : '';
    switch (action) {
      case 'read':
        return t('sessionToolRead');
      case 'list_related':
        return t('sessionToolList');
      case 'rename':
        return t('sessionToolRename');
      default:
        return t('sessionToolCall');
    }
  }
  return tool;
}

export function sessionToolArg(tool: string, it: Item & { k: 'tool' }): string {
  const inner = sessionToolInner(it);
  if (tool === 'session_guide') {
    return typeof inner.action === 'string' && inner.action.trim() ? inner.action.trim() : '';
  }
  const args = tool === 'session_call' ? ((inner.args as Record<string, unknown> | undefined) ?? inner) : inner;
  const action = tool === 'session_call' && typeof inner.action === 'string' ? inner.action.trim() : '';
  if (action === 'rename') {
    const parts: string[] = [];
    const title = typeof args.title === 'string' ? args.title.trim() : '';
    const branch = typeof args.branch === 'string' ? args.branch.trim() : typeof args.branchSlug === 'string' ? args.branchSlug.trim() : '';
    if (title) parts.push(title);
    if (branch) parts.push(branch);
    return parts.join(' · ');
  }
  const parts: string[] = [];
  if (typeof args.sessionId === 'string' && args.sessionId) parts.push(args.sessionId);
  if (typeof args.seq === 'number') parts.push(`#${args.seq}`);
  else if (typeof args.view === 'string' && args.view !== 'messages') parts.push(args.view);
  if (!parts.length && tool === 'session_call' && action && action !== 'read' && action !== 'list_related') {
    parts.push(action);
  }
  return parts.join(' ');
}

/** The yi_memory tool a row calls across Claude / Codex / ACP providers (including Kiro bare names) */
export function memoryToolName(it: Item & { k: 'tool' }): string | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_memory__|yi_memory\.|mcp_yi_memory_|@yi_memory\/)?(memory_(?:list|read|search|save|delete))$/.exec(s ?? '') ??
      /^(memory_(?:list|read|search|save|delete)) \(yi_memory\)$/.exec(s ?? '');
    if (m) return m[1];
  }
  return null;
}

export function memoryToolLabel(tool: string): string {
  const m = getT('memory');
  switch (tool) {
    case 'memory_list':
      return m('toolList');
    case 'memory_read':
      return m('toolRead');
    case 'memory_search':
      return m('toolSearch');
    case 'memory_save':
      return m('toolSave');
    case 'memory_delete':
      return m('toolDelete');
    default:
      return tool;
  }
}

export function memoryToolArg(it: Item & { k: 'tool' }): string {
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  if (typeof inner.id === 'string' && inner.id) return inner.id;
  if (Array.isArray(inner.items)) {
    const ids = inner.items
      .map((x) => (x && typeof (x as { id?: unknown }).id === 'string' ? (x as { id: string }).id : ''))
      .filter(Boolean);
    if (ids.length) return ids.join(', ');
  }
  if (typeof inner.query === 'string' && inner.query) return inner.query;
  if (typeof inner.scope === 'string' && inner.scope) return inner.scope;
  return '';
}

/** Unified `yi_console` gateway tool rendering (`yi_guide` / `yi_call`) across Claude / Codex / ACP / Kiro / CodeBuddy */
export function consoleToolInfo(it: Item & { k: 'tool' }): { label: string; arg: string; kind: ToolKind } | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  let tool: 'yi_guide' | 'yi_call' | null = null;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_console__|yi_console[./]|mcp_yi_console_|@yi_console\/)?(yi_guide|yi_call)$/.exec(s ?? '') ??
      /^(yi_guide|yi_call) \(yi_console\)$/.exec(s ?? '');
    if (m) {
      tool = m[1] as 'yi_guide' | 'yi_call';
      break;
    }
  }
  if (!tool) return null;
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  const str = (o: Record<string, unknown>, k: string) => (typeof o[k] === 'string' ? (o[k] as string).trim() : '');
  if (tool === 'yi_guide') {
    const domain = str(inner, 'domain');
    const action = str(inner, 'action');
    const target = action.includes('.') ? action : [domain, action].filter(Boolean).join('.');
    return { label: t('consoleToolGuide'), arg: target, kind: 'read' };
  }
  const rawAction = str(inner, 'action');
  const rawDomain = str(inner, 'domain');
  let domain = rawDomain;
  let action = rawAction;
  const dot = rawAction.indexOf('.');
  if (dot > 0) {
    domain = rawAction.slice(0, dot);
    action = rawAction.slice(dot + 1);
  }
  const args =
    inner.args && typeof inner.args === 'object' && !Array.isArray(inner.args)
      ? (inner.args as Record<string, unknown>)
      : inner;
  const m = getT('memory');
  if (domain === 'memory') {
    const labelMap: Record<string, string> = {
      list: m('toolList'),
      read: m('toolRead'),
      search: m('toolSearch'),
      save: m('toolSave'),
      delete: m('toolDelete'),
      move: t('consoleToolMemoryMove'),
      undo: t('consoleToolMemoryUndo'),
      scan_import: t('consoleToolMemoryScan'),
    };
    const arg =
      str(args, 'id') ||
      (Array.isArray(args.items)
        ? (args.items as unknown[])
            .map((x) => (x && typeof (x as { id?: unknown }).id === 'string' ? (x as { id: string }).id : ''))
            .filter(Boolean)
            .join(', ')
        : '') ||
      str(args, 'query') ||
      str(args, 'undoId') ||
      str(args, 'scope');
    const kind: ToolKind = action === 'save' || action === 'delete' || action === 'move' || action === 'undo' ? 'edit' : 'read';
    return { label: labelMap[action] ?? t('consoleToolCall'), arg, kind };
  }
  if (domain === 'session') {
    let label: string = t('consoleToolSession');
    if (action === 'read') label = t('sessionToolRead');
    else if (action === 'list_related') label = t('sessionToolList');
    else if (action === 'rename') label = t('sessionToolRename');
    const argParts: string[] = [];
    if (action === 'rename') {
      if (str(args, 'title')) argParts.push(str(args, 'title'));
      if (str(args, 'branch') || str(args, 'branchSlug')) argParts.push(str(args, 'branch') || str(args, 'branchSlug'));
    } else {
      if (action && action !== 'read' && action !== 'list_related') argParts.push(action);
      if (str(args, 'sessionId')) argParts.push(str(args, 'sessionId'));
      else if (str(args, 'query')) argParts.push(str(args, 'query'));
      else if (str(args, 'title')) argParts.push(str(args, 'title'));
      else if (str(args, 'tool')) argParts.push(str(args, 'tool'));
    }
    const kind: ToolKind = ['info', 'list_related', 'read', 'checkpoints', 'checkpoint_diff', 'list', 'search', 'history_list'].includes(action)
      ? 'read'
      : 'other';
    return { label, arg: argParts.join(' · '), kind };
  }
  if (domain === 'review') {
    if (action === 'scope') return { label: t('reviewToolScope'), arg: [str(args, 'path'), str(args, 'glob')].filter(Boolean).join(' · '), kind: 'read' };
    if (action === 'diff') {
      const single = str(args, 'path');
      const list = Array.isArray(args.paths) ? (args.paths as unknown[]).filter((x): x is string => typeof x === 'string' && !!x) : [];
      const files = single ? [single, ...list.filter((p) => p !== single)] : list;
      const target = files.length === 0 ? t('reviewToolAllChanges') : files.length === 1 ? files[0] : `${files[0]} (+${files.length - 1})`;
      return { label: t('reviewToolDiff'), arg: target, kind: 'read' };
    }
    const parts = [action, str(args, 'reviewSessionId'), str(args, 'findingId'), str(args, 'scope'), str(args, 'status')].filter(Boolean);
    return { label: t('consoleToolReview'), arg: parts.join(' · '), kind: action === 'list' || action === 'findings' ? 'read' : 'other' };
  }
  if (domain === 'worktree') {
    if (action === 'rename') {
      const br = str(args, 'branch') || str(args, 'branchSlug');
      return { label: t('worktreeToolRename'), arg: br, kind: 'other' };
    }
    const parts = [action, str(args, 'branch') || str(args, 'branchSlug'), str(args, 'path')].filter(Boolean);
    return { label: t('consoleToolWorktree'), arg: parts.join(' · '), kind: action === 'list' ? 'read' : 'other' };
  }
  const fq = [domain, action].filter(Boolean).join('.');
  return { label: t('consoleToolCall'), arg: fq, kind: 'other' };
}

/** Label and key argument for built-in guide, SOP, and 2-tool Bot/Task dispatcher calls */
export function guideToolInfo(it: Item & { k: 'tool' }): { label: string; arg: string; kind: ToolKind } | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  let tool: string | null = null;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const norm = (s ?? '').trim().replace(/^Running:\s*/, '');
    const m =
      /^(?:mcp__(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)__|(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)[./]|mcp_(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)_|@(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)\/)?(browser_guide|desktop_guide|bot_guide|bot_call|task_guide|task_call|notes_guide|notes_call|sop_get)$/.exec(
        norm,
      ) ?? /^(browser_guide|desktop_guide|bot_guide|bot_call|task_guide|task_call|notes_guide|notes_call|sop_get) \((?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)\)$/.exec(norm);
    if (m) {
      tool = m[1];
      break;
    }
  }
  if (!tool) return null;
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  const str = (o: Record<string, unknown>, k: string) => (typeof o[k] === 'string' ? (o[k] as string).trim() : '');
  const topic = str(inner, 'topic');
  switch (tool) {
    case 'browser_guide':
      return { label: t('guideToolBrowser'), arg: str(inner, 'action') || topic || 'overview', kind: 'read' };
    case 'desktop_guide':
      return { label: t('guideToolDesktop'), arg: str(inner, 'action') || topic || 'overview', kind: 'read' };
    case 'bot_guide':
      return { label: t('guideToolBot'), arg: str(inner, 'action') || str(inner, 'group') || topic, kind: 'read' };
    case 'task_guide':
      return { label: t('guideToolTask'), arg: str(inner, 'action') || topic, kind: 'read' };
    case 'bot_call': {
      const action = str(inner, 'action');
      const args = inner.args && typeof inner.args === 'object' ? (inner.args as Record<string, unknown>) : inner;
      const target = str(args, 'task_id') || str(args, 'id') || str(args, 'name') || str(args, 'kind') || str(args, 'channel');
      return { label: t('botToolCall'), arg: [action, target].filter(Boolean).join(' · '), kind: 'other' };
    }
    case 'task_call': {
      const action = str(inner, 'action');
      const args = inner.args && typeof inner.args === 'object' ? (inner.args as Record<string, unknown>) : inner;
      const target = str(args, 'status') || str(args, 'id') || str(args, 'kind');
      return { label: t('taskToolCall'), arg: [action, target].filter(Boolean).join(' · '), kind: 'other' };
    }
    case 'sop_get': {
      const id = str(inner, 'id');
      const reference = str(inner, 'reference');
      return { label: t('guideToolSop'), arg: [id, reference].filter(Boolean).join(' · '), kind: 'read' };
    }
    case 'notes_guide': {
      return { label: getT('notes')('notes'), arg: str(inner, 'action') || topic || 'overview', kind: 'read' };
    }
    case 'notes_call': {
      const action = str(inner, 'action');
      const args = inner.args && typeof inner.args === 'object' ? (inner.args as Record<string, unknown>) : inner;
      const target = str(args, 'path') || str(args, 'title') || str(args, 'query') || str(args, 'folder');
      const editOps = [
        'create',
        'create_artifact',
        'create_html',
        'create_notebook',
        'update_notebook',
        'patch_text',
        'update',
        'append',
        'daily',
        'patch_props',
        'rename',
        'delete',
        'toggle_check',
        'set_status',
      ];
      return {
        label: getT('notes')('notes'),
        arg: [action, target].filter(Boolean).join(' · '),
        kind: editOps.includes(action) ? 'edit' : 'read',
      };
    }
    default:
      return null;
  }
}
