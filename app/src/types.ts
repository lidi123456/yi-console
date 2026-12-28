// Types mirroring crates/proto

/** files: workspace file panel; browser: isolated web browser session with cookie container */
import type { ErrorDetail } from './rpcError';
export type { ErrorDetail };

export type ToolKind = 'claude' | 'codex' | 'cursor' | 'kiro' | 'qoder' | 'codebuddy' | 'antigravity' | 'opencode' | 'pi' | 'acp' | 'shell' | 'files' | 'browser';
/**
 * FROZEN v1 wire AI `ToolKind` values (mirrors `crates/proto::ToolKind` AI variants).
 * Never add new built-in agents here: open v2 built-in agents travel exclusively via `AgentId`
 * fields (`agents: [...]` / `agent: "<id>"`) and must NOT be projected into legacy `ToolKind[]`.
 */
export const LEGACY_V1_AI_TOOLS: readonly ToolKind[] = [
  'claude',
  'codex',
  'cursor',
  'kiro',
  'qoder',
  'codebuddy',
  'antigravity',
  'opencode',
  'pi',
];
/** Canonical v2 AI Agent identifier (`"claude"`, `"codex"`, ..., or `"acp:<slug>"` for custom ACP agents). */
export type AgentId = string;
/** Canonical v2 session kind: either an AI `AgentId` or a non-AI workspace session (`shell` / `files` / `browser`). */
export type SessionKind = AgentId | 'shell' | 'files' | 'browser';

export interface PermissionModesSpec {
  structured: string[];
  terminal: string[];
}

export type BypassRestartPolicy = 'never' | 'onEnter' | 'onToggle';

export interface SteerCapability {
  supported: boolean;
  allowWhileWaitingPerm: boolean;
  allowSlash: boolean;
  allowImages: boolean;
}

export type AgentAuthMode = 'none' | 'accounts' | 'providerAuth';

export interface HistoryCapability {
  supported: boolean;
  /** Can list local history metadata from disk without the CLI installed (e.g. Cursor, Kiro). */
  localListable?: boolean;
  /** Can read full conversation transcripts directly from local disk. */
  localReadable: boolean;
}

export interface CompactCapability {
  hideUserBubble: boolean;
  allowIdleActive: boolean;
}

export interface SlashCommandCapability {
  skillAtZero: boolean;
  supportsBuiltinReview: boolean;
}

export interface UpdateCapability {
  canUpdate: boolean;
  displayCommand?: string | null;
  args?: string[];
  npmPackage?: string | null;
}

export type SessionUsageMode = 'tokens' | 'credits' | 'none';

export interface AgentCapabilities {
  structured: boolean;
  terminal: boolean;
  permissionModes: PermissionModesSpec;
  bypassRestart: BypassRestartPolicy;
  midTurnSteer: SteerCapability;
  effort: boolean;
  modelConfig: boolean;
  nativeFork: boolean;
  mcp: boolean;
  authMode: AgentAuthMode;
  providerMultiCredential: boolean;
  quota: boolean;
  sessionUsageMode?: SessionUsageMode;
  subagentLogReplay?: boolean;
  nativeStatusline?: boolean;
  history: HistoryCapability;
  compact: CompactCapability;
  slashCommands: SlashCommandCapability;
  update: UpdateCapability;
  resumeCliTemplate?: string | null;
  handoffFormatHintKey?: string | null;
}

export interface AgentInfo {
  id: AgentId;
  displayName: string;
  custom: boolean;
  enabled: boolean;
  available: boolean;
  path?: string | null;
  version?: string | null;
  color?: string | null;
  loginHint?: string | null;
  oauthIsolation?: AccountIsolation;
  accountCount?: number;
  activeAccountId?: string | null;
  activeAccountLabel?: string | null;
  capabilities: AgentCapabilities;
}

export type LoginDialogKind = 'device' | 'link' | 'paste' | 'terminal';

export interface AgentLoginFlowSpec {
  id: string;
  mode?: string | null;
  dialogKind: LoginDialogKind;
  titleKey: string;
  subtitleKey?: string | null;
  icon?: string;
  localOnly: boolean;
  terminalCommand?: string | null;
  terminalTitleKey?: string | null;
  terminalStepKey?: string | null;
  terminalNoteKey?: string | null;
}

export interface ApiKeyFieldSpec {
  env?: string | null;
  label?: string | null;
  titleKey?: string | null;
  placeholder?: string | null;
  advanced: boolean;
}

export interface ApiKeyFormSpec {
  key: ApiKeyFieldSpec;
  baseUrl?: ApiKeyFieldSpec | null;
  model?: ApiKeyFieldSpec | null;
  authToken?: ApiKeyFieldSpec | null;
  supportsProvider: boolean;
  keyOnly: boolean;
  hintKey?: string | null;
  nameTitleKey?: string | null;
  addTitleKey?: string | null;
  addSubtitleKey?: string | null;
}

export interface AgentAuthSchema {
  oauthLabelKey: string;
  apiKeyLabelKey: string;
  isolationChipKey?: string | null;
  loginFlows?: AgentLoginFlowSpec[];
  reloginMode?: string | null;
  apiKeyForm?: ApiKeyFormSpec | null;
  supportsConvert: boolean;
  supportsEndpointTest: boolean;
}
export type BrowserEngine = 'native' | 'cdp';

export interface BrowserTabState {
  id: string;
  url: string;
  title: string;
}

export interface BrowserSessionMeta {
  profileId: string;
  profileName: string;
  color: string;
  engine: BrowserEngine;
  tabs?: BrowserTabState[];
  activeTab?: string | null;
  persist: boolean;
}

export interface BrowserProfileView {
  id: string;
  name: string;
  color: string;
  isDefault?: boolean;
  createdAt: number;
  updatedAt: number;
  sessionCount: number;
  cdpSizeBytes: number;
}

export interface BrowserCookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  expires?: number | null;
  httpOnly?: boolean;
  secure?: boolean;
  sameSite?: string | null;
  partitionKey?: unknown;
}

export interface BrowserDownload {
  id: string;
  name: string;
  url?: string;
  state: 'inProgress' | 'completed' | 'canceled' | 'failed';
  path?: string | null;
  receivedBytes: number;
  totalBytes: number;
  updatedAt: number;
}

export interface BrowserBookmark {
  id: string;
  kind: 'bookmark' | 'folder';
  title: string;
  url?: string;
  parentId?: string | null;
  position: number;
  createdAt: number;
  updatedAt: number;
}
export type SessionMode = 'structured' | 'terminal';
export type SessionStatus = 'starting' | 'idle' | 'running' | 'waiting-permission' | 'exited' | 'error';
export type SendDelivery = 'auto' | 'queue' | 'steer';

export interface Usage {
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  costUsd: number;
  credits: number;
}

