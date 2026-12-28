import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { recordAgentUse, resolveHostAgentCatalog, type AgentCatalogItem } from '../agentCatalog';
import { useBack } from '../back';
import { AgentPicker } from './AgentPicker';
import { useSessionPrewarm } from './useSessionPrewarm';
import {
  deleteChatScrollState,
  deleteReviewPaneState,
  getReviewPaneState,
  setReviewPaneState,
} from '../chatScrollState';
import { addContextRefToChat, removeReviewContextRef } from '../contextRefs';
import { getT, isEn, trErr, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import { inheritPermMode } from '../perm';
import {
  emitFocusFinding,
  extractFindingThreads,
  extractReviewSnapshot,
  formatFindingFollowUp,
  getActiveReviewId,
  getAllDispositions,
  getFindingDisposition,
  isReviewSessionBusy,
  mergeReviewSnapshot,
  parseReviewIssues,
  resolveReviewMeta,
  setActiveReviewId,
  setFindingDisposition,
  syncReviewFromBackend,
  useReviewStoreVersion,
  type ReviewIssue,
  type ReviewSeverity,
} from '../reviewState';
import { deriveSideTitle, sideChatTitle } from '../sideChat';
import { errorToast, hostStatus, hydrateSessionFromCache, loadOlder, registerVisibleChildSession, retrySessionSync, skey, toast, useSessionData, useStore } from '../store';
import { unmapHost } from '../bots';
import {
  effectiveNotesSrc,
  ensureSessionNotesMcp,
  getSideChatNotesClientMcp,
  isNotesMcpDisabled,
  openQuickCapture,
  useNotesState,
} from '../notes';
import { rpc } from '../transport';
import {
  agentCaps,
  isAiSession,
  resolveAgentDisplay,
  resolveSessionBadge,
  sessionAcpAgent,
  sessionToolLabel,
  splitAgentId,
  TOOL_LABEL,
  type AgentId,
  type CommitInfo,
  type HubEvent,
  type ModelConfigOption,
  type ModelOption,
  type QuestionAnswer,
  type ReviewSessionMeta,
  type SessionInfo,
  type ToolKind,
} from '../types';
import { fmtCompactUsageWithContext, fmtUsage, lsGet, lsSet, timeAgo } from '../util';
import { ChatMarkdown } from './ChatMarkdown';
import { AsyncAskCard, ChatView, openAsyncAsk, PermissionCard } from './ChatView';
import { BgTasks } from './BgTasks';
import { Composer, startReeditToComposer } from './Composer';
import type { BranchesResult } from './GitOpsDialogs';
import { Icon, ToolBadge } from './Icon';
import { LimitDock } from './LimitDock';
import { INSERT_COMPOSER } from '../composerBridge';
import { isUnknownMethod, rpcErrorMessage } from '../rpcError';
import { ModelMenu } from './ModelPicker';
import { PermPicker } from './PermPicker';
import { PlanDock } from './PlanDock';
import { askConfirm, askText } from './Overlay';
import { bringSideChatToMain } from '../sideChat';
import { StatusLine } from './StatusLine';
import { MobileSubagentDrawer } from './SubagentTab';
import { UsageDialog } from './UsageDialog';

export type { ReviewIssue };
export { parseReviewIssues };

const PREFED_MAX_FILES = 25;
const PREFED_MAX_LINES = 1200;
const PREFED_MAX_CHARS = 55_000;
const REVIEW_MODEL_PREFS_KEY = 'review-model-prefs';

type ReviewModelPref = { model?: string; effort?: string; config?: Record<string, string> };

function pickModelConfig(options: ModelConfigOption[] | null | undefined, config: Record<string, string> | undefined): Record<string, string> {
  const out: Record<string, string> = {};
  for (const o of options ?? []) {
    const v = config?.[o.id];
    if (v && o.options.some((c) => c.value === v)) out[o.id] = v;
  }
  return out;
}

const tx = getT('filePanel');
const tn = getT('newSession');
const tap = getT('agentPicker');
const tsv = getT('sessionView');
const GIT_HEAD_REF = 'HEAD';

export const REVIEW_PREFIX = 'review:';
export const isReviewTab = (t: string) => t.startsWith(REVIEW_PREFIX);
export const reviewTabSession = (t: string) => t.slice(REVIEW_PREFIX.length);

export type ReviewScope = 'uncommitted' | 'branch' | 'commits' | 'range';
export type UncommittedFilter = 'all' | 'tracked' | 'staged';

export interface ReviewLaunchPreset {
  scope?: ReviewScope;
  uncommittedFilter?: UncommittedFilter;
  base?: string;
  target?: string;
  includeUncommitted?: boolean;
  commits?: string[];
  commitInfos?: CommitInfo[];
  range?: string;
}

export interface ReviewScopeFile {
  path: string;
  oldPath?: string;
  status: string;
  added?: number | null;
  deleted?: number | null;
  size?: number | null;
  binary?: boolean;
  untracked?: boolean;
  staged?: boolean;
  diff?: string | null;
}

export interface ReviewScopeResult {
  repo: string | null;
  mode: ReviewScope;
  branch?: string;
  uncommittedFilter?: UncommittedFilter;
  counts?: { all: number; tracked: number; staged: number };
  base?: string;
  target?: string;
  targetIsHead?: boolean;
  includeUncommitted?: boolean;
  mergeBase?: string | null;
  baseRev?: string | null;
  endRev?: string | null;
  rangeExpr?: string;
  contiguous?: boolean;
  commitCount?: number | null;
  commits?: CommitInfo[];
  total?: number | null;
  files: ReviewScopeFile[];
  error?: string | null;
  errorDetail?: import('../rpcError').ErrorDetail | null;
}

export interface ReviewMeta {
  sessionId: string;
  parentSessionId: string;
  tool: ToolKind;
  acpAgentId?: string;
  acpAgentName?: string;
  scope: ReviewScope;
  uncommittedFilter?: UncommittedFilter;
  base?: string;
  target?: string;
  includeUncommitted?: boolean;
  mergeBase?: string;
  baseRev?: string;
  endRev?: string;
  commits?: string[];
  contiguous?: boolean;
  rangeExpr?: string;
  scopeLabel?: string;
  includedFiles?: string[];
  excludedFiles?: string[];
  includedFilesCount?: number;
  totalFilesCount?: number;
  cwd: string;
}

/** In-memory metadata for review tabs opened in this window (fallback to SessionInfo.review on reload) */
const reviewMetaMap = new Map<string, ReviewMeta>();
export function setReviewMeta(meta: ReviewMeta) {
  reviewMetaMap.set(meta.sessionId, meta);
}
export function getReviewMeta(reviewSid: string): ReviewMeta | undefined {
  return reviewMetaMap.get(reviewSid);
}
export function deleteReviewMeta(reviewSid: string) {
  reviewMetaMap.delete(reviewSid);
}

/** Add one or more AI review findings to the parent session's ContextRefBar queue and mark them adopted. */
export function adoptReviewFindings(opts: {
  hostId: string;
  reviewSessionId: string;
  parentSessionId: string;
  tool: string;
  toolLabel?: string;
  issues: ReviewIssue[];
  commitHash?: string;
}): number {
  const { hostId, reviewSessionId, parentSessionId, tool, toolLabel, issues, commitHash } = opts;
  const source = toolLabel || resolveAgentDisplay(tool).label;
  let count = 0;
  for (const it of issues) {
    const sevLabel = it.severity === 'high' ? tx('sevHigh') : it.severity === 'medium' ? tx('sevMedium') : tx('sevLow');
    const detailLines = [
      `[${it.severity.toUpperCase()}] ${it.title}`,
      it.summary ? `Summary: ${it.summary}` : '',
      it.suggestion ? `Suggestion: ${it.suggestion}` : '',
    ].filter(Boolean);
    addContextRefToChat(
      parentSessionId,
      {
        kind: 'review',
        path: it.file || 'review-general',
        ...(it.file ? {} : { untitled: true }),
        ...(commitHash ? { commit: commitHash } : {}),
        fromLine: it.line ?? 1,
        toLine: it.line ?? 1,
        comment: `[${sevLabel}] ${it.title}`,
        sideSessionId: reviewSessionId,
        reviewSource: source,
        reviewFindingId: it.id,
        content: detailLines.join('\n'),
      },
      { focus: false },
    );
    setFindingDisposition(hostId, reviewSessionId, it.id, 'adopted');
    count += 1;
  }
  return count;
}

/** Undo an un-sent adoption: mark finding open again and remove any pending pill from main Composer. */
export function unadoptReviewFinding(opts: {
  hostId: string;
  reviewSessionId: string;
  parentSessionId: string;
  findingId: string;
}) {
  setFindingDisposition(opts.hostId, opts.reviewSessionId, opts.findingId, 'open');
  removeReviewContextRef(opts.parentSessionId, opts.reviewSessionId, opts.findingId);
}

const LOCK_FILE_RE = /^(package-lock\.json|yarn\.lock|pnpm-lock\.yaml|Cargo\.lock|poetry\.lock|composer\.lock|Gemfile\.lock|go\.sum)$/;

/** Identify binary, very large, lockfile, or minified files for one-click noise exclusion */
export function isLargeOrNoiseFile(f: ReviewScopeFile): boolean {
  if (f.binary) return true;
  if ((f.added ?? 0) + (f.deleted ?? 0) >= 300) return true;
  if ((f.size ?? 0) >= 100 * 1024) return true;
  const base = f.path.slice(f.path.lastIndexOf('/') + 1);
  return LOCK_FILE_RE.test(base) || /\.min\.(js|css)$/i.test(base) || /\.map$/i.test(base);
}

function statusBadge(status: string): [string, string] {
  if (status === 'new' || status === '??') return ['U', 'st-new'];
  if (status.includes('D')) return ['D', 'st-d'];
  if (status.includes('A')) return ['A', 'st-a'];
  if (status.includes('R')) return ['R', 'st-m'];
  return ['M', 'st-m'];
}

/** Default reviewer agent id: prefer a different installed AI agent than the current session's agent (Claude <-> Codex first) */
export function pickReviewerAgent(hostId: string, currentAgent?: string | null): AgentId | null {
  const hello = hostStatus(hostId).hello;
  const available: AgentId[] =
    hello?.agents && hello.agents.length > 0
      ? hello.agents.filter((a) => a.enabled && a.available && a.capabilities.structured).map((a) => a.id)
      : [
          ...(hello?.tools ?? [])
            .filter((t) => t.available && t.kind !== 'shell' && t.kind !== 'files' && t.kind !== 'browser' && t.kind !== 'acp')
            .map((t) => t.kind as AgentId),
          ...(hello?.acpAgents ?? []).filter((a) => a.enabled && a.available).map((a) => `acp:${a.id}`),
        ];
  if (!available.length) return null;
  if (currentAgent === 'claude' && available.includes('codex')) return 'codex';
  if (currentAgent === 'codex' && available.includes('claude')) return 'claude';
  const other = available.find((id) => id !== currentAgent);
  return other ?? available[0];
}

/** Default reviewer tool: prefer a different installed AI tool than the current session's tool (Claude <-> Codex first) */
export function pickReviewerTool(hostId: string, currentTool?: ToolKind): ToolKind | null {
  const picked = pickReviewerAgent(hostId, currentTool);
  return picked ? splitAgentId(picked).tool : null;
}

/** Build the structured read-only code review prompt sent to the reviewer session */
export function buildReviewPrompt(opts: {
  scope: ReviewScope;
  uncommittedFilter?: UncommittedFilter;
  base?: string;
  target?: string;
  includeUncommitted?: boolean;
  mergeBase?: string;
  baseRev?: string;
  endRev?: string;
  commits?: string[];
  contiguous?: boolean;
  rangeExpr?: string;
  includedFiles?: string[];
  excludedFiles?: string[];
  focus?: string;
  filesCount: number;
  prefedDiff?: string;
  prefedOmittedFiles?: string[];
  legacyDaemon?: boolean;
  zh: boolean;
}): string {
  let diffCmd = 'git diff HEAD (and untracked files via git status --short)';
  let scopeDesc = 'all uncommitted working-tree changes relative to HEAD';

  if (opts.scope === 'uncommitted') {
    if (opts.uncommittedFilter === 'staged') {
      diffCmd = 'git diff --cached';
      scopeDesc = 'staged uncommitted changes relative to HEAD';
    } else if (opts.uncommittedFilter === 'tracked') {
      diffCmd = 'git diff HEAD';
      scopeDesc = 'tracked uncommitted working-tree changes relative to HEAD (excluding untracked files)';
    }
  } else if (opts.scope === 'branch') {
    const pairLabel =
      opts.base && opts.target
        ? `from ${opts.base} to ${opts.target}`
        : opts.base
          ? `relative to ${opts.base}`
          : 'on the current branch';
    if (!opts.includeUncommitted && opts.baseRev && opts.endRev) {
      diffCmd = `git diff ${opts.baseRev} ${opts.endRev}`;
      scopeDesc = `committed branch changes ${pairLabel} (excluding uncommitted working-tree files)`;
    } else {
      const mb = opts.mergeBase ?? opts.baseRev;
      diffCmd = mb ? `git diff ${mb} (and untracked files via git status --short)` : 'git diff HEAD (and untracked files via git status --short)';
      scopeDesc = `branch + working-tree changes ${pairLabel}`;
    }
  } else if (opts.scope === 'commits') {
    const shortList = (opts.commits ?? []).map((h) => h.slice(0, 7)).join(', ');
    if (opts.contiguous && opts.baseRev && opts.endRev) {
      diffCmd = `git diff ${opts.baseRev} ${opts.endRev}`;
      scopeDesc = `changes introduced by commit(s) ${shortList || opts.endRev.slice(0, 7)}`;
    } else {
      diffCmd = `git show ${(opts.commits ?? ['HEAD']).join(' ')}`;
      scopeDesc = `changes across selected commits (${shortList})`;
    }
  } else if (opts.scope === 'range') {
    const expr =
      opts.rangeExpr ||
      (opts.baseRev && opts.endRev ? `${opts.baseRev.slice(0, 7)}..${opts.endRev.slice(0, 7)}` : 'HEAD');
    diffCmd = opts.baseRev && opts.endRev ? `git diff ${opts.baseRev} ${opts.endRev}` : `git diff ${expr}`;
    scopeDesc = `changes in range ${expr}`;
  }

  let fileScopeBlock = '';
  if (opts.excludedFiles && opts.excludedFiles.length > 0) {
    const inc = opts.includedFiles ?? [];
    if (inc.length > 0 && inc.length <= 40) {
      fileScopeBlock = [
        `IMPORTANT: The user excluded ${opts.excludedFiles.length} file(s). Review ONLY these ${inc.length} file(s) and ignore all others:`,
        ...inc.map((p) => `- ${p}`),
      ].join('\n');
    } else if (opts.excludedFiles.length <= 40) {
      fileScopeBlock = [
        `IMPORTANT: Skip and DO NOT review these ${opts.excludedFiles.length} excluded file(s):`,
        ...opts.excludedFiles.map((p) => `- ${p}`),
      ].join('\n');
    } else if (inc.length > 0) {
      fileScopeBlock = [
        `IMPORTANT: The user excluded ${opts.excludedFiles.length} file(s). Review ONLY the ${inc.length} included file(s) (first 40 shown below) and skip excluded files:`,
        ...inc.slice(0, 40).map((p) => `- ${p}`),
        `- ...and ${inc.length - 40} more included file(s)`,
      ].join('\n');
    }
  }

  let toolGuidance: string;
  if (opts.prefedDiff && opts.prefedOmittedFiles?.length) {
    const omittedList = opts.prefedOmittedFiles
      .slice(0, 25)
      .map((p) => `\`${p}\``)
      .join(', ');
    const extra = opts.prefedOmittedFiles.length > 25 ? ` (+${opts.prefedOmittedFiles.length - 25} more)` : '';
    toolGuidance = `A partial unified diff for this review is embedded below inside \`<yi-review-diff>\`. Diff content was omitted for ${opts.prefedOmittedFiles.length} selected file(s) (e.g. >200KB, empty, or mode-only): ${omittedList}${extra}. You MUST inspect those omitted files as well, using your own native read/search tools or read-only git commands, or \`yi_console\`'s \`yi_call({"action":"review.diff","args":{"paths":[...]}})\`.`;
  } else if (opts.prefedDiff) {
    toolGuidance =
      'The complete unified diff for this review is embedded below inside `<yi-review-diff>`. Start reviewing from it directly without re-running `git diff`. If you need surrounding file context, definitions, or callers, use your own native read/grep/glob tools or read-only shell commands (`rg`, `git show`, ...) directly.';
  } else if (opts.legacyDaemon) {
    toolGuidance = `Inspect the changes using read-only commands such as \`${diffCmd}\` and read surrounding code as needed.`;
  } else {
    toolGuidance = `Call \`yi_console\`'s \`yi_call({"action":"review.scope","args":{}})\` first for the exact user-filtered file list (supports \`path\`/\`glob\` filters and \`offset\` paging). Then inspect the changes with \`yi_call({"action":"review.diff","args":{...}})\` (batch files with \`paths\` or \`fileOffset\`/\`fileLimit\`) or read-only git commands such as \`${diffCmd}\`, and use your own native read/grep/glob tools for surrounding code.`;
  }

  const langRule = opts.zh ? 'Write all titles, summaries, and suggestions in concise Chinese.' : 'Write all titles, summaries, and suggestions in concise English.';
  const focusLine = opts.focus?.trim() ? `\nExtra review focus from the user: ${opts.focus.trim()}` : '';
  const diffBlock = opts.prefedDiff ? `\n<yi-review-diff>\n${opts.prefedDiff.trim()}\n</yi-review-diff>` : '';

  return [
    `You are performing a code review of ${scopeDesc} (${opts.filesCount} changed files).`,
    `Do NOT edit, write, delete, or commit any files unless explicitly asked in a follow-up. ${toolGuidance}`,
    fileScopeBlock,
    `Focus on real bugs, logic errors, security/safety issues, race conditions, regressions, and edge cases. Skip trivial style nitpicks unless important.`,
    langRule,
    focusLine,
    diffBlock,
    '',
    'Provide a brief summary first, then ALWAYS submit findings via `yi_call({"action":"review.submit_findings","args":{"prose":"...","findings":[...]}})` if available AND end your response with a fenced JSON block tagged `yi-review-json` containing an array of findings (or `[]` if no issues found):',
    '```yi-review-json',
    '[',
    '  {',
    '    "severity": "high" | "medium" | "low",',
    '    "title": "short issue title",',
    '    "file": "repo/relative/path.ext",',
    '    "line": 42,',
    '    "summary": "why this is a problem",',
    '    "suggestion": "concrete fix"',
    '  }',
    ']',
    '```',
  ]
    .filter((l, i, arr) => l !== '' || (i > 0 && arr[i - 1] !== ''))
    .join('\n');
}

export function ReviewLaunchDialog({
  hostId,
  cwd,
  parentSessionId,
  currentAgent,
  currentTool,
  parentPermissionMode,
  currentBranch,
  branchesInfo,
  defaultScope,
  branchBase,
  branchMergeBase,
  uncommittedCount,
  branchCount,
  preset,
  onStarted,
  onClose,
}: {
  hostId: string;
  cwd: string;
  parentSessionId: string;
  currentAgent?: AgentId | null;
  currentTool?: ToolKind;
  parentPermissionMode?: string | null;
  currentBranch?: string;
  branchesInfo?: BranchesResult | null;
  defaultScope: ReviewScope;
  branchBase?: string;
  branchMergeBase?: string;
  uncommittedCount: number;
  branchCount: number;
  preset?: ReviewLaunchPreset | null;
  onStarted: (reviewSessionId: string) => void;
  onClose: () => void;
}) {
  const [, lang] = useLang();
  useBack(true, onClose);
  const hostStatusObj = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status);
  const connected = hostStatusObj?.status === 'connected';
  const hostAgentsList = hostStatusObj?.hello?.agents;
  const availableAgents = useMemo<AgentCatalogItem[]>(() => {
    return resolveHostAgentCatalog(hostStatusObj?.hello).filter(
      (a) => a.category === 'ai' && a.enabled && a.available && a.capabilities.structured,
    );
  }, [hostStatusObj?.hello]);
  const effectiveCurrentAgent =
    currentAgent ??
    (currentTool && currentTool !== 'shell' && currentTool !== 'files' && currentTool !== 'browser' && currentTool !== 'acp'
      ? currentTool
      : null);
  const [initialAgent] = useState<AgentId>(
    () => pickReviewerAgent(hostId, effectiveCurrentAgent) ?? availableAgents[0]?.id ?? 'claude',
  );
  const readSavedPref = (aid: AgentId): ReviewModelPref =>
    lsGet<Record<string, ReviewModelPref>>(REVIEW_MODEL_PREFS_KEY, {})[`${hostId}::${aid}`] ?? {};
  const [agentId, setAgentId] = useState<AgentId>(initialAgent);
  const { tool, acpAgentId } = splitAgentId(agentId);
  const selectedAgent = availableAgents.find((a) => a.id === agentId);
  const [perm, setPerm] = useState<string>(() => inheritPermMode(initialAgent, parentPermissionMode, 'structured', hostAgentsList));
  const [permTouched, setPermTouched] = useState(false);
  const [permOpen, setPermOpen] = useState(false);
  const [model, setModel] = useState<string>(() => (readSavedPref(initialAgent).model ?? '').split('[')[0]);
  const [effort, setEffort] = useState<string>(() => readSavedPref(initialAgent).effort ?? '');
  const [config, setConfig] = useState<Record<string, string>>(() => readSavedPref(initialAgent).config ?? {});
  const [models, setModels] = useState<ModelOption[] | null>(null);
  const [modelsRetry, setModelsRetry] = useState(0);
  const [cfgOptions, setCfgOptions] = useState<ModelConfigOption[] | null>(null);
  const draftPrefsRef = useRef<Record<string, ReviewModelPref>>({});
  const cwdRef = useRef(cwd);
  cwdRef.current = cwd;
  const [scope, setScope] = useState<ReviewScope>(() => preset?.scope ?? defaultScope);
  const [uncommittedFilter, setUncommittedFilter] = useState<UncommittedFilter>(() => preset?.uncommittedFilter ?? 'all');
  const headTarget = currentBranch && currentBranch !== 'HEAD' ? currentBranch : 'HEAD';
  const [base, setBase] = useState<string>(() => preset?.base ?? branchBase ?? branchesInfo?.defaultBranch ?? '');
  const [target, setTarget] = useState<string>(() => preset?.target ?? headTarget);
  const [includeUncommitted, setIncludeUncommitted] = useState<boolean>(() => preset?.includeUncommitted ?? false);
  const [branchPicker, setBranchPicker] = useState<'base' | 'target' | null>(null);
  const [branchSearch, setBranchSearch] = useState('');

  const [selectedCommits, setSelectedCommits] = useState<string[]>(() => preset?.commits ?? []);
  const [commitMetaMap, setCommitMetaMap] = useState<Record<string, CommitInfo>>(() => {
    const m: Record<string, CommitInfo> = {};
    for (const c of preset?.commitInfos ?? []) m[c.hash] = c;
    return m;
  });
  const [commitPickerMode, setCommitPickerMode] = useState<'single' | 'multi' | null>(null);
  const [commitSearch, setCommitSearch] = useState('');
  const [debouncedCommitSearch, setDebouncedCommitSearch] = useState('');
  const [recentCommits, setRecentCommits] = useState<CommitInfo[]>([]);
  const [searchedCommits, setSearchedCommits] = useState<CommitInfo[]>([]);
  const [commitsLoading, setCommitsLoading] = useState(false);

  const [rangeInput, setRangeInput] = useState<string>(() => preset?.range ?? '');
  const [debouncedRange, setDebouncedRange] = useState<string>(() => preset?.range ?? '');

  const [uncommittedCounts, setUncommittedCounts] = useState<{ all: number; tracked: number; staged: number } | null>(null);
  const [scopeRes, setScopeRes] = useState<ReviewScopeResult | null>(null);
  const [scopeLoading, setScopeLoading] = useState(false);
  const [legacyDaemon, setLegacyDaemon] = useState(false);

  const [filesExpanded, setFilesExpanded] = useState(false);
  const [excluded, setExcluded] = useState<Set<string>>(() => new Set());
  const [fileFilter, setFileFilter] = useState('');
  const [fileLimit, setFileLimit] = useState(150);

  const [focus, setFocus] = useState('');
  const [starting, setStarting] = useState(false);
  const scopeReqId = useRef(0);
  const commitReqId = useRef(0);

  // Backfill base branch if branchesInfo arrives after dialog opens
  useEffect(() => {
    if (!base && branchesInfo?.defaultBranch) {
      setBase(branchesInfo.defaultBranch);
    }
  }, [base, branchesInfo?.defaultBranch]);

  const readModelPref = (aid: AgentId): ReviewModelPref => {
    return draftPrefsRef.current[aid] ?? lsGet<Record<string, ReviewModelPref>>(REVIEW_MODEL_PREFS_KEY, {})[`${hostId}::${aid}`] ?? {};
  };

  const selectAgent = (nextAgent: AgentId) => {
    if (nextAgent === agentId) return;
    draftPrefsRef.current[agentId] = { model, effort, config };
    const next = readModelPref(nextAgent);
    setAgentId(nextAgent);
    setModel((next.model ?? '').split('[')[0]);
    setEffort(next.effort ?? '');
    setConfig(next.config ?? {});
    setPerm((cur) => inheritPermMode(nextAgent, permTouched ? cur : parentPermissionMode, 'structured', hostAgentsList));
  };

  // Load available models for the chosen reviewer agent
  useEffect(() => {
    setModels(null);
    if (!hostId || !connected || availableAgents.length === 0) return;
    let alive = true;
    rpc<ModelOption[]>(hostId, 'agents.models', {
      agent: agentId,
      tool,
      ...(acpAgentId ? { acpAgentId } : {}),
    })
      .then((m) => alive && setModels(m))
      .catch(() => alive && setModels([]));
    return () => {
      alive = false;
    };
  }, [hostId, agentId, tool, acpAgentId, connected, availableAgents.length, modelsRetry]);

  // Load dynamic model parameters for agents declaring `modelConfig` capability
  const supportsModelConfig = agentCaps(agentId, hostAgentsList).modelConfig;
  const configModel = supportsModelConfig && connected ? model : '';
  useEffect(() => {
    setCfgOptions(null);
    if (!hostId || !configModel) return;
    let alive = true;
    rpc<ModelConfigOption[]>(hostId, 'agents.modelConfig', {
      agent: agentId,
      tool,
      ...(acpAgentId ? { acpAgentId } : {}),
      model: configModel,
      cwd: cwdRef.current.trim(),
    })
      .then((o) => alive && setCfgOptions(o))
      .catch(() => alive && setCfgOptions([]));
    return () => {
      alive = false;
    };
  }, [hostId, agentId, tool, acpAgentId, configModel]);

  const shownConfig = useMemo(() => {
    if (!configModel || !cfgOptions) return undefined;
    const chosen = pickModelConfig(cfgOptions, config);
    return cfgOptions.map((o) => (chosen[o.id] ? { ...o, currentValue: chosen[o.id] } : o));
  }, [configModel, cfgOptions, config]);

  const modelList = useMemo(() => {
    if (!models) return null;
    if (models.some((m) => m.id === 'default')) return models;
    return [{ id: '', name: tn('toolDefault'), efforts: models[0]?.efforts, defaultEffort: models[0]?.defaultEffort }, ...models];
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [models, lang]);
  const curModel = modelList?.find((x) => x.id === model) ?? (!model ? modelList?.[0] : undefined);
  const effortList = curModel?.efforts ?? [];
  const sendEffort = effort && (models === null || effortList.includes(effort)) ? effort : '';

  // Debounce custom range typing
  useEffect(() => {
    const t = setTimeout(() => setDebouncedRange(rangeInput), 260);
    return () => clearTimeout(t);
  }, [rangeInput]);

  // Debounce commit search typing
  useEffect(() => {
    const t = setTimeout(() => setDebouncedCommitSearch(commitSearch), 220);
    return () => clearTimeout(t);
  }, [commitSearch]);

  // Load recent commits when entering commits mode
  useEffect(() => {
    if (scope !== 'commits' || recentCommits.length > 0) return;
    setCommitsLoading(true);
    rpc<{ commits: CommitInfo[] }>(hostId, 'git.log', { cwd, skip: 0, limit: 50 })
      .then((r) => {
        const list = r.commits ?? [];
        setRecentCommits(list);
        setCommitMetaMap((cur) => {
          const next = { ...cur };
          for (const c of list) next[c.hash] = c;
          return next;
        });
      })
      .catch(() => {})
      .finally(() => setCommitsLoading(false));
  }, [scope, hostId, cwd, recentCommits.length]);

  // Search commit history on server when user types a query
  useEffect(() => {
    const q = debouncedCommitSearch.trim();
    if (commitPickerMode === null || !q) {
      setSearchedCommits([]);
      return;
    }
    const reqId = ++commitReqId.current;
    setCommitsLoading(true);
    rpc<{ commits: CommitInfo[] }>(hostId, 'git.log', { cwd, skip: 0, limit: 50, query: q })
      .then((r) => {
        if (reqId !== commitReqId.current) return;
        const list = r.commits ?? [];
        setSearchedCommits(list);
        setCommitMetaMap((cur) => {
          const next = { ...cur };
          for (const c of list) next[c.hash] = c;
          return next;
        });
      })
      .catch(() => {})
      .finally(() => {
        if (reqId === commitReqId.current) setCommitsLoading(false);
      });
  }, [commitPickerMode, debouncedCommitSearch, hostId, cwd]);

  const commitsKey = selectedCommits.join(',');
  const scopeKey =
    scope === 'uncommitted'
      ? `uncommitted:${uncommittedFilter}`
      : scope === 'branch'
        ? `branch:${base}:${target}:${includeUncommitted ? 1 : 0}`
        : scope === 'commits'
          ? `commits:${commitsKey}`
          : `range:${debouncedRange.trim()}`;

  // Reset manual exclusions whenever the active review scope changes
  useEffect(() => {
    setExcluded(new Set());
    setFileFilter('');
    setFileLimit(150);
  }, [scopeKey]);

  // Fetch file list and stats for the active scope
  useEffect(() => {
    if (scope === 'commits' && selectedCommits.length === 0) {
      scopeReqId.current++;
      setScopeRes(null);
      setScopeLoading(false);
      return;
    }
    if (scope === 'range' && !debouncedRange.trim()) {
      scopeReqId.current++;
      setScopeRes(null);
      setScopeLoading(false);
      return;
    }
    const reqId = ++scopeReqId.current;
    setScopeRes((cur) => (cur && cur.mode === scope && !cur.error ? cur : null));
    setScopeLoading(true);
    const params: Record<string, unknown> = { cwd, mode: scope, diff: false };
    if (scope === 'uncommitted') {
      params.uncommittedFilter = uncommittedFilter;
    } else if (scope === 'branch') {
      if (base.trim()) params.base = base.trim();
      if (target.trim()) params.target = target.trim();
      params.includeUncommitted = includeUncommitted;
    } else if (scope === 'commits') {
      params.commits = selectedCommits;
    } else if (scope === 'range') {
      params.range = debouncedRange.trim();
    }

    rpc<ReviewScopeResult>(hostId, 'git.reviewScope', params)
      .then((r) => {
        if (reqId !== scopeReqId.current) return;
        setLegacyDaemon(false);
        setScopeRes(r);
        setScopeLoading(false);
        if (r.counts) setUncommittedCounts(r.counts);
        if (r.commits?.length) {
          setCommitMetaMap((cur) => {
            const next = { ...cur };
            for (const c of r.commits!) next[c.hash] = c;
            return next;
          });
        }
      })
      .catch((e) => {
        if (reqId !== scopeReqId.current) return;
        const msg = rpcErrorMessage(e);
        if (isUnknownMethod(e)) {
          setLegacyDaemon(true);
          setScopeRes(null);
        } else {
          setScopeRes({ repo: null, mode: scope, files: [], error: msg });
        }
        setScopeLoading(false);
      });
  }, [hostId, cwd, scope, uncommittedFilter, base, target, includeUncommitted, commitsKey, debouncedRange]); // eslint-disable-line react-hooks/exhaustive-deps

  const targetIsHead = target === 'HEAD' || (!!currentBranch && currentBranch !== 'HEAD' && target === currentBranch);
  const scopeFiles = scopeRes?.files ?? [];
  const includedFiles = useMemo(() => scopeFiles.filter((f) => !excluded.has(f.path)), [scopeFiles, excluded]);
  const excludedFiles = useMemo(() => scopeFiles.filter((f) => excluded.has(f.path)), [scopeFiles, excluded]);

  const includedTotals = useMemo(() => {
    let added = 0;
    let deleted = 0;
    let any = false;
    for (const f of includedFiles) {
      if (f.added != null || f.deleted != null) any = true;
      added += f.added ?? 0;
      deleted += f.deleted ?? 0;
    }
    return { added, deleted, any };
  }, [includedFiles]);

  const filteredPreviewFiles = useMemo(() => {
    const q = fileFilter.trim().toLowerCase();
    if (!q) return scopeFiles;
    return scopeFiles.filter((f) => f.path.toLowerCase().includes(q));
  }, [scopeFiles, fileFilter]);

  const { filteredLocalBranches, filteredRemoteBranches } = useMemo(() => {
    const q = branchSearch.trim().toLowerCase();
    const local = (branchesInfo?.branches ?? []).filter((b) => !q || b.name.toLowerCase().includes(q));
    const remote = (branchesInfo?.remoteBranches ?? []).filter((name) => !q || name.toLowerCase().includes(q));
    return { filteredLocalBranches: local, filteredRemoteBranches: remote };
  }, [branchesInfo, branchSearch]);

  const displayedCommits = debouncedCommitSearch.trim() ? searchedCommits : recentCommits;
  const typedHex = commitSearch.trim();
  const canAddDirectHash =
    /^[0-9a-f]{4,40}$/i.test(typedHex) &&
    !displayedCommits.some((c) => c.hash.toLowerCase().startsWith(typedHex.toLowerCase()));

  const legacyFilesCount = scope === 'branch' && branchMergeBase ? branchCount : uncommittedCount;
  const effectiveFilesCount = legacyDaemon ? legacyFilesCount : includedFiles.length;
  const rangePending = scope === 'range' && rangeInput.trim() !== debouncedRange.trim();

  const canStart =
    !starting &&
    availableAgents.length > 0 &&
    !scopeLoading &&
    !rangePending &&
    !scopeRes?.error &&
    (legacyDaemon
      ? scope === 'uncommitted' || (scope === 'branch' && !!branchMergeBase)
      : (scope !== 'commits' || selectedCommits.length > 0) &&
        (scope !== 'range' || !!debouncedRange.trim()) &&
        includedFiles.length > 0);

  const toggleFile = (path: string) => {
    setExcluded((cur) => {
      const next = new Set(cur);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
  };

  const excludeLargeFiles = () => {
    const matches = scopeFiles.filter((f) => isLargeOrNoiseFile(f));
    if (!matches.length) {
      toast(tx('reviewNoLargeFilesFound'));
      return;
    }
    setExcluded((cur) => {
      const next = new Set(cur);
      for (const m of matches) next.add(m.path);
      return next;
    });
    setFilesExpanded(true);
    toast(tx('reviewLargeFilesExcluded', { n: matches.length }));
  };

  const excludeMatchedFiles = () => {
    if (!filteredPreviewFiles.length) return;
    setExcluded((cur) => {
      const next = new Set(cur);
      for (const f of filteredPreviewFiles) next.add(f.path);
      return next;
    });
  };

  const pickBranchRef = (name: string) => {
    if (branchPicker === 'base') setBase(name);
    else if (branchPicker === 'target') setTarget(name);
    setBranchPicker(null);
    setBranchSearch('');
  };

  const pickCommitItem = (hash: string) => {
    if (commitPickerMode === 'multi') {
      setSelectedCommits((cur) => (cur.includes(hash) ? cur.filter((x) => x !== hash) : [...cur, hash]));
    } else {
      setSelectedCommits([hash]);
      setCommitPickerMode(null);
      setCommitSearch('');
    }
  };

  const pickRecentN = (n: number) => {
    const hashes = recentCommits.slice(0, n).map((c) => c.hash);
    if (!hashes.length) return;
    setSelectedCommits(hashes);
    setCommitPickerMode(null);
    setCommitSearch('');
  };

  const scopeLabel = useMemo(() => {
    if (scope === 'uncommitted') {
      if (uncommittedFilter === 'tracked') return tx('reviewScopeUncommittedTracked');
      if (uncommittedFilter === 'staged') return tx('reviewScopeUncommittedStaged');
      return tx('diffScopeUncommitted');
    }
    if (scope === 'branch') {
      const b = scopeRes?.base || base || branchBase || 'HEAD';
      const t = scopeRes?.target || target || headTarget;
      return `${b} ← ${t}${includeUncommitted && targetIsHead ? ` + ${tx('diffScopeUncommitted')}` : ''}`;
    }
    if (scope === 'commits') {
      if (selectedCommits.length === 1) {
        return tx('reviewScopeCommitSingle', { short: selectedCommits[0].slice(0, 7) });
      }
      return tx('reviewScopeCommitsMulti', { n: selectedCommits.length });
    }
    return debouncedRange.trim() || tx('reviewModeRange');
  }, [scope, uncommittedFilter, scopeRes?.base, scopeRes?.target, base, branchBase, target, headTarget, includeUncommitted, targetIsHead, selectedCommits, debouncedRange, lang]);

  const start = async () => {
    if (!canStart) return;
    setStarting(true);
    try {
      const effScope: ReviewScope = legacyDaemon
        ? scope === 'branch' && branchMergeBase
          ? 'branch'
          : 'uncommitted'
        : scope;
      const effectivePerm = inheritPermMode(agentId, perm, 'structured', hostAgentsList);
      const resolvedBase = scopeRes?.base || base || branchBase;
      const resolvedTarget = scopeRes?.target || target || headTarget;
      const resolvedCommits = scopeRes?.commits?.length ? scopeRes.commits.map((c) => c.hash) : selectedCommits;
      const resolvedIncludeUncommitted = effScope === 'branch' ? (legacyDaemon ? true : (scopeRes?.includeUncommitted ?? false)) : undefined;
      const incPaths = legacyDaemon ? undefined : includedFiles.map((f) => f.path);
      const excPaths = legacyDaemon ? undefined : excludedFiles.map((f) => f.path);

      // Pre-feed small diffs directly into the prompt so the reviewer doesn't even need a diff tool call.
      let prefedDiff: string | undefined;
      let prefedOmittedFiles: string[] | undefined;
      const lineTotal = includedTotals.added + includedTotals.deleted;
      if (!legacyDaemon && includedFiles.length > 0 && includedFiles.length <= PREFED_MAX_FILES && lineTotal <= PREFED_MAX_LINES) {
        try {
          const diffParams: Record<string, unknown> = { cwd, mode: effScope, diff: true, paths: incPaths };
          if (effScope === 'uncommitted') diffParams.uncommittedFilter = uncommittedFilter;
          else if (effScope === 'branch') {
            if (resolvedBase) diffParams.base = resolvedBase;
            if (resolvedTarget) diffParams.target = resolvedTarget;
            diffParams.includeUncommitted = resolvedIncludeUncommitted ?? false;
          } else if (effScope === 'commits') {
            diffParams.commits = resolvedCommits;
          } else if (effScope === 'range') {
            diffParams.range = debouncedRange.trim();
          }
          const diffRes = await rpc<ReviewScopeResult>(hostId, 'git.reviewScope', diffParams);
          const parts: string[] = [];
          const omittedPaths: string[] = [];
          const seenPaths = new Set<string>();
          let totalChars = 0;
          let overBudget = false;
          for (const f of diffRes.files ?? []) {
            seenPaths.add(f.path);
            const displayPath = f.oldPath ? `${f.oldPath} -> ${f.path}` : f.path;
            if (f.binary) {
              const b = `=== [${f.status}] ${displayPath} (binary file) ===\n`;
              totalChars += b.length;
              if (totalChars > PREFED_MAX_CHARS) {
                overBudget = true;
                break;
              }
              parts.push(b);
              continue;
            }
            const d = f.diff ?? '';
            if (!d.trim()) {
              omittedPaths.push(f.path);
              continue;
            }
            const block = `=== [${f.status}] ${displayPath} ===\n${d.endsWith('\n') ? d : d + '\n'}`;
            totalChars += block.length;
            if (totalChars > PREFED_MAX_CHARS) {
              overBudget = true;
              break;
            }
            parts.push(block);
          }
          if (!overBudget) {
            for (const p of incPaths ?? []) {
              if (!seenPaths.has(p)) omittedPaths.push(p);
            }
            if (parts.length > 0) {
              prefedDiff = parts.join('\n');
              if (omittedPaths.length > 0) prefedOmittedFiles = omittedPaths;
            }
          }
        } catch {
          prefedDiff = undefined;
          prefedOmittedFiles = undefined;
        }
      }

      const reviewPayload: ReviewSessionMeta = {
        scope: effScope,
        ...(effScope === 'uncommitted' ? { uncommittedFilter } : {}),
        ...(resolvedBase ? { base: resolvedBase } : {}),
        ...(effScope === 'branch' && resolvedTarget ? { target: resolvedTarget } : {}),
        ...(resolvedIncludeUncommitted !== undefined ? { includeUncommitted: resolvedIncludeUncommitted } : {}),
        ...(scopeRes?.mergeBase ?? branchMergeBase ? { mergeBase: (scopeRes?.mergeBase ?? branchMergeBase)! } : {}),
        ...(scopeRes?.baseRev ? { baseRev: scopeRes.baseRev } : {}),
        ...(scopeRes?.endRev ? { endRev: scopeRes.endRev } : {}),
        ...(effScope === 'commits' ? { commits: resolvedCommits } : {}),
        ...(scopeRes?.contiguous !== undefined ? { contiguous: scopeRes.contiguous } : {}),
        ...(effScope === 'range' ? { rangeExpr: debouncedRange.trim() } : {}),
        scopeLabel,
        ...(incPaths ? { includedFiles: incPaths } : {}),
        ...(excPaths ? { excludedFiles: excPaths } : {}),
        ...(!legacyDaemon ? { totalFilesCount: scopeFiles.length } : {}),
      };

      const chosenModelConfig = configModel ? pickModelConfig(cfgOptions, config) : undefined;
      const reviewerLabel = selectedAgent?.displayName || TOOL_LABEL[tool] || agentId;
      const notesClientMcp = getSideChatNotesClientMcp(
        hostId,
        agentId,
        selectedAgent?.capabilities.mcp ?? agentCaps(agentId, hostAgentsList).mcp,
      );
      const disableInheritClientMcp = isNotesMcpDisabled();
      const created = await rpc<SessionInfo>(hostId, 'session.create', {
        agent: agentId,
        tool,
        ...(acpAgentId ? { acpAgentId } : {}),
        cwd,
        mode: 'structured',
        parentId: parentSessionId,
        sideChat: true,
        permissionMode: effectivePerm,
        model: model || undefined,
        effort: sendEffort || undefined,
        modelConfig: chosenModelConfig,
        title: tx('reviewSessionTitle', { tool: reviewerLabel, scope: scopeLabel }),
        review: reviewPayload,
        ...(notesClientMcp ? { clientMcp: notesClientMcp } : {}),
        ...(disableInheritClientMcp ? { inheritParentClientMcp: false } : {}),
      });
      recordAgentUse(agentId);

      const savedPrefs = lsGet<Record<string, ReviewModelPref>>(REVIEW_MODEL_PREFS_KEY, {});
      savedPrefs[`${hostId}::${agentId}`] = {
        model,
        effort: sendEffort,
        ...(configModel ? { config: cfgOptions ? chosenModelConfig : config } : {}),
      };
      lsSet(REVIEW_MODEL_PREFS_KEY, savedPrefs);

      setReviewMeta({
        sessionId: created.id,
        parentSessionId,
        tool,
        acpAgentId,
        acpAgentName: selectedAgent?.custom ? selectedAgent.displayName : undefined,
        scope: effScope,
        uncommittedFilter: effScope === 'uncommitted' ? uncommittedFilter : undefined,
        base: resolvedBase,
        target: effScope === 'branch' ? resolvedTarget : undefined,
        includeUncommitted: resolvedIncludeUncommitted,
        mergeBase: scopeRes?.mergeBase ?? branchMergeBase,
        baseRev: scopeRes?.baseRev ?? undefined,
        endRev: scopeRes?.endRev ?? undefined,
        commits: effScope === 'commits' ? resolvedCommits : undefined,
        contiguous: scopeRes?.contiguous,
        rangeExpr: effScope === 'range' ? debouncedRange.trim() : undefined,
        scopeLabel,
        includedFiles: incPaths,
        excludedFiles: excPaths,
        includedFilesCount: legacyDaemon ? undefined : includedFiles.length,
        totalFilesCount: legacyDaemon ? undefined : scopeFiles.length,
        cwd,
      });
      setActiveReviewId(hostId, parentSessionId, created.id);

      const prompt = buildReviewPrompt({
        scope: effScope,
        uncommittedFilter,
        base: resolvedBase,
        target: resolvedTarget,
        includeUncommitted: resolvedIncludeUncommitted ?? true,
        mergeBase: scopeRes?.mergeBase ?? branchMergeBase,
        baseRev: scopeRes?.baseRev ?? undefined,
        endRev: scopeRes?.endRev ?? undefined,
        commits: resolvedCommits,
        contiguous: scopeRes?.contiguous,
        rangeExpr: debouncedRange.trim(),
        includedFiles: incPaths,
        excludedFiles: excPaths,
        focus,
        filesCount: effectiveFilesCount,
        prefedDiff,
        prefedOmittedFiles,
        legacyDaemon,
        zh: !isEn(),
      });
      await rpc(hostId, 'session.send', { sessionId: created.id, text: prompt, queue: true });
      onStarted(created.id);
      onClose();
    } catch (e) {
      errorToast(e);
      setStarting(false);
    }
  };

  const uncommittedBadgeCount = uncommittedCounts?.all ?? uncommittedCount;
  const previewNames = includedFiles
    .slice(0, 3)
    .map((f) => f.path.slice(f.path.lastIndexOf('/') + 1))
    .join(', ');
  const defaultBaseCand = branchesInfo?.defaultBranch;

  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal wp-review-modal" onClick={(e) => e.stopPropagation()}>
        <div className="modal-head">
          <div className="row">
            <Icon name="aiReview" size={16} />
            <h3>{tx('crossToolReviewTitle')}</h3>
          </div>
          <button type="button" className="icon-btn" onClick={onClose} title={tx('close')}>
            <Icon name="x" size={15} />
          </button>
        </div>

        <div className="wp-review-form">
          <div className="wp-review-field">
            <span>{tx('reviewToolLabel')}</span>
            <AgentPicker
              items={availableAgents}
              value={agentId}
              disabled={availableAgents.length === 0}
              onSelect={(id) => selectAgent(id)}
              renderBadge={(item) =>
                effectiveCurrentAgent && item.id !== effectiveCurrentAgent ? (
                  <span className="wp-review-badge">{tx('crossToolBadge')}</span>
                ) : item.custom ? (
                  <span className="ap-badge">{tap('acpBadge')}</span>
                ) : null
              }
              renderTrigger={({ open, toggle, ref, selected }) => {
                const disp = selected ?? availableAgents[0];
                const isCross = !!effectiveCurrentAgent && agentId !== effectiveCurrentAgent;
                return (
                  <button
                    ref={ref}
                    type="button"
                    className={`ap-trigger ap-trigger-review${open ? ' is-open' : ''}`}
                    disabled={availableAgents.length === 0}
                    aria-expanded={open}
                    aria-haspopup="dialog"
                    onClick={toggle}
                  >
                    {disp && (
                      <ToolBadge
                        tool={disp.custom ? 'acp' : disp.id}
                        size={15}
                        label={disp.displayName}
                        color={disp.color}
                      />
                    )}
                    <span className="truncate">{disp?.displayName ?? agentId}</span>
                    {isCross && <span className="wp-review-badge">{tx('crossToolBadge')}</span>}
                    {availableAgents.length > 1 && (
                      <span className="ap-trigger-meta">
                        {tap('availableCount', { count: availableAgents.length })}
                      </span>
                    )}
                    <Icon name="down" size={11} />
                  </button>
                );
              }}
            />
          </div>

          <div className="wp-review-row-fields">
            <div className="wp-review-field wp-review-field-grow">
              <span>{tx('reviewModelLabel')}</span>
              <div className="wp-review-model-row">
                <ModelMenu
                  tool={agentId}
                  agents={hostAgentsList}
                  model={model}
                  effort={sendEffort}
                  models={modelList}
                  resetKey={`${hostId}/${agentId}`}
                  portal
                  onOpen={() => {
                    if (models && models.length === 0) setModelsRetry((n) => n + 1);
                  }}
                  onModel={(id) => {
                    setModel(id);
                    const m = modelList?.find((x) => x.id === id);
                    if (effort && m && !(m.efforts ?? []).includes(effort)) setEffort('');
                  }}
                  onEffort={setEffort}
                  configOptions={shownConfig}
                  configPending={!!configModel && cfgOptions === null}
                  onConfig={(id, value) => setConfig((c) => ({ ...c, [id]: value }))}
                  onCustom={async () => {
                    const v = (await askText({ title: tn('model'), value: model, placeholder: tn('leaveEmptyForToolDefault') }))?.trim();
                    if (v !== undefined) setModel(v);
                  }}
                />
                {models === null && connected && availableAgents.length > 0 && (
                  <span className="wp-review-model-loading muted small">
                    <span className="spinner mini" />
                    <span>{tx('reviewLoadingModels')}</span>
                  </span>
                )}
              </div>
            </div>

            <div className="wp-review-field">
              <span>{tx('reviewPermLabel')}</span>
              <div className="wp-review-perm-row">
                <PermPicker
                  tool={agentId}
                  agents={hostAgentsList}
                  mode="structured"
                  value={perm}
                  onChange={(m) => {
                    setPerm(m);
                    setPermTouched(true);
                  }}
                  open={permOpen}
                  setOpen={setPermOpen}
                  portal
                />
              </div>
            </div>
          </div>

          <div className="wp-review-scope-box">
            <div className="wp-review-scope-top">
              <span>{tx('reviewScopeLabel')}</span>
              <span className="muted small">{tx('reviewScopeHintOptionB')}</span>
            </div>

            <div className="wp-review-mode-tabs">
              <button
                type="button"
                className={`wp-review-mode-tab ${scope === 'uncommitted' ? 'active' : ''}`}
                onClick={() => {
                  setScope('uncommitted');
                  setBranchPicker(null);
                  setCommitPickerMode(null);
                }}
              >
                <span>{tx('reviewModeUncommitted')}</span>
                <span className="wp-review-count">{uncommittedBadgeCount}</span>
              </button>
              <button
                type="button"
                className={`wp-review-mode-tab ${scope === 'branch' ? 'active' : ''}`}
                onClick={() => {
                  setScope('branch');
                  setCommitPickerMode(null);
                }}
              >
                <span>{tx('reviewModeBranch')}</span>
              </button>
              <button
                type="button"
                className={`wp-review-mode-tab ${scope === 'commits' ? 'active' : ''}`}
                disabled={legacyDaemon}
                onClick={() => {
                  setScope('commits');
                  setBranchPicker(null);
                  if (selectedCommits.length === 0) setCommitPickerMode('single');
                }}
              >
                <span>{tx('reviewModeCommits')}</span>
              </button>
              <button
                type="button"
                className={`wp-review-mode-tab ${scope === 'range' ? 'active' : ''}`}
                disabled={legacyDaemon}
                onClick={() => {
                  setScope('range');
                  setBranchPicker(null);
                  setCommitPickerMode(null);
                }}
              >
                <span>{tx('reviewModeRange')}</span>
              </button>
            </div>

            {scope === 'uncommitted' && !legacyDaemon && (
              <div className="wp-review-subfilters">
                <button
                  type="button"
                  className={`wp-review-chip ${uncommittedFilter === 'all' ? 'active' : ''}`}
                  onClick={() => setUncommittedFilter('all')}
                >
                  <span>{tx('reviewFilterAll')}</span>
                  {uncommittedCounts && <span className="wp-review-count">{uncommittedCounts.all}</span>}
                </button>
                <button
                  type="button"
                  className={`wp-review-chip ${uncommittedFilter === 'tracked' ? 'active' : ''}`}
                  onClick={() => setUncommittedFilter('tracked')}
                >
                  <span>{tx('reviewFilterTracked')}</span>
                  {uncommittedCounts && <span className="wp-review-count">{uncommittedCounts.tracked}</span>}
                </button>
                <button
                  type="button"
                  className={`wp-review-chip ${uncommittedFilter === 'staged' ? 'active' : ''}`}
                  onClick={() => setUncommittedFilter('staged')}
                >
                  <span>{tx('reviewFilterStaged')}</span>
                  {uncommittedCounts && <span className="wp-review-count">{uncommittedCounts.staged}</span>}
                </button>
              </div>
            )}

            {scope === 'branch' && (
              <>
                <div className="wp-review-compare-bar">
                  <button
                    type="button"
                    className={`wp-review-ref-btn ${branchPicker === 'base' ? 'active' : ''}`}
                    onClick={() => {
                      setBranchSearch('');
                      setBranchPicker((v) => (v === 'base' ? null : 'base'));
                    }}
                    title={base || branchesInfo?.defaultBranch || 'HEAD'}
                  >
                    <span className="muted">{tx('reviewBaseLabel')}</span>
                    <span className="mono truncate">{base || branchesInfo?.defaultBranch || '…'}</span>
                    <Icon name="down" size={12} />
                  </button>
                  <button
                    type="button"
                    className="wp-review-swap-btn"
                    title={tx('reviewSwapBranches')}
                    disabled={!base || !target || base === target}
                    onClick={() => {
                      const prevBase = base;
                      setBase(target);
                      setTarget(prevBase);
                      setBranchPicker(null);
                    }}
                  >
                    <Icon name="back" size={13} />
                  </button>
                  <button
                    type="button"
                    className={`wp-review-ref-btn ${branchPicker === 'target' ? 'active' : ''}`}
                    onClick={() => {
                      setBranchSearch('');
                      setBranchPicker((v) => (v === 'target' ? null : 'target'));
                    }}
                    title={target}
                  >
                    <span className="muted">{tx('reviewTargetLabel')}</span>
                    <span className="mono truncate">{target}</span>
                    <Icon name="down" size={12} />
                  </button>
                  <label
                    className={`wp-review-uncomm-toggle ${!targetIsHead ? 'disabled' : ''} ${includeUncommitted && targetIsHead ? 'active' : ''}`}
                    title={!targetIsHead ? tx('reviewIncludeUncommittedDisabledTip') : undefined}
                  >
                    <input
                      type="checkbox"
                      checked={targetIsHead && includeUncommitted}
                      disabled={!targetIsHead}
                      onChange={(e) => setIncludeUncommitted(e.target.checked)}
                    />
                    <span>{tx('reviewIncludeUncommitted')}</span>
                  </label>
                </div>

                {branchPicker && (
                  <div className="wp-review-picker">
                    <div className="wp-review-picker-search">
                      <Icon name="search" size={13} />
                      <input
                        autoFocus
                        value={branchSearch}
                        placeholder={tx('reviewSearchBranch')}
                        onChange={(e) => setBranchSearch(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Escape' && !isImeComposing(e)) {
                            e.stopPropagation();
                            setBranchPicker(null);
                          } else if (e.key === 'Enter' && !isImeComposing(e) && branchSearch.trim()) {
                            e.preventDefault();
                            const first = filteredLocalBranches[0]?.name ?? filteredRemoteBranches[0] ?? branchSearch.trim();
                            pickBranchRef(first);
                          }
                        }}
                      />
                      {branchSearch && (
                        <button type="button" className="icon-btn" title={tx('clear')} onClick={() => setBranchSearch('')}>
                          <Icon name="x" size={12} />
                        </button>
                      )}
                    </div>
                    <div className="wp-review-picker-list">
                      {filteredLocalBranches.length > 0 && (
                        <>
                          <div className="wp-review-picker-sec">{tx('localBranchesSection', { count: filteredLocalBranches.length })}</div>
                          {filteredLocalBranches.map((b) => {
                            const active = (branchPicker === 'base' ? base : target) === b.name;
                            return (
                              <button
                                key={b.name}
                                type="button"
                                className={`wp-review-picker-row ${active ? 'active' : ''}`}
                                onClick={() => pickBranchRef(b.name)}
                              >
                                <Icon name="git-branch" size={12} />
                                <span className="mono truncate grow">{b.name}</span>
                                {b.name === branchesInfo?.defaultBranch && <span className="wp-bw-tag">{tx('defaultBranchTag')}</span>}
                                {b.current && <span className="wp-bw-tag">{GIT_HEAD_REF}</span>}
                                {active && <Icon name="check" size={12} />}
                              </button>
                            );
                          })}
                        </>
                      )}
                      {filteredRemoteBranches.length > 0 && (
                        <>
                          <div className="wp-review-picker-sec">{tx('remoteBranchesSection', { count: filteredRemoteBranches.length })}</div>
                          {filteredRemoteBranches.map((name) => {
                            const active = (branchPicker === 'base' ? base : target) === name;
                            return (
                              <button
                                key={name}
                                type="button"
                                className={`wp-review-picker-row ${active ? 'active' : ''}`}
                                onClick={() => pickBranchRef(name)}
                              >
                                <Icon name="git-branch" size={12} />
                                <span className="mono truncate grow">{name}</span>
                                {active && <Icon name="check" size={12} />}
                              </button>
                            );
                          })}
                        </>
                      )}
                      {filteredLocalBranches.length === 0 && filteredRemoteBranches.length === 0 && (
                        branchSearch.trim() ? (
                          <button
                            type="button"
                            className="wp-review-picker-row"
                            onClick={() => pickBranchRef(branchSearch.trim())}
                          >
                            <Icon name="git-branch" size={12} />
                            <span className="mono truncate grow">{tx('reviewUseBranchRef', { ref: branchSearch.trim() })}</span>
                          </button>
                        ) : (
                          <div className="wp-review-picker-empty">{tx('noMatchingBranches')}</div>
                        )
                      )}
                    </div>
                  </div>
                )}
              </>
            )}

            {scope === 'commits' && (
              <>
                <div className="wp-review-commit-bar">
                  <button
                    type="button"
                    className={`wp-review-commit-sel ${commitPickerMode === 'single' ? 'active' : ''}`}
                    onClick={() => setCommitPickerMode((m) => (m === 'single' ? null : 'single'))}
                  >
                    <Icon name="git-commit" size={13} />
                    {selectedCommits.length === 0 ? (
                      <span className="muted truncate grow">{tx('reviewSelectCommitPlaceholder')}</span>
                    ) : selectedCommits.length === 1 ? (
                      <>
                        <span className="wp-review-hash-pill mono">
                          {commitMetaMap[selectedCommits[0]]?.short ?? selectedCommits[0].slice(0, 7)}
                        </span>
                        <span className="truncate grow">
                          {commitMetaMap[selectedCommits[0]]?.subject || selectedCommits[0]}
                        </span>
                      </>
                    ) : (
                      <>
                        <span className="wp-review-hash-pill mono">
                          {commitMetaMap[selectedCommits[0]]?.short ?? selectedCommits[0].slice(0, 7)}
                        </span>
                        <span className="truncate grow">{tx('reviewCommitsSelectedSummary', { n: selectedCommits.length })}</span>
                      </>
                    )}
                    <Icon name={commitPickerMode === 'single' ? 'up' : 'down'} size={12} />
                  </button>
                  <button
                    type="button"
                    className={`wp-review-add-commit-btn ${commitPickerMode === 'multi' ? 'active' : ''}`}
                    onClick={() => setCommitPickerMode((m) => (m === 'multi' ? null : 'multi'))}
                  >
                    {commitPickerMode === 'multi' ? tx('reviewDoneSelecting') : tx('reviewAddCommit')}
                  </button>
                </div>

                {selectedCommits.length > 1 && (
                  <div className="wp-review-commit-chips">
                    {selectedCommits.map((h) => {
                      const info = commitMetaMap[h];
                      return (
                        <span key={h} className="wp-review-commit-chip" title={info?.subject ?? h}>
                          <span className="mono">{info?.short ?? h.slice(0, 7)}</span>
                          <button
                            type="button"
                            title={tx('reviewRemoveCommit')}
                            onClick={() => setSelectedCommits((cur) => cur.filter((x) => x !== h))}
                          >
                            <Icon name="x" size={11} />
                          </button>
                        </span>
                      );
                    })}
                    <button type="button" className="wp-review-link" onClick={() => setSelectedCommits([])}>
                      {tx('clearSelection')}
                    </button>
                  </div>
                )}

                {commitPickerMode !== null && (
                  <div className="wp-review-picker">
                    <div className="wp-review-picker-search">
                      <Icon name="search" size={13} />
                      <input
                        autoFocus
                        value={commitSearch}
                        placeholder={tx('reviewSearchCommits')}
                        onChange={(e) => setCommitSearch(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Escape' && !isImeComposing(e)) {
                            e.stopPropagation();
                            setCommitPickerMode(null);
                          }
                        }}
                      />
                      {commitSearch && (
                        <button type="button" className="icon-btn" title={tx('clear')} onClick={() => setCommitSearch('')}>
                          <Icon name="x" size={12} />
                        </button>
                      )}
                    </div>
                    <div className="wp-review-picker-list">
                      {canAddDirectHash && (
                        <button
                          type="button"
                          className="wp-review-picker-row"
                          onClick={() => pickCommitItem(typedHex)}
                        >
                          <span className="wp-review-hash-pill mono">{typedHex.slice(0, 7)}</span>
                          <span className="grow truncate">{tx('reviewAddCommitHash', { hash: typedHex })}</span>
                        </button>
                      )}
                      {commitsLoading && displayedCommits.length === 0 ? (
                        <div className="wp-review-picker-empty">
                          <span className="spinner mini" /> {tx('loading')}
                        </div>
                      ) : displayedCommits.length === 0 && !canAddDirectHash ? (
                        <div className="wp-review-picker-empty">{tx('reviewNoCommitsFound')}</div>
                      ) : (
                        displayedCommits.map((c) => {
                          const picked = selectedCommits.includes(c.hash);
                          return (
                            <button
                              key={c.hash}
                              type="button"
                              className={`wp-review-picker-row ${picked ? 'active' : ''}`}
                              onClick={() => pickCommitItem(c.hash)}
                            >
                              <span className="wp-review-hash-pill mono">{c.short}</span>
                              <span className="truncate grow">{c.subject}</span>
                              <span className="wp-review-picker-time">{timeAgo(c.time * 1000)}</span>
                              {picked && <Icon name="check" size={12} />}
                            </button>
                          );
                        })
                      )}
                    </div>
                    <div className="wp-review-picker-foot">
                      <span className="muted small">{tx('reviewQuickRange')}</span>
                      <div className="row">
                        {[1, 3, 5].map((n) => (
                          <button
                            key={n}
                            type="button"
                            className="wp-review-chip"
                            disabled={recentCommits.length === 0}
                            onClick={() => pickRecentN(n)}
                          >
                            {tx('reviewLastNCommits', { n })}
                          </button>
                        ))}
                      </div>
                    </div>
                  </div>
                )}
              </>
            )}

            {scope === 'range' && (
              <div className="wp-review-range-box">
                <input
                  type="text"
                  className="mono"
                  value={rangeInput}
                  placeholder={tx('reviewRangePlaceholder')}
                  onChange={(e) => setRangeInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !isImeComposing(e)) {
                      e.preventDefault();
                      setDebouncedRange(rangeInput);
                    }
                  }}
                />
                <div className="wp-review-range-hints">
                  <span className="muted small">{tx('reviewRangeHint')}</span>
                  <div className="wp-review-subfilters">
                    {[
                      'HEAD~1..HEAD',
                      'HEAD~3..HEAD',
                      ...(defaultBaseCand && defaultBaseCand !== currentBranch ? [`${defaultBaseCand}...HEAD`] : []),
                    ].map((expr) => (
                      <button
                        key={expr}
                        type="button"
                        className={`wp-review-chip mono ${rangeInput.trim() === expr ? 'active' : ''}`}
                        onClick={() => {
                          setRangeInput(expr);
                          setDebouncedRange(expr);
                        }}
                      >
                        {expr}
                      </button>
                    ))}
                  </div>
                </div>
              </div>
            )}

            <div className="wp-review-files-box">
              {legacyDaemon ? (
                <div className="wp-review-files-msg muted small">{tx('reviewLegacyDaemonHint')}</div>
              ) : scopeRes?.error || scopeRes?.errorDetail ? (
                <div className="wp-review-scope-err">
                  <Icon name="alert" size={13} />
                  <span>{trErr(scopeRes.error ?? '', scopeRes.errorDetail)}</span>
                </div>
              ) : scopeLoading && !scopeRes ? (
                <div className="wp-review-files-msg muted small">
                  <span className="spinner mini" /> {tx('reviewLoadingScope')}
                </div>
              ) : scope === 'commits' && selectedCommits.length === 0 ? (
                <div className="wp-review-files-msg muted small">{tx('reviewSelectCommitPrompt')}</div>
              ) : scope === 'range' && !debouncedRange.trim() ? (
                <div className="wp-review-files-msg muted small">{tx('reviewEnterRangePrompt')}</div>
              ) : scopeFiles.length === 0 ? (
                <div className="wp-review-files-msg muted small">{tx('reviewNoFilesInScope')}</div>
              ) : (
                <>
                  <div className="wp-review-files-head">
                    <div className="wp-review-files-summary">
                      <span className="wp-review-files-count">
                        {excluded.size > 0
                          ? tx('reviewWillReviewSelectedOfTotal', { n: includedFiles.length, total: scopeFiles.length })
                          : tx('reviewWillReviewFiles', { n: scopeFiles.length })}
                      </span>
                      {includedTotals.any && (
                        <span className="wp-stat">
                          {!!includedTotals.added && <span className="add">+{includedTotals.added}</span>}
                          {!!includedTotals.deleted && <span className="del">−{includedTotals.deleted}</span>}
                        </span>
                      )}
                      {scopeLoading && <span className="spinner mini" />}
                    </div>
                    <div className="wp-review-files-acts">
                      <button type="button" className="wp-review-link" onClick={excludeLargeFiles}>
                        {tx('reviewExcludeLargeFiles')}
                      </button>
                      {excluded.size > 0 && (
                        <button type="button" className="wp-review-link" onClick={() => setExcluded(new Set())}>
                          {tx('selectAll')}
                        </button>
                      )}
                      <button
                        type="button"
                        className="wp-review-link"
                        onClick={() => setFilesExpanded((v) => !v)}
                      >
                        {filesExpanded ? tx('reviewCollapseFilter') : tx('reviewExpandFilter')}{' '}
                        <Icon name={filesExpanded ? 'up' : 'down'} size={11} />
                      </button>
                    </div>
                  </div>

                  {!filesExpanded && previewNames && (
                    <div className="wp-review-files-preview truncate muted small">
                      {previewNames}
                      {includedFiles.length > 3 ? `, … (+${includedFiles.length - 3})` : ''}
                    </div>
                  )}

                  {filesExpanded && (
                    <>
                      {scopeFiles.length > 10 && (
                        <div className="wp-review-file-filter">
                          <Icon name="search" size={12} />
                          <input
                            value={fileFilter}
                            placeholder={tx('reviewFilterFilesPlaceholder')}
                            onChange={(e) => setFileFilter(e.target.value)}
                          />
                          {fileFilter.trim() && filteredPreviewFiles.length > 0 && (
                            <button type="button" className="wp-review-link" onClick={excludeMatchedFiles}>
                              {tx('reviewExcludeFiltered', { n: filteredPreviewFiles.length })}
                            </button>
                          )}
                          {fileFilter && (
                            <button type="button" className="icon-btn" title={tx('clear')} onClick={() => setFileFilter('')}>
                              <Icon name="x" size={11} />
                            </button>
                          )}
                        </div>
                      )}
                      <div className="wp-review-file-list">
                        {filteredPreviewFiles.slice(0, fileLimit).map((f) => {
                          const [letter, cls] = statusBadge(f.status);
                          const isExcluded = excluded.has(f.path);
                          return (
                            <label key={f.path} className={`wp-review-file-row ${isExcluded ? 'excluded' : ''}`}>
                              <input type="checkbox" checked={!isExcluded} onChange={() => toggleFile(f.path)} />
                              <span className={`wp-commit-st ${cls}`}>{letter}</span>
                              <span className="mono truncate grow" title={f.path}>
                                {f.path}
                              </span>
                              {isExcluded && <span className="wp-review-excluded-tag">{tx('reviewExcludedBadge')}</span>}
                              {f.binary ? (
                                <span className="wp-review-bin-tag">{tx('reviewBinaryBadge')}</span>
                              ) : (
                                (f.added != null || f.deleted != null) && (
                                  <span className="wp-stat">
                                    {!!f.added && <span className="add">+{f.added}</span>}
                                    {!!f.deleted && <span className="del">−{f.deleted}</span>}
                                  </span>
                                )
                              )}
                            </label>
                          );
                        })}
                        {filteredPreviewFiles.length > fileLimit && (
                          <button
                            type="button"
                            className="wp-review-link wp-review-more-files"
                            onClick={() => setFileLimit(filteredPreviewFiles.length)}
                          >
                            {tx('reviewShowMoreFiles', { n: filteredPreviewFiles.length })}
                          </button>
                        )}
                      </div>
                    </>
                  )}
                </>
              )}
            </div>
          </div>

          <label className="wp-review-field">
            <span>{tx('reviewFocusLabel')}</span>
            <input
              type="text"
              value={focus}
              placeholder={tx('reviewFocusPlaceholder')}
              onChange={(e) => setFocus(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !isImeComposing(e)) {
                  e.preventDefault();
                  void start();
                }
              }}
            />
          </label>
        </div>

        <div className="row end">
          <button type="button" className="btn" onClick={onClose} disabled={starting}>
            {tx('cancel')}
          </button>
          <button type="button" className="btn primary" onClick={() => void start()} disabled={!canStart}>
            {starting && <span className="spinner mini" />}
            {tx('startReview')}
          </button>
        </div>
      </div>
    </div>
  );
}