export interface SessionInfo {
  id: string;
  /** Canonical v2 session kind (`"claude"`, `"acp:copilot"`, `"shell"`, `"files"`, `"browser"`). */
  agent?: SessionKind;
  tool: ToolKind;
  mode: SessionMode;
  cwd: string;
  title: string;
  /** True while `title` is an auto-filled fallback from the first user message (not yet manually or AI finalized) */
  titleAuto?: boolean;
  status: SessionStatus;
  externalId: string | null;
  createdAt: number;
  updatedAt: number;
  lastProcessErrorAt?: number;
  lastSeq: number;
  pendingPermissions: number;
  usage: Usage;
  model?: string | null;
  command?: string | null;
  /** Percentage of the context window used */
  contextPercent?: number | null;
  modelConfigOptions?: ModelConfigOption[];
  modelConfigPending?: boolean;
  /** default / acceptEdits / plan / bypass */
  permissionMode?: string | null;
  /** Thinking level; empty means the tool's default */
  effort?: string | null;
  pinned?: boolean;
  /** Messages to send after this turn ends (kept across daemon restarts) */
  queued?: QueuedMessage[];
  /** The queue is held, nothing goes out at turn end until resumed: restart / interrupt / user / handoff */
  queuePaused?: 'restart' | 'interrupt' | 'user' | 'handoff' | string | null;
  /** A chat turn was running when the daemon stopped and was cut off; `session.interrupted` continues or dismisses */
  restartInterrupted?: boolean;
  /** Tasks the tool runs in the background (Claude's background shells, subagents) */
  backgroundTasks?: BackgroundTask[];
  /** Terminal opened in the session page's bottom panel: the chat session it belongs to; not listed separately in the sidebar etc. */
  parentId?: string;
  /** Workspace / worktree directory for a shared bottom-panel terminal (survives individual chat session switches & deletes) */
  workspaceDir?: string | null;
  /** True when this child session (`parentId` set) is a hidden side chat */
  sideChat?: boolean;
  /** Number of user messages already in the tool session when switching from chat to terminal (switching back only imports the ones after) */
  syncedUsers?: number;
  /** The tool hit its usage limit; "continue" is sent automatically at `at` (chat mode, Claude / Codex) */
  autoResume?: AutoResume;
  /** Automatic continue paused automatically (e.g. repeated limit hits); user can restore or dismiss it */
  autoResumePaused?: AutoResumePaused;
  /** Usage limit hits in a row since the last normal turn end */
  limitHits?: number;
  computerUse?: boolean;
  /** The AI browser (`yi_browser`) is on */
  browserUse?: boolean;
  /** Active named browser profile (`bp-...`) bound to `yi_browser` (`null`/absent = ephemeral sandbox) */
  browserProfileId?: string | null;
  /** The oldest approval / question still waiting (overview board) */
  pending?: PendingBrief;
  /** The current or last chat turn (chat mode only) */
  turn?: TurnInfo;
  /** Set on a Bot's own session and on its tasks (see `bots.ts`) */
  bot?: BotLink;
  /** Selected account profile id and display label for AI sessions */
  accountId?: string | null;
  accountLabel?: string | null;
  /** MCP servers served by a desktop client (e.g. `yi_notes` or Bot tools) */
  clientMcp?: SessionClientMcp[];
  appendSystemPrompt?: string;
  /** Per-turn hidden git checkpoints captured around structured turns */
  checkpoints?: TurnCheckpoint[];
  /** Metadata for a read-only cross-tool AI code review side chat */
  review?: ReviewSessionMeta | null;
  /** Metadata for a multi-agent collaboration Worker sidecar (`collab` domain) */
  collab?: CollabWorkerMeta | null;
  /** Managed Git worktree bound to this session */
  worktree?: SessionWorktree | null;
  /** Isolated Web Browser session metadata */
  browser?: BrowserSessionMeta | null;
  /** Selected custom ACP agent id when `tool === 'acp'` */
  acpAgentId?: string | null;
  /** Snapshot display name of the custom ACP agent at creation time */
  acpAgentName?: string | null;
  /** True when created programmatically by an AI agent via `yi_console` */
  aiDispatched?: boolean;
  /** True once a human user took over an AI-dispatched or Bot-task session via client send */
  userTakenOver?: boolean;
  /** Number of enabled daemon-hosted scheduled tasks belonging to this session */
  activeScheduleCount?: number;
  /** Total daemon-hosted scheduled tasks (enabled + paused); `0` lets the UI skip empty list RPCs */
  scheduleCount?: number;
}

export interface ReviewSessionMeta {
  scope: 'uncommitted' | 'branch' | 'commits' | 'range' | string;
  uncommittedFilter?: 'all' | 'tracked' | 'staged' | string;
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
  totalFilesCount?: number;
}

export type CollabReadScope = 'none' | 'parent' | 'siblings' | 'family';

export interface CollabWorkerMeta {
  runId: string;
  taskId: string;
  attemptId: string;
  attemptNo: number;
  coordinatorPrincipalId: string;
  readOnly?: boolean;
  readScope?: CollabReadScope;
  snapshotCommit?: string | null;
}

export interface SessionWorktree {
  repoRoot: string;
  branch: string;
  baseBranch?: string | null;
  baseCommit?: string | null;
  temporaryBranch?: boolean;
  attached?: boolean;
}

export interface TurnCheckpoint {
  turn: number;
  userSeq: number;
  turnEndSeq?: number | null;
  baseRef: string;
  endRef?: string | null;
  filesChanged: number;
  added: number;
  deleted: number;
  paths?: string[];
}

export interface SessionClientMcp {
  name: string;
  clientId: string;
  tools?: unknown[];
  offline?: Record<string, string>;
  instructions?: string;
}

export interface BotLink {
  botId: string;
  botName: string;
  /** bot / task */
  role: string;
  taskId?: string;
  /** Legacy field kept optional for existing sessions */
  clientId?: string;
}

/** Ordinary top-level host session: neither a bottom-panel terminal (`parentId`/`workspaceDir`) nor a Bot / Bot-task session (`bot`) */
export function isHostSession(s: SessionInfo): boolean {
  return !s.parentId && !s.workspaceDir && !s.bot && !s.sideChat;
}

/** True when this session can own daemon-hosted scheduled tasks (`session.schedules.*` / `yi_console` `schedule.*`). */
export function isScheduleEligibleSession(s: SessionInfo): boolean {
  return isHostSession(s) && s.mode === 'structured' && isAiSession(s) && !s.review && !s.collab;
}

/** Hidden child side chat or AI code review session attached to a parent session */
export function isSideChatSession(s: SessionInfo): boolean {
  return !!s.parentId && !s.bot && (!!s.sideChat || !!s.review);
}

/** True when this session originates from an AI-dispatched workflow or a Bot task (including pre-upgrade collab/task records) */
export function isAiDispatchedSource(
  s: Pick<SessionInfo, 'aiDispatched' | 'collab' | 'bot'>,
): boolean {
  return Boolean(s.aiDispatched || s.collab || s.bot?.role === 'task');
}

/** True when turn-completion notifications and automatic unread markers should be suppressed for this session */
export function suppressesCompletionNotice(
  s: Pick<SessionInfo, 'aiDispatched' | 'collab' | 'bot' | 'userTakenOver'>,
): boolean {
  return isAiDispatchedSource(s) && !s.userTakenOver;
}

/** Main repository directory for grouping a session (resolves a bound worktree back to its main repository) */
export function sessionProjectDir(s: SessionInfo): string {
  return s.worktree?.repoRoot || s.cwd;
}

/** Normalize a local directory path for case/separator-insensitive matching across platforms */
export function normDirPath(p: string): string {
  const s = p.trim().replace(/\\/g, '/').replace(/\/+$/, '');
  return /^[A-Za-z]:/.test(s) ? s.toLowerCase() : s;
}

export interface PendingBrief {
  requestId: string;
  toolName: string;
  title: string;
  titleDetail?: ErrorDetail | null;
  /** The concrete command or file path, truncated */
  detail?: string;
  detailKind?: 'command' | 'file' | 'other' | string;
  at: number;
  /** Asks questions: answered on the session page */
  question?: boolean;
  options?: PermissionOption[];
}

export interface TurnInfo {
  startedAt: number;
  endedAt?: number;
  /** Distinct files the tool reported editing in this turn */
  filesChanged?: number;
  /** Latest tool call of a running turn (broadcast at most every 5 s) */
  activity?: { name: string; title: string; at: number };
  /** The last approval the user rejected in this turn (command / path / title) */
  rejected?: string;
}

/** git.status */
export interface GitStatus {
  branch: string;
  ahead: number;
  behind: number;
  changed: number;
  detached?: boolean;
}

export interface AutoResume {
  /** When the continue message is sent (ms) */
  at: number;
  /** When the tool says the limit resets (ms) */
  resetsAt: number;
  /** five_hour / seven_day / … when the tool says */
  limit?: string;
}

export interface AutoResumePaused {
  resetsAt?: number;
  limit?: string;
  reason: 'repeated' | string;
  hits: number;
}

export interface BackgroundTask {
  id: string;
  /** local_bash, local_agent, workflow, timer, etc. */
  kind: string;
  description: string;
  startedAt: number;
  /** Path of the output file on the host */
  outputFile?: string;
  /** True when the tool provides no way to stop this task from outside */
  unstoppable?: boolean;
  /** Parent tool_call id that spawned this background task */
  toolUseId?: string;
  /** Latest tool or step label currently running in a subagent */
  activity?: string;
  /** Short detail for the active step (command / file path / progress summary) */
  activityDetail?: string;
  /** Cumulative tool calls executed by this subagent */
  toolUses?: number;
  /** Cumulative tokens used by this subagent */
  totalTokens?: number;
  /** True when `session.taskEvents` can inspect structured activity for this task */
  inspectable?: boolean;
}

export interface TaskEventsResponse {
  taskId: string;
  agent?: AgentId;
  tool: ToolKind;
  status: 'running' | 'completed' | 'failed' | 'stopped' | 'unknown' | string;
  description?: string;
  prompt?: string;
  startedAt?: number;
  endedAt?: number;
  toolUses?: number;
  totalTokens?: number;
  missing?: boolean;
  truncated?: boolean;
  source?: string;
  events: HubEvent[];
}

export interface QueuedMessage {
  id: string;
  text: string;
  images: number;
  origin?: string;
  scheduleId?: string;
}

export type SessionScheduleKind = 'cron' | 'once';
export type ScheduleOverlapPolicy = 'skip' | 'queue';

export interface SessionSchedule {
  id: string;
  sessionId: string;
  name: string;
  prompt: string;
  kind: SessionScheduleKind;
  cronExpr?: string;
  overlapPolicy: ScheduleOverlapPolicy;
  enabled: boolean;
  pausedReason?: string;
  maxRuns?: number;
  runCount: number;
  consecutiveErrors: number;
  expiresAt?: number;
  nextRunAt?: number;
  nextRunAtIso?: string;
  lastRunAt?: number;
  lastStatus?: string;
  lastError?: string;
  createdBy: string;
  createdAt: number;
  updatedAt: number;
  hostTimezone?: string;
}

export interface SessionScheduleRun {
  id: string;
  scheduleId: string;
  sessionId: string;
  scheduledAt: number;
  triggeredAt: number;
  status: string;
  reason?: string;
  manual: boolean;
}

export interface SchedulePreviewResult {
  kind: SessionScheduleKind;
  cronExpr?: string;
  nextRuns: number[];
  nextRunsIso: string[];
  hostTimezone: string;
  minGapSecs?: number;
}

export interface UserMessageSummary {
  seq: number;
  ts: number;
  text: string;
  images?: number;
  origin?: string;
}

export interface SlashCommand {
  name: string;
  description?: string;
  hint?: string;
  kind?: 'command' | 'skill' | 'console';
  displayName?: string;
  scope?: string;
}

export interface Snippet {
  name: string;
  text: string;
}

export interface SearchHit {
  sessionId: string;
  seq: number;
  ts: number;
  kind: 'user' | 'assistant';
  title: string;
  agent?: AgentId;
  tool: ToolKind;
  acpAgentId?: string | null;
  acpAgentName?: string | null;
  cwd: string;
  snippet: string;
}

export type SearchSessionScope = 'host' | 'all';
export type SearchMessageRole = 'all' | 'user' | 'assistant';

export interface SessionSearchHit {
  sessionId: string;
  seq: number;
  ts: number;
  snippet: string;
  matchCount: number;
}

export interface GitFile {
  path: string;
  /** git status code (M, A, D…); untracked new files are new */
  status: string;
  diff: string;
}

export interface ModelConfigOption {
  id: string;
  name: string;
  category?: string;
  description: string;
  currentValue: string;
  options: { value: string; name: string }[];
}

export interface ModelOption {
  id: string;
  name: string;
  description?: string;
  /** The model an alias actually maps to */
  resolved?: string;
  /** Supported thinking levels */
  efforts?: string[];
  defaultEffort?: string;
}

export interface ImageRef {
  id: string;
  mimeType: string;
}

export interface QuotaWindow {
  label: string;
  labelKey?: string | null;
  labelParams?: Record<string, unknown> | null;
  usedPercent: number | null;
  /** Millisecond timestamp or ISO string */
  resetsAt?: number | string | null;
  detail?: string;
  detailI18n?: ErrorDetail | null;
}

export interface Quota {
  agent?: AgentId;
  tool: ToolKind;
  accountId?: string | null;
  accountLabel?: string | null;
  authKind?: AccountAuthKind | null;
  isolation?: AccountIsolation | null;
  stale?: boolean;
  needsActivationToProbe?: boolean;
  account?: { email?: string | null; plan?: string | null };
  windows: QuotaWindow[];
  note?: string | null;
  noteDetail?: ErrorDetail | null;
  fetchedAt: number | null;
}

export type AccountAuthKind = 'oauth' | 'apiKey';
export type AccountIsolation = 'isolated' | 'hostActive';
export type AccountState = 'ready' | 'needsLogin' | 'limited' | 'error';

export interface AccountIdentity {
  email?: string | null;
  plan?: string | null;
  workspace?: string | null;
  accountKey?: string | null;
}

export interface ApiKeyConfig {
  apiKey: string;
  authToken: string;
  baseUrl: string;
  defaultModel: string;
  providerName: string;
  extraEnv: Record<string, string>;
}

export interface AccountProfileView {
  id: string;
  agent?: AgentId;
  tool: ToolKind;
  label: string;
  authKind: AccountAuthKind;
  isolation: AccountIsolation;
  active: boolean;
  inUseSessions: number;
  allowAutoFailover: boolean;
  priority: number;
  identity: AccountIdentity;
  apiConfig?: ApiKeyConfig | null;
  state: AccountState;
  stateDetail?: string | null;
  stateI18n?: ErrorDetail | null;
  quota?: Quota | null;
  updatedAt: number;
  /** What the tool really authenticates with (Codex: a custom provider selected in config.toml) */
  actual?: ActualAuth | null;
}

/** Codex `model_provider` from config.toml when it isn't the built-in OpenAI one */
export interface ActualAuth {
  method: 'providerApiKey' | 'providerOpenaiAuth' | 'providerNoAuth' | string;
  provider: string;
  baseUrl?: string | null;
  envKey?: string | null;
  keySet: boolean;
}

export interface ToolNativeStatus {
  loggedIn: boolean;
  authMethod?: string | null;
  email?: string | null;
  plan?: string | null;
  envOverride?: string | null;
  matchedAccountId?: string | null;
  envApiKeyMatchedId?: string | null;
  hasLocalOauth?: boolean;
  detail?: string | null;
  detailI18n?: ErrorDetail | null;
  actual?: ActualAuth | null;
}

export interface ToolAccountsSummary {
  agent?: AgentId;
  tool: ToolKind;
  oauthIsolation: AccountIsolation;
  supportsOauth: boolean;
  supportsApiKey: boolean;
  supportsDeviceAuth: boolean;
  supportsInteractiveLogin: boolean;
  autoFailover: boolean;
  activeAccountId?: string | null;
  nativeStatus?: ToolNativeStatus | null;
  accounts: AccountProfileView[];
  authSchema?: AgentAuthSchema | null;
}

export interface AccountLoginUpdate {
  jobId: string;
  agent?: AgentId;
  tool: ToolKind;
  accountId?: string | null;
  mode: string;
  running: boolean;
  ok?: boolean | null;
  url?: string | null;
  code?: string | null;
  prompt?: string | null;
  inputError?: string | null;
  needsInput: boolean;
  output: string[];
  error?: string | null;
  errorDetail?: ErrorDetail | null;
  /** When the device code expires (ms since the epoch) */
  expiresAt?: number | null;
  providerId?: string | null;
}

export interface AccountQuotaEntry {
  accountId: string;
  label: string;
  authKind: AccountAuthKind;
  isolation: AccountIsolation;
  active: boolean;
  quota?: Quota | null;
  error?: string | null;
  errorDetail?: ErrorDetail | null;
}

export interface ToolQuotasGroup {
  agent?: AgentId;
  tool: ToolKind;
  oauthIsolation: AccountIsolation;
  activeAccountId?: string | null;
  accounts: AccountQuotaEntry[];
  nativeQuota?: Quota | null;
  error?: string | null;
  errorDetail?: ErrorDetail | null;
}

export interface ToolsQuotasResponse {
  agents?: ToolQuotasGroup[];
  tools: ToolQuotasGroup[];
}

export interface FileDiff {
  path: string;
  oldText?: string;
  newText?: string;
  unified?: string;
}

export interface PermissionOption {
  id: string;
  label: string;
  kind: string;
  labelKey?: string | null;
}

/** A question the AI asks the user, sent the same way as approvals: permission_request carries questions */
export interface QuestionOption {
  id: string;
  label: string;
  description?: string;
  labelKey?: string | null;
}

export interface Question {
  id: string;
  header?: string;
  question: string;
  options: QuestionOption[];
  multiSelect?: boolean;
  /** The user may skip the options and write their own answer */
  allowOther?: boolean;
  secret?: boolean;
}

export interface QuestionAnswer {
  questionId: string;
  selected: string[];
  text?: string;
}

export interface PlanEntry {
  content: string;
  status: string;
}