export function ReviewSidePane({
  hostId,
  reviewSessionId,
  parentSessionId,
  visible = true,
  navBtns,
  onOpenFile,
  onDeleted,
}: {
  hostId: string;
  reviewSessionId: string;
  parentSessionId: string;
  visible?: boolean;
  navBtns?: ReactNode;
  onOpenFile?: (relPath: string, line?: number) => void;
  onDeleted?: () => void;
}) {
  useLang();
  const reviewVer = useReviewStoreVersion();
  const key = skey(hostId, reviewSessionId);
  const data = useSessionData(key);
  const info = useStore((s) => s.sessions[hostId]?.find((x) => x.id === reviewSessionId));
  const hasInfo = !!info;
  const [, lang] = useLang();
  const connected = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
  const prewarm = useSessionPrewarm(hostId, info, connected);
  const notesMcpSpec = useNotesState((s) => s.bootstrap?.mcpSpec ?? null);
  useEffect(() => {
    if (!connected || !info || !notesMcpSpec) return;
    void ensureSessionNotesMcp(hostId, info);
  }, [connected, hostId, info?.id, info?.mode, info?.tool, info?.agent, info?.acpAgentId, info?.clientMcp, notesMcpSpec]);
  const inMemMeta = getReviewMeta(reviewSessionId);
  const meta = resolveReviewMeta(info, inMemMeta);

  const initialUiRef = useRef<ReturnType<typeof getReviewPaneState> | undefined>(undefined);
  if (initialUiRef.current === undefined) initialUiRef.current = getReviewPaneState(key);
  const [viewMode, setViewMode] = useState<'issues' | 'process'>(() => initialUiRef.current?.viewMode ?? 'issues');
  const [sevFilter, setSevFilter] = useState<'all' | ReviewSeverity>(() => initialUiRef.current?.sevFilter ?? 'all');
  const [showDismissed, setShowDismissed] = useState(() => initialUiRef.current?.showDismissed ?? false);
  const [focusedFinding, setFocusedFinding] = useState<ReviewIssue | null>(null);
  const [usageOpen, setUsageOpen] = useState(false);
  const [mobileViewport, setMobileViewport] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 760px)').matches
      : false,
  );
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 760px)');
    const sync = () => setMobileViewport(mq.matches);
    sync();
    mq.addEventListener('change', sync);
    return () => mq.removeEventListener('change', sync);
  }, []);
  const issuesBodyRef = useRef<HTMLDivElement>(null);
  const pendingIssuesScrollRef = useRef<number | null>(
    initialUiRef.current && initialUiRef.current.issuesScrollTop > 0 ? initialUiRef.current.issuesScrollTop : null,
  );
  const prevPaneKeyRef = useRef(key);
  const prevViewModeRef = useRef(viewMode);

  useEffect(() => {
    if (prevPaneKeyRef.current === key) return;
    prevPaneKeyRef.current = key;
    const nextUi = getReviewPaneState(key);
    setViewMode(nextUi?.viewMode ?? 'issues');
    setSevFilter(nextUi?.sevFilter ?? 'all');
    setShowDismissed(nextUi?.showDismissed ?? false);
    setFocusedFinding(null);
    setUsageOpen(false);
    pendingIssuesScrollRef.current = nextUi && nextUi.issuesScrollTop > 0 ? nextUi.issuesScrollTop : null;
  }, [key]);

  useEffect(() => {
    setReviewPaneState(key, { viewMode, sevFilter, showDismissed });
  }, [key, viewMode, sevFilter, showDismissed]);

  const prevLoadCtxRef = useRef('');
  useEffect(() => {
    const ctx = `${hostId}::${reviewSessionId}::${connected ? 1 : 0}::${hasInfo ? 1 : 0}`;
    const ctxChanged = prevLoadCtxRef.current !== ctx;
    prevLoadCtxRef.current = ctx;
    if (connected && hasInfo) {
      if (ctxChanged) {
        void retrySessionSync(hostId, reviewSessionId, viewMode !== 'process');
      } else if (!data.syncError && (!data.loaded || !data.subscribed)) {
        void retrySessionSync(hostId, reviewSessionId, viewMode !== 'process');
      }
    } else if (!connected && hasInfo && !data.loaded) {
      hydrateSessionFromCache(hostId, reviewSessionId).catch(() => {});
    }
  }, [hostId, reviewSessionId, connected, hasInfo, data.loaded, data.subscribed, data.syncError, viewMode]);

  useEffect(() => {
    setActiveReviewId(hostId, parentSessionId, reviewSessionId);
  }, [hostId, parentSessionId, reviewSessionId]);

  useEffect(() => (visible ? registerVisibleChildSession(hostId, reviewSessionId) : undefined), [hostId, reviewSessionId, visible]);

  const busy = isReviewSessionBusy(info);
  const alive = !!info && info.status !== 'exited' && info.status !== 'error';
  const tool: ToolKind = inMemMeta?.tool ?? info?.tool ?? 'claude';
  const acpAgents = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const hostAgentsList = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const acpAgent = info
    ? sessionAcpAgent(info, acpAgents)
    : inMemMeta?.acpAgentId
      ? acpAgents?.find((a) => a.id === inMemMeta.acpAgentId)
      : undefined;
  const headerBadge = info
    ? resolveSessionBadge(info, hostAgentsList, acpAgents)
    : (() => {
        const d = resolveAgentDisplay(tool, hostAgentsList, acpAgents);
        return {
          tool,
          label: acpAgent?.name || inMemMeta?.acpAgentName || d.label,
          color: acpAgent?.color || d.color,
        };
      })();
  const toolDisplayLabel = info
    ? sessionToolLabel(info, acpAgents, hostAgentsList)
    : headerBadge.label ?? tool;
  const effCwd = info?.cwd ?? inMemMeta?.cwd;

  useLayoutEffect(() => {
    if (prevViewModeRef.current !== 'issues' && viewMode === 'issues') {
      const savedTop = getReviewPaneState(key)?.issuesScrollTop ?? 0;
      pendingIssuesScrollRef.current = savedTop > 0 ? savedTop : null;
    }
    prevViewModeRef.current = viewMode;
    const target = pendingIssuesScrollRef.current;
    const el = issuesBodyRef.current;
    if (viewMode !== 'issues' || target == null || !el) return;
    const maxScroll = Math.max(0, el.scrollHeight - el.clientHeight);
    if (maxScroll >= target || (!data.loading && !busy)) {
      el.scrollTop = Math.min(target, maxScroll);
      pendingIssuesScrollRef.current = null;
    }
  });

  useEffect(() => {
    if (connected && hasInfo) syncReviewFromBackend(hostId, reviewSessionId).catch(() => {});
  }, [hostId, reviewSessionId, connected, hasInfo, busy]);

  const liveStream = useMemo(() => [...data.live.values()].join('\n').trim(), [data.live, data.version]);

  const snapshot = useMemo(
    () =>
      mergeReviewSnapshot(
        extractReviewSnapshot(data.events, liveStream, busy, {
          knownFiles: meta?.includedFiles,
          cwd: effCwd,
        }),
        hostId,
        reviewSessionId,
      ),
    [data.events, data.events.length, liveStream, busy, meta?.includedFiles, effCwd, hostId, reviewSessionId, reviewVer],
  );

  const threads = useMemo(() => extractFindingThreads(data.events), [data.events, data.events.length]);

  const lastError = useMemo(() => {
    for (let i = data.events.length - 1; i >= 0; i--) {
      const e = data.events[i];
      if (e.kind === 'error') return trErr(e.message, e.detail);
    }
    return '';
  }, [data.events, data.events.length, lang]);

  const pending = useMemo(() => {
    const open = new Map<string, Extract<HubEvent, { kind: 'permission_request' }>>();
    for (const e of data.events) {
      if (e.kind === 'permission_request') open.set(e.requestId, e);
      if (e.kind === 'permission_resolved') open.delete(e.requestId);
    }
    return [...open.values()];
  }, [data.events, data.events.length]);

  const openAsk = useMemo(() => openAsyncAsk(data.events), [data.events, data.events.length]);

  const answer = (requestId: string, optionId: string, answers?: QuestionAnswer[]) => {
    rpc(hostId, 'session.permission', {
      sessionId: reviewSessionId,
      requestId,
      optionId,
      answers,
    }).catch(errorToast);
  };

  const sendAskReply = async (raw: string) => {
    const body = raw.trim();
    if (!body || !connected || !info) return;
    try {
      if (!info.title?.trim()) {
        const autoTitle = deriveSideTitle(body);
        if (autoTitle) rpc(hostId, 'session.rename', { sessionId: reviewSessionId, title: autoTitle }).catch(() => {});
      }
      await rpc(hostId, 'session.send', { sessionId: reviewSessionId, text: body });
    } catch (err) {
      errorToast(err);
    }
  };

  const stop = () => rpc(hostId, 'session.interrupt', { sessionId: reviewSessionId }).catch(errorToast);

  const rename = async () => {
    if (!info) return;
    const next = await askText({ title: tx('sideChatRenameTitle'), value: info.title || '' });
    if (next == null) return;
    rpc(hostId, 'session.rename', { sessionId: reviewSessionId, title: next.trim() }).catch(errorToast);
  };

  const remove = async () => {
    if (!info) {
      if (getActiveReviewId(hostId, parentSessionId) === reviewSessionId) {
        setActiveReviewId(hostId, parentSessionId, null);
      }
      onDeleted?.();
      return;
    }
    const ok = await askConfirm({
      title: tx('sideChatDelete'),
      message: tx('sideChatDeleteConfirm', { title: sideChatTitle(info) }),
      danger: true,
    });
    if (!ok) return;
    try {
      await rpc(hostId, 'session.delete', { sessionId: reviewSessionId });
    } catch (err) {
      errorToast(err);
      return;
    }
    deleteReviewMeta(reviewSessionId);
    deleteChatScrollState(key);
    deleteReviewPaneState(key);
    if (getActiveReviewId(hostId, parentSessionId) === reviewSessionId) {
      setActiveReviewId(hostId, parentSessionId, null);
    }
    onDeleted?.();
  };

  const disps = getAllDispositions(hostId, reviewSessionId);
  const sevCounts = useMemo(() => {
    let high = 0;
    let medium = 0;
    let low = 0;
    let dismissed = 0;
    let openHighMed = 0;
    let openAll = 0;
    for (const it of snapshot.issues) {
      const d = disps[it.id] ?? 'open';
      if (d === 'dismissed') dismissed += 1;
      if (d !== 'dismissed') {
        if (it.severity === 'high') high += 1;
        else if (it.severity === 'medium') medium += 1;
        else low += 1;
      }
      if (d === 'open') {
        openAll += 1;
        if (it.severity !== 'low') openHighMed += 1;
      }
    }
    return { high, medium, low, active: high + medium + low, dismissed, openHighMed, openAll };
  }, [snapshot.issues, disps]);

  const visibleIssues = useMemo(
    () =>
      snapshot.issues.filter((it) => {
        const d = disps[it.id] ?? 'open';
        if (!showDismissed && d === 'dismissed') return false;
        if (sevFilter !== 'all' && it.severity !== sevFilter) return false;
        return true;
      }),
    [snapshot.issues, disps, showDismissed, sevFilter],
  );

  const sevLabel = (s: ReviewSeverity) => (s === 'high' ? tx('sevHigh') : s === 'medium' ? tx('sevMedium') : tx('sevLow'));

  const batchCommitHash = meta?.scope === 'commits' && meta.commits?.length === 1 ? meta.commits[0] : undefined;

  const adoptList = (list: ReviewIssue[]) => {
    if (!list.length) return;
    const count = adoptReviewFindings({
      hostId,
      reviewSessionId,
      parentSessionId,
      tool,
      toolLabel: toolDisplayLabel,
      issues: list,
      commitHash: batchCommitHash,
    });
    if (count > 0) toast(tx('reviewAdoptedToast', { n: count }));
  };

  const askAboutFinding = (it: ReviewIssue) => {
    setFocusedFinding(it);
    window.dispatchEvent(new CustomEvent(INSERT_COMPOSER, { detail: { sessionId: reviewSessionId, text: '' } }));
  };

  const jumpToDiff = (it: ReviewIssue) => {
    if (!it.file || !onOpenFile) return;
    onOpenFile(it.file, it.line);
    emitFocusFinding({
      hostId,
      parentSessionId,
      reviewSessionId,
      findingId: it.id,
      file: it.file,
      line: it.line,
    });
  };

  const headerTitle = info ? sideChatTitle(info) : tx('reviewSessionTitle', { tool: toolDisplayLabel, scope: meta?.scopeLabel ?? '' });
  const totalFilesCount = meta?.totalFilesCount ?? inMemMeta?.totalFilesCount;
  const includedCount = meta?.includedFiles?.length ?? inMemMeta?.includedFilesCount;

  if (!info && !inMemMeta) {
    return (
      <div className="wp-side-pane">
        <div className="wp-side-empty">
          <Icon name="aiReview" size={22} />
          <div className="wp-side-empty-title">{tx('sideChatUnavailable')}</div>
          {onDeleted && (
            <button type="button" className="btn small" onClick={onDeleted}>
              {tx('close')}
            </button>
          )}
        </div>
      </div>
    );
  }

  const focusedFindingChip = focusedFinding ? (
    <div className="wp-review-focus-chip">
      <Icon name="aiReview" size={12} />
      <span className="truncate">
        {tx('reviewAskingFindingPrefix')}
        {focusedFinding.file ? ` ${focusedFinding.file}${focusedFinding.line ? `:${focusedFinding.line}` : ''} · ` : ' '}
        {focusedFinding.title}
      </span>
      <button type="button" className="icon-btn" onClick={() => setFocusedFinding(null)} title={tx('clear')}>
        <Icon name="x" size={11} />
      </button>
    </div>
  ) : null;

  return (
    <div className="wp-side-pane wp-review-pane">
      <div className="wp-head wp-side-chat-head">
        {navBtns}
        <div className="wp-side-head-left">
          <ToolBadge tool={headerBadge.tool} size={15} label={headerBadge.label} color={headerBadge.color} />
          <button
            type="button"
            className="wp-side-title truncate"
            title={tx('sideChatRenameHint')}
            onDoubleClick={rename}
            onClick={rename}
          >
            {headerTitle}
          </button>
          {meta?.scopeLabel &&
            (!headerTitle.includes(meta.scopeLabel) ||
              (includedCount != null && totalFilesCount != null && includedCount < totalFilesCount)) && (
              <span className="muted small truncate hide-mobile" title={meta.scopeLabel}>
                {headerTitle.includes(meta.scopeLabel)
                  ? `${includedCount}/${totalFilesCount}`
                  : meta.scopeLabel +
                    (includedCount != null && totalFilesCount != null && includedCount < totalFilesCount
                      ? ` (${includedCount}/${totalFilesCount})`
                      : '')}
              </span>
            )}
        </div>
        {((info && isAiSession(info)) || onDeleted) && (
          <div className="wp-side-head-acts">
            {info && isAiSession(info) && (() => {
              const fullUsage = fmtUsage(info.usage);
              const shortUsage = fmtCompactUsageWithContext(info.usage, info.contextPercent);
              const ctxTip =
                info.contextPercent != null && Number.isFinite(info.contextPercent)
                  ? `${tsv('context')} ${Math.round(info.contextPercent)}%`
                  : '';
              const usageTitle = [tsv('viewSessionUsageAndAccount'), fullUsage, ctxTip].filter(Boolean).join(' · ');
              return (
                <button
                  type="button"
                  className="wp-side-meta-btn wp-side-usage-btn"
                  title={usageTitle}
                  aria-label={tsv('usage')}
                  onClick={() => setUsageOpen(true)}
                >
                  <Icon name="chart" size={12} />
                  {shortUsage && <span className="hide-mobile">{shortUsage}</span>}
                </button>
              );
            })()}
            {onDeleted && (
              <button
                type="button"
                className="icon-btn"
                title={tx('sideChatDelete')}
                aria-label={tx('sideChatDelete')}
                onClick={remove}
              >
                <Icon name="trash" size={14} />
              </button>
            )}
          </div>
        )}
      </div>

      <div className="wp-review-segbar">
        <div className="wp-review-seg" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={viewMode === 'issues'}
            className={`wp-review-seg-btn ${viewMode === 'issues' ? 'active' : ''}`}
            onClick={() => setViewMode('issues')}
          >
            <Icon name="aiReview" size={12} />
            <span>{tx('reviewTabFindings')}</span>
            {snapshot.hasStructuredBlock && <span className="wp-review-seg-cnt">{sevCounts.active}</span>}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={viewMode === 'process'}
            className={`wp-review-seg-btn ${viewMode === 'process' ? 'active' : ''}`}
            onClick={() => setViewMode('process')}
          >
            <Icon name="chat" size={12} />
            <span>{tx('reviewTabProcess')}</span>
            {busy && <span className="spinner mini" />}
          </button>
        </div>
        {snapshot.issues.length > 0 && (
          <div className="wp-review-seg-right">
            {sevCounts.openHighMed > 0 ? (
              <button
                type="button"
                className="btn small primary"
                onClick={() =>
                  adoptList(
                    snapshot.issues.filter((it) => (disps[it.id] ?? 'open') === 'open' && it.severity !== 'low'),
                  )
                }
              >
                <Icon name="check" size={12} />
                {tx('reviewAdoptHighMed', { n: sevCounts.openHighMed })}
              </button>
            ) : (
              sevCounts.openAll > 0 && (
                <button
                  type="button"
                  className="btn small primary"
                  onClick={() => adoptList(snapshot.issues.filter((it) => (disps[it.id] ?? 'open') === 'open'))}
                >
                  <Icon name="check" size={12} />
                  {tx('reviewAdoptAllOpen', { n: sevCounts.openAll })}
                </button>
              )
            )}
          </div>
        )}
      </div>

      <div className="wp-side-body wp-review-body-wrap">
        {viewMode === 'process' && info ? (
          <ChatView
            events={data.events}
            live={data.live}
            liveMeta={data.liveMeta}
            liveThinking={data.liveThinking}
            liveThinkingMeta={data.liveThinkingMeta}
            info={info}
            hostId={hostId}
            onAnswer={answer}
            hasMore={data.hasMore}
            loadingOlder={data.loadingOlder}
            loading={data.loading}
            loaded={data.loaded}
            hydrating={data.hydrating}
            syncing={data.syncing}
            subscribed={data.subscribed}
            contiguousSeq={data.contiguousSeq}
            maxSeq={data.maxSeq}
            syncError={data.syncError}
            onRetrySync={() => void retrySessionSync(hostId, reviewSessionId)}
            onLoadOlder={(targetSeq) => loadOlder(hostId, reviewSessionId, targetSeq).catch(errorToast)}
            pendingOutside
            onBringBack={(replyText) => bringSideChatToMain(hostId, parentSessionId, info, replyText)}
            onReedit={(msg) => startReeditToComposer(hostId, reviewSessionId, msg)}
          />
        ) : (
          <div
            className="wp-review-body"
            ref={issuesBodyRef}
            onScroll={(e) => {
              if (pendingIssuesScrollRef.current != null) return;
              setReviewPaneState(key, { issuesScrollTop: e.currentTarget.scrollTop });
            }}
          >
            {connected && data.syncError && (!data.loaded || !data.subscribed || (info?.lastSeq ?? 0) > data.contiguousSeq) && (
              <div className="wp-review-live-banner wp-review-sync-err" role="alert" title={data.syncError}>
                <span className="chat-sync-err-ico" aria-hidden="true">
                  <Icon name="alert" size={14} />
                </span>
                <span className="chat-sync-text">{getT('chatView')('syncFailed')}</span>
                <span className="chat-sync-sep" aria-hidden="true">·</span>
                <button
                  type="button"
                  className="chat-sync-retry"
                  onClick={() => void retrySessionSync(hostId, reviewSessionId, true)}
                >
                  {getT('chatView')('retrySync')}
                </button>
              </div>
            )}
            {busy && (
              <div className="wp-review-live-banner">
                <span className="spinner mini" />
                <span className="truncate">
                  {info?.turn?.activity?.title
                    ? `${info.turn.activity.name}: ${info.turn.activity.title}`
                    : tx('reviewingWithTool', { tool: toolDisplayLabel })}
                </span>
                <button type="button" className="wp-review-link" onClick={() => setViewMode('process')}>
                  {tx('reviewInspectProcess')}
                </button>
              </div>
            )}

            {lastError && !snapshot.latestText && <div className="wp-review-error">{lastError}</div>}

            {!snapshot.hasStructuredBlock ? (
              snapshot.prose || liveStream ? (
                (() => {
                  const rawText = liveStream || snapshot.prose;
                  const jsonFenceIdx = busy ? rawText.search(/```(?:yi-review-json|json\s*\r?\n\s*\[)/i) : -1;
                  const shownRaw = jsonFenceIdx >= 0 ? rawText.slice(0, jsonFenceIdx).trim() : rawText;
                  return (
                    <div className="wp-review-raw">
                      {shownRaw && <ChatMarkdown text={shownRaw} streaming={busy} />}
                      {jsonFenceIdx >= 0 && (
                        <div className="wp-review-streaming">
                          <span className="spinner mini" />
                          <span>{tx('reviewParsingJsonLive')}</span>
                        </div>
                      )}
                    </div>
                  );
                })()
              ) : (
                !busy && <div className="wp-review-loading muted small">{tx('waitingForReviewOutput')}</div>
              )
            ) : (
              <div className="wp-review-results">
                {snapshot.prose && (
                  <div className="wp-review-prose">
                    <ChatMarkdown text={snapshot.prose} />
                  </div>
                )}

                {snapshot.issues.length === 0 ? (
                  <div className="wp-review-clean">
                    <Icon name="check" size={16} />
                    <span>{tx('reviewNoIssuesFound')}</span>
                  </div>
                ) : (
                  <>
                    <div className="wp-review-filterbar">
                      <div className="wp-review-sev-pills">
                        <button
                          type="button"
                          className={`wp-review-chip ${sevFilter === 'all' ? 'active' : ''}`}
                          onClick={() => setSevFilter('all')}
                        >
                          {tx('reviewFilterAll')} ({sevCounts.active})
                        </button>
                        {sevCounts.high > 0 && (
                          <button
                            type="button"
                            className={`wp-review-chip sev-high ${sevFilter === 'high' ? 'active' : ''}`}
                            onClick={() => setSevFilter('high')}
                          >
                            {tx('sevHigh')} ({sevCounts.high})
                          </button>
                        )}
                        {sevCounts.medium > 0 && (
                          <button
                            type="button"
                            className={`wp-review-chip sev-medium ${sevFilter === 'medium' ? 'active' : ''}`}
                            onClick={() => setSevFilter('medium')}
                          >
                            {tx('sevMedium')} ({sevCounts.medium})
                          </button>
                        )}
                        {sevCounts.low > 0 && (
                          <button
                            type="button"
                            className={`wp-review-chip sev-low ${sevFilter === 'low' ? 'active' : ''}`}
                            onClick={() => setSevFilter('low')}
                          >
                            {tx('sevLow')} ({sevCounts.low})
                          </button>
                        )}
                      </div>
                      {sevCounts.dismissed > 0 && (
                        <button
                          type="button"
                          className="wp-review-link"
                          onClick={() => setShowDismissed((v) => !v)}
                        >
                          {showDismissed
                            ? tx('reviewHideDismissed')
                            : tx('reviewShowDismissed', { n: sevCounts.dismissed })}
                        </button>
                      )}
                    </div>

                    <div className="wp-review-cards">
                      {visibleIssues.map((it) => {
                        const disp = getFindingDisposition(hostId, reviewSessionId, it.id);
                        const threadCount = threads.get(it.id)?.length ?? 0;
                        return (
                          <div
                            key={it.id}
                            className={`wp-review-card sev-${it.severity} disp-${disp} ${focusedFinding?.id === it.id ? 'focused' : ''}`}
                          >
                            <div className="wp-review-card-head">
                              <span className={`wp-review-sev sev-${it.severity}`}>{sevLabel(it.severity)}</span>
                              <span className="wp-review-card-title">{it.title}</span>
                              {disp !== 'open' && (
                                <span className={`wp-review-disp disp-${disp}`}>
                                  {disp === 'adopted' ? tx('reviewStatusAdopted') : tx('reviewStatusDismissed')}
                                </span>
                              )}
                            </div>
                            {it.file && (
                              <button
                                type="button"
                                className="wp-review-loc mono"
                                onClick={() => jumpToDiff(it)}
                                title={tx('openInDiff')}
                              >
                                <Icon name="file" size={12} />
                                <span>
                                  {it.file}
                                  {it.line ? `:${it.line}` : ''}
                                </span>
                              </button>
                            )}
                            {it.summary && <div className="wp-review-card-desc">{it.summary}</div>}
                            {it.suggestion && (
                              <div className="wp-review-card-sug">
                                <b>{tx('reviewSuggestion')}: </b>
                                {it.suggestion}
                              </div>
                            )}
                            <div className="wp-review-card-acts">
                              {it.file && onOpenFile && (
                                <button type="button" className="wp-review-act-btn" onClick={() => jumpToDiff(it)}>
                                  <Icon name="diff" size={12} />
                                  <span>{tx('reviewOpenDiffBtn')}</span>
                                </button>
                              )}
                              <button type="button" className="wp-review-act-btn" onClick={() => askAboutFinding(it)}>
                                <Icon name="chat" size={12} />
                                <span>{tx('reviewAskThisBtn')}</span>
                                {threadCount > 0 && <span className="wp-review-act-cnt">{threadCount}</span>}
                              </button>
                              <button
                                type="button"
                                className="wp-review-act-btn"
                                onClick={() => {
                                  const src = effectiveNotesSrc() ?? '';
                                  const linkHost = src ? unmapHost(src, hostId) ?? hostId : hostId;
                                  const loc = it.file ? (it.line ? `${it.file}:${it.line}` : it.file) : '';
                                  const lines = [
                                    loc ? `- **Location**: \`${loc}\`` : '',
                                    `- **Severity**: ${it.severity.toUpperCase()}`,
                                    it.summary ? `\n## Summary\n${it.summary}` : '',
                                    it.suggestion ? `\n## Suggestion\n${it.suggestion}` : '',
                                    '\n## Checklist\n- [ ] Fix finding and verify',
                                  ].filter(Boolean);
                                  const cwd = info?.cwd;
                                  openQuickCapture({
                                    title: it.title,
                                    body: lines.join('\n'),
                                    project: cwd ? cwd.split(/[\\/]/).filter(Boolean).pop() : undefined,
                                    asTodo: true,
                                    tags: ['review'],
                                    linkHostId: linkHost,
                                    linkSessionId: parentSessionId,
                                  });
                                }}
                              >
                                <Icon name="note" size={12} />
                                <span>{getT('notes')('reviewSaveTodo')}</span>
                              </button>
                              {disp === 'adopted' ? (
                                <button
                                  type="button"
                                  className="wp-review-act-btn active"
                                  onClick={() =>
                                    unadoptReviewFinding({
                                      hostId,
                                      reviewSessionId,
                                      parentSessionId,
                                      findingId: it.id,
                                    })
                                  }
                                >
                                  <Icon name="check" size={12} />
                                  <span>{tx('reviewUnadoptBtn')}</span>
                                </button>
                              ) : (
                                <button type="button" className="wp-review-act-btn primary" onClick={() => adoptList([it])}>
                                  <Icon name="plus" size={12} />
                                  <span>{tx('reviewAdoptBtn')}</span>
                                </button>
                              )}
                              {disp === 'dismissed' ? (
                                <button
                                  type="button"
                                  className="wp-review-act-btn"
                                  onClick={() => setFindingDisposition(hostId, reviewSessionId, it.id, 'open')}
                                >
                                  <span>{tx('reviewRestoreBtn')}</span>
                                </button>
                              ) : (
                                <button
                                  type="button"
                                  className="wp-review-act-btn muted"
                                  onClick={() => {
                                    if (disp === 'adopted') {
                                      removeReviewContextRef(parentSessionId, reviewSessionId, it.id);
                                    }
                                    setFindingDisposition(hostId, reviewSessionId, it.id, 'dismissed');
                                  }}
                                >
                                  <span>{tx('reviewDismissBtn')}</span>
                                </button>
                              )}
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  </>
                )}
              </div>
            )}
          </div>
        )}
      </div>

      {(pending.length > 0 || openAsk) && (
        <div className="wp-side-perms">
          {pending.map((p) => (
            <PermissionCard key={p.requestId} it={{ ...p, input: p.input }} onAnswer={answer} compact />
          ))}
          {openAsk && (
            <AsyncAskCard key={openAsk.id} ask={openAsk} tool={tool} toolLabel={toolDisplayLabel} compact onSend={sendAskReply} onSkip={() => {}} />
          )}
        </div>
      )}

      {info && (
        <div className="composer-wrap wp-side-composer">
          <LimitDock hostId={hostId} info={info} connected={connected} />
          <Composer
            hostId={hostId}
            info={info}
            connected={connected}
            sheets={
              <>
                <BgTasks hostId={hostId} info={info} />
                <PlanDock events={data.events} busy={busy} alive={connected && alive} />
              </>
            }
            onPrewarm={prewarm}
            onInterrupt={stop}
            onRename={rename}
            placeholder={tx('reviewFollowUpPlaceholder')}
            compact
            topSlot={focusedFindingChip}
            transformSend={(txt) =>
              focusedFinding
                ? formatFindingFollowUp(
                    {
                      findingId: focusedFinding.id,
                      file: focusedFinding.file,
                      line: focusedFinding.line,
                      title: focusedFinding.title,
                    },
                    txt,
                  )
                : txt
            }
            onAfterSend={() => setFocusedFinding(null)}
          />
          {mobileViewport && <StatusLine hostId={hostId} info={info} events={data.events} compact />}
        </div>
      )}
      {visible && info && <MobileSubagentDrawer hostId={hostId} info={info} />}
      {visible && info && usageOpen && <UsageDialog hostId={hostId} info={info} onClose={() => setUsageOpen(false)} />}
    </div>
  );
}

export const ReviewPane = ReviewSidePane;