export type ComputerUseEvent = { kind: 'computer_use'; actionId: string; tool: string; status: string; message: string; durationMs: number; images?: ImageRef[] };
/** An AI browser (`yi_browser`) action; `url` is the page it ended on */
export type BrowserUseEvent = { kind: 'browser_use'; actionId: string; tool: string; status: string; message: string; durationMs: number; url?: string; images?: ImageRef[] };
/** Inline Connect card emitted by a Bot (`yi_bot.offer_connector`) */
export type ConnectorOfferEvent = {
  kind: 'connector_offer';
  offerId: string;
  botId: string;
  app: string;
  manifestId?: string | null;
  title?: string | null;
  reason?: string | null;
};
/** Compact Bot memory or overnight Tidy-Up receipt emitted on a Bot session timeline */
export type BotMemoryReceiptEvent = {
  kind: 'bot_memory_receipt';
  botId: string;
  action: 'saved' | 'forgotten' | 'tidy_up' | 'soul_updated' | string;
  summary: string;
  undoId?: string | null;
  added?: number | null;
  removed?: number | null;
  merged?: number | null;
  archived?: number | null;
};
/** Option button on an inline Bot interaction card */
export type BotInteractionOption = {
  id: string;
  label: string;
  style?: 'primary' | 'default' | 'danger' | string;
};
/** Inline Bot human-in-the-loop approval / confirmation card emitted on Bot (and linked Task) chat timelines */
export type BotInteractionEvent = {
  kind: 'bot_interaction';
  interactionId: string;
  botId: string;
  taskId?: string | null;
  interactionKind:
    | 'reply'
    | 'send'
    | 'tool'
    | 'spawn_task'
    | 'upgrade_worktree'
    | 'task_decision'
    | 'task_ready'
    | 'config_change'
    | 'claim_owner'
    | 'confirm'
    | string;
  state: 'pending' | 'resolved' | 'rejected' | 'expired' | string;
  title: string;
  summary: string;
  details?: string | null;
  draftText?: string | null;
  meta?: Record<string, unknown> | null;
  options?: BotInteractionOption[];
  allowEdit?: boolean;
  allowAlways?: boolean;
  createdAt?: number | null;
  expiresAt?: number | null;
  decision?: string | null;
  optionId?: string | null;
  editedText?: string | null;
  comment?: string | null;
  resolvedBy?: string | null;
  result?: string | null;
  resolvedAt?: number | null;
};
/** Personal long-term memory change made or proposed by the AI via `yi_console` / `yi_memory` */
export type MemoryEvent = {
  kind: 'memory';
  action: 'saved' | 'deleted' | 'pending_save' | 'pending_delete' | string;
  scope: MemoryScope;
  projectKey?: string | null;
  projectName?: string | null;
  id: string;
  title: string;
  description?: string;
  mode?: MemoryMode;
  undoId?: string | null;
  pendingId?: string | null;
};

/** High-impact (L2 Confirm) `yi_console` MCP action proposal or execution record */
export type ConsoleActionEvent = {
  kind: 'console_action';
  confirmId: string;
  status: 'pending' | 'approved' | 'rejected' | 'executed' | 'failed' | string;
  domain: string;
  action: string;
  summary: string;
  args?: unknown;
  resultSummary?: string | null;
  resultDetail?: ErrorDetail | null;
};

export type EventBody =
  | ComputerUseEvent
  | BrowserUseEvent
  | MemoryEvent
  | ConsoleActionEvent
  | ConnectorOfferEvent
  | BotMemoryReceiptEvent
  | BotInteractionEvent
  /** `origin`: who sent it when not the person (`bot-engine`: the desktop app's Bot engine) */
  | { kind: 'user_message'; text: string; images?: ImageRef[]; origin?: string }
  | { kind: 'assistant_text'; id: string; text: string }
  /** Questions on the reply `id` that don't block the turn (Codex request_user_input_async); answered with an ordinary message */
  | { kind: 'async_question'; id: string; questions: Question[] }
  /** `deltaSeqStart` is injected by Tauri event batch coalescing (`app/src-tauri/src/hub_events.rs`), not emitted by `yi-agentd` */
  | { kind: 'assistant_delta'; id: string; delta: string; deltaSeq?: number; deltaSeqStart?: number; afterSeq?: number }
  | { kind: 'thinking'; id: string; text: string }
  /** `deltaSeqStart` is injected by Tauri event batch coalescing (`app/src-tauri/src/hub_events.rs`), not emitted by `yi-agentd` */
  | { kind: 'thinking_delta'; id: string; delta: string; deltaSeq?: number; deltaSeqStart?: number; afterSeq?: number }
  | { kind: 'tool_call'; id: string; name: string; title: string; input?: unknown; diffs?: FileDiff[] }
  | { kind: 'tool_result'; id: string; output: string; isError: boolean }
  | {
      kind: 'permission_request';
      requestId: string;
      toolName: string;
      title: string;
      titleDetail?: ErrorDetail | null;
      input?: unknown;
      options: PermissionOption[];
      questions?: Question[];
    }
  | { kind: 'permission_resolved'; requestId: string; optionId: string; answers?: QuestionAnswer[] }
  | { kind: 'plan'; entries: PlanEntry[]; sessionScoped?: boolean }
  | { kind: 'status'; status: SessionStatus; message?: string; detail?: ErrorDetail | null }
  | { kind: 'turn_end'; stopReason?: string | null; model?: string | null }
  | { kind: 'usage'; usage: Usage }
  | { kind: 'error'; message: string; detail?: ErrorDetail | null }
  | { kind: 'system'; text: string; detail?: ErrorDetail | null }
  /** /clear: all events before this one have been deleted on yi-agentd */
  | { kind: 'cleared' }
  /** session.rewind: events from toSeq onward were truncated; optional filesRestored & undoRef */
  | { kind: 'rewound'; toSeq: number; turn: number; filesRestored: boolean; undoRef?: string | null }
  /** Continue with another AI agent: `to` in the original session (the work went to sessionId), else in the new one */
  | { kind: 'handoff'; sessionId: string; agent?: AgentId; tool: ToolKind; acpAgentId?: string | null; to: boolean }
  | {
      kind: 'account_switched';
      fromId?: string | null;
      fromLabel?: string | null;
      toId: string;
      toLabel: string;
      reason: string;
      contextCarried: string;
    }
  /** A turn cut off because the daemon stopped (recorded when it started again) */
  | { kind: 'interrupted'; reason: string }
  /** Usage limit: hit (from the adapter) / scheduled / skipped (reason off|unknown|far|repeated) /
   *  resumed (reason auto|now) / cancelled (reason user|manual|mode|off|busy) */
  | {
      kind: 'rate_limit';
      phase: 'hit' | 'scheduled' | 'skipped' | 'resumed' | 'cancelled';
      resetsAt?: number;
      limit?: string;
      resumeAt?: number;
      reason?: string;
    }
  | {
      kind: 'compact';
      phase: 'start' | 'done' | 'failed';
      trigger?: 'auto' | 'manual';
      preTokens?: number;
      postTokens?: number;
      durationMs?: number;
    };

export type HubEvent = EventBody & { seq: number; ts: number };

/** One in-progress (unfinalized) streaming segment returned by `session.subscribe` / `session.backlog`. */
export interface LiveStreamSegment {
  id: string;
  text: string;
  seq: number;
  afterSeq?: number;
  startedAt: number;
  truncated?: boolean;
}

/** In-progress streaming text/thinking snapshot attached to structured `session.subscribe` / `session.backlog` responses. */
export interface LiveStreamSnapshot {
  text?: LiveStreamSegment[];
  thinking?: LiveStreamSegment[];
}

export interface ToolInfo {
  kind: ToolKind;
  available: boolean;
  path: string | null;
  version: string | null;
  structured: boolean;
  oauthIsolation?: AccountIsolation;
  accountCount?: number;
  activeAccountId?: string | null;
  activeAccountLabel?: string | null;
}

export const supportsAccountsTool = (tool: ToolKind): boolean =>
  tool !== 'opencode' && tool !== 'pi' && tool !== 'acp' && tool !== 'shell' && tool !== 'files' && tool !== 'browser';

export const supportsProviderAuthTool = (tool: ToolKind): boolean => tool === 'opencode' || tool === 'pi';

export interface ProviderCredentialView {
  id: string;
  providerId: string;
  providerName: string;
  label: string;
  authType: 'oauth' | 'key' | 'external' | string;
  methodId?: string | null;
  active: boolean;
  keyPreview?: string | null;
  updatedAt: number;
}

export interface ProviderAuthField {
  key: string;
  label: string;
  placeholder?: string | null;
  defaultValue?: string | null;
  required?: boolean;
}

export interface ProviderAuthMethod {
  id: string;
  kind: 'device' | 'oauth' | 'apiKey' | 'terminal' | string;
  label: string;
  fields?: ProviderAuthField[];
}

export interface ProviderCatalogEntry {
  id: string;
  name: string;
  methods: ProviderAuthMethod[];
  envVars?: string[];
}

export interface ProviderAuthUiHints {
  emptyDescKey?: string | null;
  importPlaceholderKey?: string | null;
  cliLoginCommand?: string | null;
}

export interface ProviderAuthSummary {
  agent?: AgentId;
  tool: ToolKind;
  credentials: ProviderCredentialView[];
  catalog: ProviderCatalogEntry[];
  detectedEnvVars?: string[];
  logins?: AccountLoginUpdate[];
  uiHints?: ProviderAuthUiHints | null;
}

/** A tool upgrade on a host (`tools.update`); versions are what `--version` printed before and after */
export interface ToolJob {
  running: boolean;
  ok: boolean | null;
  error: string | null;
  errorDetail?: ErrorDetail | null;
  from: string | null;
  to: string | null;
  startedAt: number;
  finishedAt: number | null;
  output: string[];
}

/** `tools.latest`, per tool: newest published version (npm tools only), install method, and whether it can be upgraded */
export interface ToolLatest {
  latest?: string;
  error?: string;
  errorDetail?: ErrorDetail | null;
  via?: 'npm' | 'native';
  canUpdate: boolean;
}

export interface AcpAgentConfig {
  id: string;
  name: string;
  enabled: boolean;
  command: string;
  args: string[];
  env: Record<string, string>;
  color?: string | null;
  loginHint?: string | null;
  passMcpServers: boolean;
  authMethod?: string | null;
  bypassArgs?: string[];
  bypassEnv?: Record<string, string>;
}

export interface AcpAgentInfo {
  id: string;
  name: string;
  enabled: boolean;
  available: boolean;
  path?: string | null;
  version?: string | null;
  color?: string | null;
  loginHint?: string | null;
}

export interface AcpCapabilitiesSummary {
  image: boolean;
  loadSession: boolean;
  resume: boolean;
  list: boolean;
  httpMcp: boolean;
  planMode: boolean;
  thoughtLevel: boolean;
}

export interface AcpTestResult {
  ok: boolean;
  resolvedPath?: string | null;
  protocolVersion?: number | null;
  agentName?: string | null;
  agentVersion?: string | null;
  capabilities: AcpCapabilitiesSummary;
  authMethods?: string[];
  models?: ModelOption[];
  error?: string | null;
  errorDetail?: ErrorDetail | null;
  diagnostics?: string | null;
}

export interface Hello {
  protocol: number;
  buildTime?: number;
  daemonVersion: string;
  hostname: string;
  os: string;
  arch: string;
  home: string;
  /** Unified v2 detected AI Agents (built-in + custom ACP) with declarative `capabilities`. */
  agents?: AgentInfo[];
  tools: ToolInfo[];
  acpAgents?: AcpAgentInfo[];
}

/** proxy: forwarded through a paired computer's yi-agentd to a host configured on that computer */
export type HostKind = 'local' | 'ssh' | 'relay' | 'proxy';

export interface SshTarget {
  host: string;
  port: number;
  user: string;
  auth: 'agent' | 'key' | 'password';
  keyPath: string;
  keyText: string;
  passphrase: string;
  password: string;
  jumpHostId: string;
}

export interface HostConfig {
  id: string;
  name: string;
  kind: HostKind;
  ssh?: SshTarget | null;
  pairing?: string | null;
  autoConnect: boolean;
  installService: boolean;
  remoteOs?: string | null;
  remoteArch?: string | null;
  /** Allow paired devices to reach this host through this machine */
  relayShare?: boolean;
  viaHostId?: string | null;
  targetId?: string | null;
}

export interface HostStatus {
  status?: 'connecting' | 'connected' | 'disconnected' | 'error';
  error?: string;
  errorDetail?: ErrorDetail | null;
  code?: string | null;
  hello?: Hello;
  versionMismatch?: boolean;
  clientVersion?: string;
}

export interface HistoryEntry {
  agent?: AgentId;
  tool: ToolKind;
  id: string;
  cwd: string;
  title: string;
  updatedAt: number;
  messageCount?: number | null;
  readable: boolean;
  importedSessionId?: string | null;
  projectRoot?: string | null;
  branch?: string | null;
  fileSize?: number | null;
  noise?: boolean;
}

export interface HistoryListResponse {
  entries: HistoryEntry[];
  noiseCount: number;
  fromCache: boolean;
  syncing: boolean;
  truncated: boolean;
  elapsedMs: number;
}

export interface HistoryReadResponse {
  events: HubEvent[];
  truncated: boolean;
  fileSize?: number | null;
}

export interface HistoryImportItem {
  agent?: AgentId;
  tool: ToolKind;
  id: string;
  cwd: string;
  title?: string;
  updatedAt?: number;
  mode?: SessionMode;
  accountId?: string;
}

export interface HistoryImportResultItem {
  agent?: AgentId;
  tool: ToolKind;
  externalId: string;
  sessionId: string;
  alreadyExisted: boolean;
  error?: string | null;
  errorDetail?: ErrorDetail | null;
}

export interface HistoryImportResponse {
  results: HistoryImportResultItem[];
  imported: number;
  skipped: number;
  failed: number;
}

export interface DirEntry {
  name: string;
  path: string;
  isDir: boolean;
  size: number;
  modified: number;
}

/** One commit from git.log (time is in seconds; refs come from %D, e.g. "HEAD -> main", "tag: v1") */
export interface CommitInfo {
  hash: string;
  short: string;
  parents: string[];
  author: string;
  time: number;
  refs: string[];
  subject: string;
}

/** A file changed by a commit, from git.show: status is the --name-status letter; diff is only filled for the requested paths */
export interface CommitFile {
  path: string;
  status: string;
  added?: number | null;
  deleted?: number | null;
  diff: string;
}

export interface StatusLineSettings {
  items: string[];
  template: string;
  command: string;
  useClaude: boolean;
}

export type McpTransport = 'stdio' | 'http';

export interface McpServerConfig {
  name: string;
  enabled: boolean;
  transport: McpTransport;
  command: string;
  args: string[];
  env: Record<string, string>;
  url: string;
  headers: Record<string, string>;
  agents?: AgentId[];
  tools: ToolKind[];
}

export interface DaemonSettings {
  mcpServers?: McpServerConfig[];
  acpAgents?: AcpAgentConfig[];
  agents?: Record<string, { command: string; extraArgs: string[] }>;
  tools: Record<string, { command: string; extraArgs: string[] }>;
  statusLine: StatusLineSettings;
  snippets: Snippet[];
  /** Minutes idle before the tool process is ended; 30 if unset, 0 never releases */
  idleReleaseMinutes?: number;
  /** Max concurrent chat-mode tool processes; 5 if unset, 0 means unlimited */
  maxLiveProcesses?: number;
  /** Run terminal sessions in tmux; on if unset */
  terminalTmux?: boolean;
  /** Send "continue" automatically after a usage limit resets; on if unset */
  autoResume?: boolean;
  /** Consecutive usage limit hits before pausing auto-continue; 3 if unset, 0 means unlimited */
  autoResumeMaxHits?: number;
  /** UI language last reported by a client (zh / en) */
  uiLang?: string;
  /** Where `git.worktreeAdd` puts worktrees (Bot tasks); `~/.yi-console/worktrees` if unset */
  worktreeRoot?: string;
  /** Automatically rename temporary worktree branches from the first prompt or session title; on if unset (legacy compatibility) */
  worktreeAutoRename?: boolean;
  /** Directory / placeholder codename style for new worktrees (`nature` | `city` | `short-id`) */
  worktreeCodenameStyle?: WorktreeCodenameStyle;
  /** Automatic branch naming strategy (`mcp` | `background-cli` | `off`) */
  worktreeNamingMode?: WorktreeNamingMode;
  /** Automatically name untitled sessions on the first turn via MCP (`session.rename`); on if unset */
  sessionAutoRename?: boolean;
  /** Allow the session AI to rename its own session title via MCP (`session.rename`); on if unset */
  allowAiSessionRename?: boolean;
  /** Custom naming rules for AI session title naming (empty = built-in default) */
  sessionNamingPrompt?: string;
  /** Allow the session AI to rename its own managed worktree branch via MCP (`worktree.rename`); on if unset */
  allowAiWorktreeRename?: boolean;
  /** Custom naming rules for AI worktree branch naming (empty = built-in Conventional Branch default) */
  worktreeNamingPrompt?: string;
  /** The AI browser (`yi_browser`) */
  browser?: BrowserSettings;
  /** Host personal long-term memory (`yi_console` `memory.*` / `yi_memory`) */
  memory?: MemorySettings;
  /** Unified host control-plane MCP (`yi_console`) governance settings */
  consoleMcp?: ConsoleMcpSettings;
}

export type ExternalMcpTier = 'readonly' | 'collaborator' | 'developer' | 'operator';

export interface ExternalMcpPrincipal {
  id: string;
  name?: string;
  enabled?: boolean;
  maxTier?: ExternalMcpTier;
  allowedRoots?: string[];
  maxWorkerPermissionMode?: string | null;
}

export interface ExternalMcpSettings {
  enabled?: boolean;
  allowUnregisteredStdio?: boolean;
  defaultTier?: ExternalMcpTier;
  maxStdioTier?: ExternalMcpTier;
  allowedRoots?: string[];
  principals?: ExternalMcpPrincipal[];
}

export interface ConsoleMcpSettings {
  /** Auto-approve high-impact (L2 Confirm) `yi_console` actions without showing a confirmation card */
  autoApproveHighImpact?: boolean;
  /** Optional per-domain allowlist (e.g. ["session", "worktree"]) that runs L2 Confirm actions automatically */
  autonomousDomains?: string[];
  /** Standalone external MCP (`yi-agentd mcp`) authorization and principal policy */
  external?: ExternalMcpSettings;
}

export interface ReviewFinding {
  id: string;
  severity: 'high' | 'medium' | 'low' | string;
  title: string;
  file?: string | null;
  rawFile?: string | null;
  line?: number | null;
  summary: string;
  suggestion?: string | null;
}

/** Enriched finding returned inside `review.findings.get` (`review_service::snapshot_to_json`). */
export interface ReviewFindingView extends ReviewFinding {
  status?: 'open' | 'adopted' | 'dismissed' | string;
  note?: string;
  updatedBy?: string;
  updatedAt?: number;
  threadCount?: number;
}

export interface ReviewFindingDisposition {
  status: 'open' | 'adopted' | 'dismissed' | string;
  note?: string;
  refId?: string | null;
  updatedBy?: string;
  updatedAt?: number;
}

export interface ReviewFindingsResponse {
  sessionId: string;
  parentSessionId?: string | null;
  status: SessionStatus;
  agent?: AgentId;
  tool: ToolKind;
  model?: string | null;
  round: number;
  hasStructured: boolean;
  source?: 'submitted' | 'parsed' | 'none';
  snapshotTs?: number;
  snapshotSeq?: number;
  prose: string;
  review?: ReviewSessionMeta | null;
  counts: {
    total: number;
    high: number;
    medium: number;
    low: number;
    open: number;
    adopted: number;
    dismissed: number;
  };
  findings: ReviewFindingView[];
  dispositions: Record<string, ReviewFindingDisposition>;
  threads: Record<string, unknown[]>;
}

export interface PendingConsoleConfirm {
  confirmId: string;
  sessionId: string;
  domain: string;
  action: string;
  summary: string;
  args?: unknown;
  createdAt: number;
  principalId?: string;
  clientName?: string;
  cwd?: string;
  tier?: ExternalMcpTier;
}

export type WorktreeCodenameStyle = 'nature' | 'city' | 'short-id';
export type WorktreeNamingMode = 'mcp' | 'background-cli' | 'off';

export type MemoryScope = 'global' | 'project';
export type MemoryMode = 'on-demand' | 'always';
export type MemoryWritePolicy = 'direct' | 'confirm' | 'readonly';

export interface MemorySettings {
  enabled: boolean;
  writePolicy: MemoryWritePolicy | string;
}

export interface MemoryMeta {
  id: string;
  scope: MemoryScope;
  projectKey?: string | null;
  title: string;
  description: string;
  mode: MemoryMode;
  tags?: string[];
  updatedAt: number;
  size: number;
}

export interface MemoryEntry extends MemoryMeta {
  content: string;
}

export interface MemoryProjectInfo {
  key: string;
  displayName: string;
  rootPath: string;
  gitCommonDir?: string | null;
  aliases?: string[];
  count: number;
}

export interface PendingMemory {
  pendingId: string;
  action: 'save' | 'delete' | string;
  scope: MemoryScope;
  projectKey?: string | null;
  projectName?: string | null;
  cwd?: string | null;
  id: string;
  title: string;
  description: string;
  mode: MemoryMode;
  tags?: string[];
  content: string;
  sessionId?: string | null;
  createdAt: number;
}

export interface MemoryImportCandidate {
  source: string;
  path: string;
  suggestedScope: MemoryScope;
  suggestedId: string;
  title: string;
  description: string;
  suggestedMode: MemoryMode;
  content: string;
  alreadyExists: boolean;
}

export interface MemoryListResponse {
  resolvedProject?: MemoryProjectInfo | null;
  projects: MemoryProjectInfo[];
  global: MemoryMeta[];
  project: MemoryMeta[];
  byProject: Record<string, MemoryMeta[]>;
  pending: PendingMemory[];
  settings: MemorySettings;
}

export interface MemoryPreviewResponse {
  prompt: string;
  project?: MemoryProjectInfo | null;
  alwaysCount: number;
  indexCount: number;
  omittedCount: number;
  bytes: number;
}

export interface BrowserSettings {
  /** Chrome / Edge / Chromium to use instead of the one found on the host */
  executablePath?: string;
  /** One shared profile that keeps logins (one session at a time) */
  persistentProfile?: boolean;
  /** Hosts pages may reach (`example.com`, `*.example.com`); empty: no limit */
  allowedDomains?: string[];
  /** Action categories always refused (`eval`, `upload`, `download`, `network`, `storage`) */
  deniedActions?: string[];
  /** Accept invalid HTTPS certificates on every site (localhost always accepts them) */
  ignoreHttpsErrors?: boolean;
  /** Sharp (2x) live view; only offered for the local host */
  hiDpi?: boolean;
}

/** `browser.status`: where a watched AI browser is */
export interface BrowserViewStatus {
  sessionId: string;
  enabled: boolean;
  paused: boolean;
  running: boolean;
  headless: boolean;
  profileId?: string | null;
  profileName?: string | null;
  profileColor?: string | null;
  url: string;
  title: string;
  loading: boolean;
  tabs: { id: string; url: string; title: string; current: boolean }[];
  dialog?: { kind: string; message: string; defaultPrompt: string } | null;
  frame?: string | null;
  busy?: string | null;
  /** The AI's mouse in viewport CSS pixels; `clicks` grows with every press */
  pointer?: { x: number; y: number; clicks: number } | null;
  /** Device preset in force (the size menu or the AI's browser_set) */
  device?: string | null;
  zoom?: number;
  minZoom?: number;
  maxZoom?: number;
  downloadsDir?: string | null;
  downloads?: BrowserDownload[];
}

type ToolLabelResolver = (tool: ToolKind) => string | undefined;
let toolLabelResolver: ToolLabelResolver | null = null;

/** Registered by i18n.ts at startup so types.ts stays free of runtime i18next/JSON imports for Node unit tests. */
export function registerToolLabelResolver(fn: ToolLabelResolver) {
  toolLabelResolver = fn;
}

const TOOL_LABEL_BASE: Record<ToolKind, string> = {
  claude: 'Claude Code',
  codex: 'Codex',
  cursor: 'Cursor',
  kiro: 'Kiro',
  qoder: 'Qoder',
  codebuddy: 'CodeBuddy',
  antigravity: 'Antigravity',
  opencode: 'OpenCode',
  pi: 'Pi',
  acp: 'ACP',
  shell: 'Terminal',
  files: 'Files',
  browser: 'Web Browser',
};

export const TOOL_LABEL: Record<ToolKind, string> = new Proxy(TOOL_LABEL_BASE, {
  get(target, prop: string) {
    if (toolLabelResolver && prop in target) {
      const resolved = toolLabelResolver(prop as ToolKind);
      if (resolved) return resolved;
    }
    return target[prop as ToolKind];
  },
});

/** Look up the live detected custom ACP agent info for a session, if configured on the host. */
export function sessionAcpAgent(
  session: Pick<SessionInfo, 'tool' | 'acpAgentId' | 'agent'> | null | undefined,
  acpAgents?: readonly AcpAgentInfo[],
): AcpAgentInfo | undefined {
  if (!session) return undefined;
  const slug = session.acpAgentId || (session.agent?.startsWith('acp:') ? session.agent.slice(4) : undefined);
  if ((session.tool !== 'acp' && !session.agent?.startsWith('acp:')) || !slug) return undefined;
  return acpAgents?.find((a) => a.id === slug);
}

/** Canonical AI `AgentId` for a session (`"claude"`, `"acp:copilot"`, ...), or `null` for non-AI sessions (`shell`/`files`/`browser`). */
export function sessionAgentId(
  session: Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | null | undefined,
): AgentId | null {
  if (!session) return null;
  const raw = session.agent || (session.tool === 'acp' && session.acpAgentId ? `acp:${session.acpAgentId}` : session.tool);
  if (!raw || raw === 'shell' || raw === 'files' || raw === 'browser' || raw === 'acp') return null;
  return raw;
}

/** True when a session (or session kind string) is backed by an AI Agent rather than Shell / Files / Browser. */
export function isAiSession(
  session: Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | string | null | undefined,
): boolean {
  if (!session) return false;
  if (typeof session === 'string') {
    return session !== 'shell' && session !== 'files' && session !== 'browser';
  }
  return sessionAgentId(session) !== null || session.tool === 'acp';
}

/** Split an `AgentId` into legacy `(tool, acpAgentId?)` for backwards-compatible payload dual-write. */
export function splitAgentId(id: string): { tool: ToolKind; acpAgentId?: string } {
  if (id.startsWith('acp:') && id.length > 4) {
    return { tool: 'acp', acpAgentId: id.slice(4) };
  }
  return { tool: id as ToolKind };
}

/** Look up an `AgentInfo` descriptor from `hello.agents` by `AgentId` or `SessionInfo`. */
export function findAgentInfo(
  agents: readonly AgentInfo[] | undefined,
  idOrSession: string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | null | undefined,
): AgentInfo | undefined {
  if (!agents || !idOrSession) return undefined;
  const id = typeof idOrSession === 'string' ? idOrSession : sessionAgentId(idOrSession);
  if (!id) return undefined;
  return agents.find((a) => a.id === id);
}

const DEFAULT_AGENT_CAPS_EMPTY: AgentCapabilities = {
  structured: true,
  terminal: false,
  permissionModes: { structured: ['default', 'acceptEdits', 'plan', 'bypass'], terminal: [] },
  bypassRestart: 'never',
  midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
  effort: true,
  modelConfig: false,
  nativeFork: false,
  mcp: true,
  authMode: 'none',
  providerMultiCredential: false,
  quota: false,
  sessionUsageMode: 'tokens',
  subagentLogReplay: false,
  nativeStatusline: false,
  history: { supported: false, localListable: false, localReadable: false },
  compact: { hideUserBubble: false, allowIdleActive: false },
  slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
  update: { canUpdate: false },
  resumeCliTemplate: null,
  handoffFormatHintKey: null,
};

const OFFLINE_BUILTIN_CAPS: Record<string, AgentCapabilities> = {
  claude: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
      terminal: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
    },
    bypassRestart: 'onEnter',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: true, allowSlash: true, allowImages: true },
    effort: true,
    modelConfig: false,
    nativeFork: true,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    subagentLogReplay: true,
    nativeStatusline: true,
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: true, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'claude update', npmPackage: '@anthropic-ai/claude-code' },
    resumeCliTemplate: 'claude --resume {id}',
    handoffFormatHintKey: 'jsonlOneJsonObjectPer',
  },
  codex: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
      terminal: ['default', 'auto', 'plan', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: true, allowSlash: true, allowImages: true },
    effort: true,
    modelConfig: false,
    nativeFork: true,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    subagentLogReplay: true,
    nativeStatusline: false,
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: true, allowIdleActive: false },
    slashCommands: { skillAtZero: false, supportsBuiltinReview: true },
    update: { canUpdate: true, displayCommand: 'codex update', npmPackage: '@openai/codex' },
    resumeCliTemplate: 'codex resume {id}',
    handoffFormatHintKey: 'jsonlOneJsonObjectPer2',
  },
  cursor: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'plan', 'bypass'],
      terminal: ['default', 'plan', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: false,
    modelConfig: true,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'none',
    history: { supported: true, localListable: true, localReadable: false },
    compact: { hideUserBubble: true, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'cursor-agent update' },
    resumeCliTemplate: 'cursor-agent --resume {id}',
    handoffFormatHintKey: null,
  },
  kiro: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'plan', 'bypass'],
      terminal: ['default', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: false,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'credits',
    history: { supported: true, localListable: true, localReadable: false },
    compact: { hideUserBubble: false, allowIdleActive: true },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'kiro-cli update' },
    resumeCliTemplate: 'kiro-cli chat --resume-id {id}',
    handoffFormatHintKey: 'jsonlOneJsonObjectPer3',
  },
  qoder: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'bypass'],
      terminal: ['default', 'acceptEdits', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: true },
    effort: false,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'credits',
    history: { supported: true, localListable: false, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'qodercli update' },
    resumeCliTemplate: 'qodercli --resume {id}',
    handoffFormatHintKey: 'jsonlOneJsonObjectPer',
  },
  codebuddy: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'plan', 'bypass'],
      terminal: ['default', 'acceptEdits', 'plan', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: true },
    effort: false,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    history: { supported: true, localListable: false, localReadable: false },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'codebuddy update', npmPackage: '@tencent-ai/codebuddy-code' },
    resumeCliTemplate: 'codebuddy --resume {id}',
    handoffFormatHintKey: 'jsonlOneJsonObjectPer4',
  },
  antigravity: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
      terminal: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
    },
    bypassRestart: 'onToggle',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: true },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    subagentLogReplay: true,
    nativeStatusline: false,
    history: { supported: true, localListable: false, localReadable: false },
    compact: { hideUserBubble: true, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'agy update' },
    resumeCliTemplate: 'agy --conversation {id}',
    handoffFormatHintKey: null,
  },
  opencode: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'plan', 'bypass'],
      terminal: ['default', 'bypass'],
    },
    bypassRestart: 'onToggle',
    midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'providerAuth',
    providerMultiCredential: true,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'opencode upgrade', npmPackage: '@opencode/cli' },
    resumeCliTemplate: 'opencode -s {id}',
    handoffFormatHintKey: null,
  },
  pi: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'plan', 'bypass'],
      terminal: ['default', 'plan'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: true },
    effort: true,
    modelConfig: false,
    nativeFork: true,
    mcp: true,
    authMode: 'providerAuth',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: true, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'pi update', npmPackage: '@earendil-works/pi-coding-agent' },
    resumeCliTemplate: 'pi --session {id}',
    handoffFormatHintKey: 'jsonlOneJsonObjectPer5',
  },
  'github-copilot': {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'auto', 'plan', 'bypass'],
      terminal: ['default', 'plan', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'copilot update', npmPackage: '@github/copilot' },
    resumeCliTemplate: 'copilot --resume {id}',
    handoffFormatHintKey: 'jsonlCopilotEvents',
  },
  kimi: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'plan', 'bypass'],
      terminal: ['default', 'acceptEdits', 'plan', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'kimi upgrade --yes' },
    resumeCliTemplate: 'kimi --session {id}',
    handoffFormatHintKey: 'jsonlKimiWire',
  },
  trae: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'auto', 'plan', 'bypass'],
      terminal: ['default', 'auto', 'plan', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'traecli update' },
    resumeCliTemplate: 'traecli --resume {id}',
    handoffFormatHintKey: 'jsonlOneJsonObjectPer2',
  },
  goose: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'auto', 'bypass'],
      terminal: ['default', 'auto', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: false,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'providerAuth',
    providerMultiCredential: true,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'goose update' },
    resumeCliTemplate: 'goose session -r --session-id {id}',
    handoffFormatHintKey: null,
  },
  amp: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'bypass'],
      terminal: ['default', 'bypass'],
    },
    bypassRestart: 'onToggle',
    midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: false, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'amp update', npmPackage: '@sourcegraph/amp' },
    resumeCliTemplate: 'amp threads continue {id}',
    handoffFormatHintKey: null,
  },
  devin: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
      terminal: ['default', 'acceptEdits', 'auto', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: false,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: false, localReadable: false },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'devin update' },
    resumeCliTemplate: 'devin --resume {id}',
    handoffFormatHintKey: null,
  },
  grok: {
    structured: true,
    terminal: true,
    permissionModes: {
      structured: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
      terminal: ['default', 'auto', 'bypass'],
    },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: true },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    sessionUsageMode: 'tokens',
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true, displayCommand: 'grok update', npmPackage: '@xai-official/grok' },
    resumeCliTemplate: 'grok --resume {id}',
    handoffFormatHintKey: null,
  },
  shell: { ...DEFAULT_AGENT_CAPS_EMPTY, structured: false, terminal: true, permissionModes: { structured: [], terminal: [] }, effort: false, mcp: false },
  files: { ...DEFAULT_AGENT_CAPS_EMPTY, structured: false, terminal: false, permissionModes: { structured: [], terminal: [] }, effort: false, mcp: false },
  browser: { ...DEFAULT_AGENT_CAPS_EMPTY, structured: false, terminal: false, permissionModes: { structured: [], terminal: [] }, effort: false, mcp: false },
};

/** Offline fallback capabilities used only when the host is disconnected or lacks `hello.agents`. */
export function defaultCapabilitiesFor(id: string | null | undefined): AgentCapabilities {
  if (!id) return DEFAULT_AGENT_CAPS_EMPTY;
  return OFFLINE_BUILTIN_CAPS[id] ?? DEFAULT_AGENT_CAPS_EMPTY;
}

const NON_AI_KINDS = new Set<string>(['shell', 'files', 'browser']);

/** Built-in AI agent IDs derived from `OFFLINE_BUILTIN_CAPS` (the single offline fallback table).
 * Used only when a host is offline (`hello` absent) or a v1 daemon omits `hello.agents`. */
export function offlineBuiltinAgentIds(
  predicate?: (caps: AgentCapabilities, id: AgentId) => boolean,
): AgentId[] {
  const out: AgentId[] = [];
  for (const [id, caps] of Object.entries(OFFLINE_BUILTIN_CAPS)) {
    if (NON_AI_KINDS.has(id)) continue;
    if (!predicate || predicate(caps, id)) out.push(id);
  }
  return out;
}

/** Resolve built-in AI agent IDs from live `hello.agents`, falling back to `OFFLINE_BUILTIN_CAPS`
 * when disconnected or connected to a v1 daemon so offline remote cards never render blank. */
export function resolveBuiltinAgentIds(
  agents: readonly AgentInfo[] | undefined,
  predicate?: (caps: AgentCapabilities, info?: AgentInfo) => boolean,
): AgentId[] {
  if (agents && agents.some((a) => !a.custom)) {
    return agents
      .filter((a) => !a.custom && (!predicate || predicate(a.capabilities, a)))
      .map((a) => a.id);
  }
  return offlineBuiltinAgentIds((caps) => !predicate || predicate(caps, undefined));
}

/** Resolve human-readable label and accent color for any `AgentId` or session kind.
 * Prefers live `AgentInfo.displayName` / `AgentInfo.color` from `hello.agents`, falling back
 * to `TOOL_LABEL` and `var(--c-<id>, var(--c-acp))` (high-contrast in both light and dark modes)
 * for offline or newly added built-in agents. */
export function resolveAgentDisplay(
  id: string,
  agents?: readonly AgentInfo[],
  acpAgents?: readonly Pick<AcpAgentInfo, 'id' | 'name' | 'color'>[],
): { label: string; color: string } {
  const live = agents?.find((a) => a.id === id);
  if (id.startsWith('acp:')) {
    const slug = id.slice(4);
    const acp = acpAgents?.find((a) => a.id === slug);
    return {
      label: live?.displayName || acp?.name || slug || TOOL_LABEL.acp,
      color: live?.color || acp?.color || 'var(--c-acp)',
    };
  }
  const label = live?.displayName || (TOOL_LABEL as Record<string, string>)[id] || id;
  const color =
    live?.color ||
    (id && /^[a-z0-9][a-z0-9_-]*$/.test(id) ? `var(--c-${id}, var(--c-acp))` : 'var(--c-acp)');
  return { label, color };
}

/** Resolve live `AgentCapabilities` from `hello.agents` with safe offline fallback. */
export function agentCaps(
  idOrSession: string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | null | undefined,
  agents?: readonly AgentInfo[],
): AgentCapabilities {
  const live = findAgentInfo(agents, idOrSession);
  if (live?.capabilities) return live.capabilities;
  const id = typeof idOrSession === 'string' ? idOrSession : (sessionAgentId(idOrSession) ?? idOrSession?.tool);
  return defaultCapabilitiesFor(id);
}

/** Human-readable AI agent / session label, resolving live `hello.agents` + custom ACP snapshot fallback. */
export function sessionToolLabel(
  session: Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId' | 'acpAgentName'> | null | undefined,
  acpAgents?: readonly AcpAgentInfo[],
  agents?: readonly AgentInfo[],
): string {
  if (!session) return '';
  const liveAgent = findAgentInfo(agents, session);
  if (liveAgent?.displayName) return liveAgent.displayName;
  const isCustomAcp =
    session.agent?.startsWith('acp:') ||
    !!session.acpAgentId ||
    (!session.agent && session.tool === 'acp');
  if (isCustomAcp) {
    const live = sessionAcpAgent(session, acpAgents);
    const slug = session.acpAgentId || (session.agent?.startsWith('acp:') ? session.agent.slice(4) : undefined);
    return live?.name || session.acpAgentName || slug || TOOL_LABEL.acp;
  }
  const key = session.agent || session.tool;
  return (TOOL_LABEL as Record<string, string>)[key] ?? key;
}

/** Resolve ToolBadge props (`tool`, `label`, `color`) for any session (legacy built-in, v2 built-in, custom ACP, or non-AI). */
export function resolveSessionBadge(
  session: Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId' | 'acpAgentName'>,
  agents?: readonly AgentInfo[],
  acpAgents?: readonly AcpAgentInfo[],
): { tool: string; label?: string; color?: string } {
  const aid = sessionAgentId(session);
  if (aid) {
    if (aid.startsWith('acp:')) {
      const acp = sessionAcpAgent(session, acpAgents);
      const live = agents?.find((a) => a.id === aid);
      return {
        tool: 'acp',
        label: live?.displayName || acp?.name || session.acpAgentName || aid.slice(4),
        color: live?.color || acp?.color || undefined,
      };
    }
    const disp = resolveAgentDisplay(aid, agents, acpAgents);
    return { tool: aid, label: disp.label, color: disp.color };
  }
  if (session.tool === 'acp') {
    const acp = sessionAcpAgent(session, acpAgents);
    return { tool: 'acp', label: acp?.name || session.acpAgentName || undefined, color: acp?.color || undefined };
  }
  return { tool: session.tool };
}

/** Resolve a usage_log agent/tool bucket key (e.g. `"claude"` or `"acp:copilot"`) into display metadata. */
export function parseUsageToolKey(
  key: string,
  acpAgents?: readonly AcpAgentInfo[],
  agents?: readonly AgentInfo[],
): { tool: ToolKind; acpId?: string; acpAgent?: AcpAgentInfo; label: string; color?: string } {
  const liveAgent = agents?.find((a) => a.id === key);
  if (key.startsWith('acp:')) {
    const acpId = key.slice(4);
    const acpAgent = acpAgents?.find((a) => a.id === acpId);
    return {
      tool: 'acp',
      acpId,
      acpAgent,
      label: liveAgent?.displayName || acpAgent?.name || acpId || TOOL_LABEL.acp,
      color: liveAgent?.color || acpAgent?.color || undefined,
    };
  }
  const tool = key as ToolKind;
  return { tool, label: liveAgent?.displayName || TOOL_LABEL[tool] || key, color: liveAgent?.color || undefined };
}

type LocalHostLabelResolver = () => string | undefined;
let localHostLabelResolver: LocalHostLabelResolver | null = null;

/** Registered by i18n.ts at startup so types.ts stays free of runtime i18next/JSON imports for Node unit tests. */
export function registerLocalHostLabelResolver(fn: LocalHostLabelResolver) {
  localHostLabelResolver = fn;
}

/** Display name for a host: local hosts always follow the active UI language rather than persisted config text. */
export function hostDisplayName(host: HostConfig | { config: HostConfig } | null | undefined, fallback = ''): string {
  if (!host) return fallback;
  const cfg = 'config' in host ? host.config : host;
  if (cfg.kind === 'local') {
    return localHostLabelResolver?.() || 'Local';
  }
  return cfg.name || fallback;
}

/** Return a host list with every local host's config name resolved to the active UI language, preserving the array reference when unchanged. */
export function localizeHostEntries<T extends { config: HostConfig }>(hosts: T[]): T[] {
  let changed = false;
  const next = hosts.map((h) => {
    if (h.config.kind !== 'local') return h;
    const name = hostDisplayName(h.config);
    if (h.config.name === name) return h;
    changed = true;
    return { ...h, config: { ...h.config, name } };
  });
  return changed ? next : hosts;
}

export interface NotifyPrefs {
  enabled: boolean;
  onTurnEnd: boolean;
  onPermission: boolean;
  /** away: notify only when the window isn't in front or another session is being viewed; always: always notify */
  when: 'away' | 'always';
  /** false: hide reply text and command details from system/lock-screen notifications */
  showPreview?: boolean;
}

export interface BackgroundPrefs {
  enabled: boolean;
  backToBackground: boolean;
  excludeFromRecents: boolean;
}

export interface SessionCachePrefs {
  /** Max total disk usage in MiB (`0` disables local caching; default 100) */
  maxMb: number;
}

export interface SessionCacheStats {
  totalBytes: number;
  sessionCount: number;
  maxBytes: number;
  maxMb: number;
}

export interface ClientSettings {
  proxy: { mode: string; url: string };
  notify: NotifyPrefs;
  background?: BackgroundPrefs;
  sessionCache?: SessionCachePrefs;
}

export interface NavLocation {
  path: string;
  absPath: string;
  line: number;
  /** 0-based UTF-16 code-unit column within `line` */
  col: number;
  /** Length in UTF-16 code units */
  len: number;
  endLine?: number | null;
  kind: string;
  symbol: string;
  container?: string | null;
  preview: string;
  score: number;
  source: 'import' | 'local' | 'same-file' | 'index' | 'path' | string;
}

export interface NavDefinitionResult {
  provider: string;
  kind: 'symbol' | 'path' | string;
  query: string;
  atDefinition: boolean;
  locations: NavLocation[];
}

export interface NavReferenceHit {
  path: string;
  absPath: string;
  line: number;
  /** 0-based UTF-16 code-unit column within `line` */
  col: number;
  /** Length in UTF-16 code units */
  len: number;
  text: string;
  isDefinition: boolean;
  contextStartLine: number;
  context: string[];
}

export interface NavReferencesResult {
  provider: string;
  symbol: string;
  truncated: boolean;
  totalFiles: number;
  totalHits: number;
  hits: NavReferenceHit[];
}

export interface SidebarOrder {
  rev: number;
  pinned: string[];
  dirs: string[];
  browsers: string[];
  flat: string[];
  groups: Record<string, string[]>;
}

export type SidebarOrderScope = 'pinned' | 'dirs' | 'browsers' | 'dir' | 'flat' | 'all';

export interface SidebarOrderSetParams {
  scope: SidebarOrderScope;
  dir?: string;
  ids?: string[];
  order?: SidebarOrder;
  reset?: boolean;
  expectedRev?: number;
}
