// Bots & External Connectors client state.
//
// Both the Bot engine and the YCP v1 connector gateway run directly inside `yi-agentd`.
// Every connected host exposes `bots.*`, `tasks.*`, `interactions.*`, and `connectors.*` over normal
// daemon RPC (`rpc(hostId, method, params)`), and pushes live updates via `bots.event` notifications.
// A Bot source (`src`) is simply a `hostId` (defaulting to `'local'`).

import { createContext, useCallback, useContext, useSyncExternalStore } from 'react';
import { createBotAttentionAutoResolver, type AutoResolveResult } from './botAttention';
import { getT } from './i18n';
import type { ConnectorManifestI18n, SchemaFieldLocaleText } from './connectorI18n';
import { rpc } from './transport';
import type { AgentId, SessionInfo } from './types';

const tBots = getT('bots');

export type PolicyDecision = 'auto' | 'confirm' | 'deny';

export interface ActionPolicy {
  replyOwner: PolicyDecision;
  replyExternal: PolicyDecision;
  sendExternal: PolicyDecision;
  spawnReadonlyTask: PolicyDecision;
  spawnMutateTask: PolicyDecision;
  toolRead: PolicyDecision;
  toolWrite: PolicyDecision;
  toolDestructive: PolicyDecision;
  toolOverrides?: Record<string, PolicyDecision>;
}

export interface OwnerIdentity {
  connectorId: string;
  ids: string[];
}

export type RuleAction = 'drop' | 'record' | 'route';

export interface RuleMatch {
  connectors?: string[];
  eventTypes?: string[];
  channelTypes?: string[];
  channels?: string[];
  excludeChannels?: string[];
  senders?: string[];
  senderRoles?: string[];
  addressed?: boolean | null;
  keywords?: string[];
  excludeKeywords?: string[];
  regex?: string | null;
  meta?: Record<string, unknown>;
}

export interface RuleRouteOptions {
  policy?: PolicyDecision | null;
  hintSop?: string | null;
  allowedTaskModes?: string[];
  note?: string;
  debounceMs?: number;
}

export interface IngressRule {
  id: string;
  name: string;
  enabled: boolean;
  match: RuleMatch;
  action: RuleAction;
  route?: RuleRouteOptions;
}

export interface BotTidyUpConfig {
  enabled: boolean;
  schedule?: 'night' | 'week';
}

export interface BotLookAroundConfig {
  enabled: boolean;
  schedule?: 'weekdays-4h' | 'weekdays-2h' | 'mornings' | 'daily';
  focus?: string;
}

export interface BotSuggestion {
  id: string;
  botId: string;
  dedupeKey: string;
  source: string;
  title: string;
  why: string;
  draftPrompt: string;
  link?: string | null;
  status: 'open' | 'started' | 'dismissed' | string;
  createdAt: number;
  updatedAt: number;
  expiresAt: number;
}

export interface BotMemoryLineView {
  date?: string;
  kind?: 'rule' | 'preference' | 'decision' | 'lesson' | 'fact' | string;
  protected: boolean;
  source?: string;
  text: string;
  raw: string;
  lineIdx?: number;
}

export interface BotMemoryHistoryRow {
  undoId: string;
  at: number;
  file: string;
  origin: string;
  summary: string;
  undoable: boolean;
  undone?: boolean;
}

export interface BotMemoryFilesView {
  dir: string;
  soul: string;
  memory: string;
  memoryLines: number;
  memoryCap: number;
  parsedLines: BotMemoryLineView[];
  history: BotMemoryHistoryRow[];
  topics: { name: string; path: string; bytes: number; updatedAt: number }[];
  journals: { name: string; path: string; preview: string; lines: number }[];
  tidyUp: {
    enabled: boolean;
    schedule: string;
    lastRunAt?: number | null;
    lastSummary?: string | null;
    lastUndoId?: string | null;
    dirty: boolean;
  };
}

export interface BotConfig {
  id: string;
  name: string;
  /** Built-in preset avatar id (e.g. "panda", "red-panda"). */
  avatar?: string | null;
  enabled: boolean;
  dryRun?: boolean;
  workspaces: { host: string; cwd: string; name?: string; about?: string }[];
  bot: {
    host: string;
    cwd: string;
    tool: AgentId;
    model?: string | null;
    effort?: string | null;
    permissionMode?: string | null;
    accountId?: string | null;
  };
  task: {
    tool: AgentId;
    tools?: AgentId[];
    model?: string | null;
    effort?: string | null;
    accountId?: string | null;
    permissionMode: string;
    computerUse?: boolean;
    browserUse?: boolean;
    maxConcurrent: number;
    timeoutMinutes: number;
    keepDays?: number;
  };
  triggers: string[];
  notify: string[];
  rules?: IngressRule[];
  policy?: ActionPolicy;
  owners?: OwnerIdentity[];
  budget: { tasksPerDay: number; tokensPerDay?: number };
  routines?: Routine[];
  activeHours?: { days: number[]; start: string; end: string } | null;
  prompt: { role: string; communication: string; delivery: string };
  sops?: Sop[];
  promptRevision: number;
  compactAt: number;
  tidyUp?: BotTidyUpConfig;
  lookAround?: BotLookAroundConfig;
}

export interface SopRef {
  slug: string;
  title?: string;
  when?: string;
  content: string;
}

export interface Sop {
  id: string;
  name: string;
  when: string;
  how: string;
  askHuman?: string;
  delivery?: string;
  enabled: boolean;
  version?: number;
  references?: SopRef[];
}

export interface MemoryItem {
  id: string;
  botId: string;
  scope: string;
  content: string;
  source: string;
  updatedAt: number;
}

export interface PriorSession {
  sessionId: string;
  mode: 'repo' | 'worktree' | 'scratch';
  cwd: string;
  summary?: string;
  endedAt: number;
  cleaned?: boolean;
}

export interface Routine {
  id: string;
  name: string;
  schedule: string;
  prompt: string;
  sopId?: string | null;
  enabled: boolean;
}

export interface RoutineRun {
  id: string;
  botId: string;
  routineId: string;
  name: string;
  state: string;
  manual: boolean;
  summary: string;
  startedAt: number;
  endedAt?: number | null;
}

export interface InteractionOption {
  id: string;
  label: string;
  style?: 'primary' | 'default' | 'danger' | string;
}

export interface ExternalCardRef {
  connectorId: string;
  outboxId: string;
  channelId?: string | null;
  threadId?: string | null;
  externalMessageId?: string | null;
}

export interface InteractionRow {
  id: string;
  botId: string;
  taskId?: string | null;
  eventId?: string | null;
  kind: 'reply' | 'send' | 'tool' | 'spawn_task' | 'task_decision' | 'task_ready' | 'upgrade_worktree' | 'config_change' | 'claim_owner' | 'confirm' | string;
  state: 'pending' | 'resolved' | 'rejected' | 'expired' | string;
  title: string;
  summary: string;
  details?: string | null;
  payload?: Record<string, unknown>;
  options?: InteractionOption[];
  allowEdit?: boolean;
  allowAlways?: boolean;
  decision?: string | null;
  optionId?: string | null;
  editedText?: string | null;
  comment?: string | null;
  resolvedBy?: string | null;
  result?: string | null;
  externalRefs?: ExternalCardRef[];
  createdAt: number;
  expiresAt?: number | null;
  resolvedAt?: number | null;
}

export type TaskState = 'queued' | 'working' | 'needsYou' | 'reviewing' | 'ready' | 'failed' | 'done' | 'stopped';

export interface TaskRow {
  id: string;
  botId: string;
  host: string;
  sessionId?: string | null;
  state: TaskState;
  title: string;
  eventIds: string[];
  threads: string[];
  cwd: string;
  workspace: string;
  worktree?: {
    path?: string;
    branch: string;
    repo?: string;
    repoRoot?: string;
    dirty?: boolean;
    unmerged?: boolean;
    error?: string;
    botCreated?: boolean;
  } | null;
  spec: {
    mode?: 'worktree' | 'repo' | 'scratch';
    sop?: string;
    sopName?: string;
    sopVersion?: number;
    priorSessions?: PriorSession[];
    priorSummary?: string;
    reviewCount?: number;
    pendingBrief?: boolean;
    computerUse?: boolean;
    browserUse?: boolean;
    [key: string]: unknown;
  };
  lastReport?: {
    state: string;
    summary: string;
    question?: string;
    options?: string[];
    details?: string;
    learned?: string;
    answered?: string;
    reviewNote?: string;
    links?: string[];
    auto?: boolean;
    at: number;
  } | null;
  hold: boolean;
  manual: boolean;
  createdAt: number;
  startedAt?: number | null;
  endedAt?: number | null;
  cleanedAt?: number | null;
}

export interface KeptWorktreeInfo {
  taskId: string;
  title: string;
  path: string;
  branch: string;
  reason: 'dirty' | 'unmerged' | 'error';
}

export interface CleanupSkippedItem {
  taskId: string;
  reason:
    | 'notFound'
    | 'notEnded'
    | 'alreadyClean'
    | 'worktreeDirty'
    | 'worktreeUnmerged'
    | 'pendingInteraction'
    | string;
  state?: string;
}

export interface CleanupFailedItem {
  taskId: string;
  error: string;
}

export interface CleanupEndedResult {
  ok: boolean;
  botId: string;
  dryRun: boolean;
  deleteRecords?: boolean;
  matched: number;
  cleaned: number;
  recordsDeleted?: number;
  wouldDeleteRecords?: number;
  sessionsDeleted: number;
  sessionsUnbound: number;
  worktreesRemoved: number;
  worktreesKept: number;
  keptWorktrees: KeptWorktreeInfo[];
  skipped: CleanupSkippedItem[];
  failed: CleanupFailedItem[];
  hasMore: boolean;
  remaining: number;
  note?: string;
}

export interface DeleteTaskResult {
  ok: boolean;
  taskId: string;
  deleted: boolean;
  keptReason?: 'dirty' | 'unmerged' | 'error' | null;
  worktreePath?: string | null;
  worktreeBranch?: string | null;
  worktreeRemoved: boolean;
  sessionsDeleted: number;
  sessionsUnbound: number;
}

export interface Attention {
  id: string;
  botId: string;
  taskId?: string | null;
  source?: string | null;
  text: string;
  urgency: string;
  at: number;
}

export interface ConnectorBinding {
  id: string;
  connectorId: string;
  botId: string;
  enabled: boolean;
  scopes: string[];
  meta?: Record<string, unknown>;
  createdAt: number;
}

export interface FunnelCounts {
  received: number;
  filtered: number;
  recorded: number;
  routed: number;
  autoDone: number;
  pending: number;
}

export interface FunnelEventRow {
  id: string;
  connectorId: string;
  channelName?: string;
  channelType?: string;
  sender: string;
  senderName: string;
  senderRole: string;
  addressed: boolean;
  text: string;
  at: number;
  disposition: string;
  matchedRuleId?: string | null;
  matchedRuleName?: string | null;
  note: string;
}

export interface FunnelReport {
  botId: string;
  counts: FunnelCounts;
  events: FunnelEventRow[];
}

export interface BotEntry {
  config: BotConfig;
  notes?: string;
  session: { host: string; sessionId: string } | null;
  state: string;
  error?: string | null;
  waiting: number;
  context?: number | null;
  attention: Attention[];
  interactions: InteractionRow[];
  bindings?: ConnectorBinding[];
  lastRuns?: Record<string, RoutineRun>;
  tokensToday?: number;
  openSuggestions?: number;
  funnelToday?: FunnelCounts;
  tasks: TaskRow[];
}

export interface BotAttachment {
  id: string;
  kind: string;
  name?: string | null;
  mimeType?: string | null;
  sizeBytes?: number | null;
  fetchRef?: string | null;
  url?: string | null;
}

export interface EventRow {
  id: string;
  connectorId: string;
  botId: string;
  eventKey: string;
  eventType: string;
  thread: string;
  channelId?: string;
  channelType?: string;
  channelName?: string;
  replyToId?: string | null;
  isThreadScoped?: boolean;
  sender: string;
  senderName: string;
  senderRole: string;
  addressed: boolean;
  text: string;
  url?: string | null;
  attachments?: BotAttachment[];
  meta?: Record<string, unknown>;
  at: number;
  disposition: string;
  matchedRuleId?: string | null;
  taskId?: string | null;
  note: string;
}

export interface OutboxRow {
  id: string;
  idempotencyKey: string;
  connectorId: string;
  botId?: string | null;
  bindingId?: string | null;
  action: string;
  target?: { threadId?: string | null; channelId?: string | null; replyToId?: string | null; externalMessageId?: string | null };
  payload: { text: string; format?: string; meta?: Record<string, unknown> };
  state: string;
  leaseToken?: string | null;
  leaseExpiresAt?: number | null;
  attempts: number;
  error?: string | null;
  externalMessageId?: string | null;
  nextAt: number;
  createdAt: number;
  updatedAt: number;
}

export interface GatewayStatus {
  running: boolean;
  port: number;
  preferredPort: number;
  url: string;
  protocolVersion: string;
  discoveryPath: string;
  error?: string | null;
}

export interface ExternalConnector {
  id: string;
  name: string;
  mode: 'standalone' | 'managed' | string;
  enabled: boolean;
  tokenPrefix: string;
  command: string[];
  cwd: string;
  config: Record<string, unknown>;
  manifestDir: string;
  createdAt: number;
  updatedAt: number;
}

export interface McpServerRef {
  name: string;
  description?: string;
  transport: 'http' | 'sse' | 'stdio' | string;
  url?: string | null;
  headers?: Record<string, string>;
  command?: string | null;
  args?: string[];
  cwd?: string | null;
  env?: Record<string, string>;
  mount?: 'bot_and_tasks' | 'bot_only' | 'tasks_only' | string;
  riskDefault?: 'read' | 'write' | 'destructive' | string;
  source?: 'builtin' | 'external' | 'native' | string;
}

export interface ConnectorToolDef {
  server?: string;
  name: string;
  domain?: string;
  description: string;
  risk: 'read' | 'write' | 'destructive' | string;
  annotations?: Record<string, unknown>;
  inputSchema?: Record<string, unknown>;
}

export interface LiveConnectorStatus {
  online: boolean;
  sessionId: string;
  transport: 'ws' | 'stdio' | string;
  clientInfo?: { name: string; version: string; language?: string; homepage?: string };
  capabilities: string[];
  mcpServers: McpServerRef[];
  promptHint?: string | null;
  health?: { state: string; detail: string };
  metrics?: Record<string, unknown>;
  connectedAt: number;
  lastHeartbeatAt: number;
}

export interface ExternalConnectorEntry {
  connector: ExternalConnector;
  bindings: ConnectorBinding[];
  live: LiveConnectorStatus | null;
  managedRunning: boolean;
  pendingOutbox: number;
  lastEventAt?: number | null;
}

export interface ConnectorSetup {
  modeLabel?: string;
  recommended?: boolean;
  experimental?: boolean;
  authType?: string;
  docsUrl?: string;
  summary?: string;
  steps?: string[];
  supportsOwnerClaim?: boolean;
  secondaryAuth?: {
    mode: string;
    requiresFields?: string[];
  };
}

export interface DiscoveredManifest {
  id: string;
  name: string;
  version: string;
  description?: string;
  language?: string;
  category?: string;
  icon?: string;
  iconData?: string;
  group?: string;
  groupName?: string;
  developerOnly?: boolean;
  capabilities?: string[];
  command: string[];
  dir: string;
  configSchema?: Record<string, unknown>;
  setup?: ConnectorSetup;
  i18n?: Record<string, ConnectorManifestI18n>;
}

export interface SchemaProp {
  type?: string;
  title?: string;
  description?: string;
  enum?: string[];
  default?: unknown;
  items?: { enum?: string[]; type?: string };
  'x-secret'?: boolean;
  'x-ui'?: string;
  'x-advanced'?: boolean;
  'x-placeholder'?: string;
  'x-i18n'?: Record<string, SchemaFieldLocaleText>;
}

export interface ConnectorAuthQr {
  qrContent?: string;
  qrImageDataUrl?: string;
  verificationUrl?: string;
  userCode?: string;
  expiresAt?: number;
  hint?: string;
}

export interface ConnectorAuthOwnerHint {
  id: string;
  label?: string | null;
}

export interface ConnectorAuthSnapshot {
  authSessionId: string;
  status:
    | 'starting'
    | 'pending'
    | 'scanned'
    | 'working'
    | 'input_required'
    | 'confirmed'
    | 'expired'
    | 'cancelled'
    | 'error';
  qr?: ConnectorAuthQr | null;
  accountHint?: string | null;
  message?: string | null;
  inputPrompt?: string | null;
  inputFields?: { required?: string[]; properties?: Record<string, SchemaProp> } | null;
  accountLabel?: string | null;
  detail?: string | null;
  retryable?: boolean | null;
  providedKeys?: string[];
  ownerHint?: ConnectorAuthOwnerHint | null;
  secondaryAuth?: boolean;
  expiresAt?: number;
  updatedAt?: number;
}

export interface BuiltinSpec {
  id: string;
  name: { zh: string; en: string };
  description: { zh: string; en: string };
  category?: string;
  icon?: string;
  capabilities: string[];
  config: { type?: string; required?: string[]; properties?: Record<string, SchemaProp> };
  prompt?: string | null;
  singleton?: boolean;
}

export interface BuiltinInstance {
  id: string;
  connectorId: string;
  name: string;
  config: Record<string, unknown>;
  enabled: boolean;
}

export interface ConnectorsOverview {
  gateway: GatewayStatus;
  external: ExternalConnectorEntry[];
  builtins: BuiltinSpec[];
  instances: BuiltinInstance[];
  manifests?: DiscoveredManifest[];
}

export interface HostBots {
  hostId: string;
  list: BotEntry[] | null;
  gateway: GatewayStatus | null;
  error?: string;
}

interface BotsState {
  byHost: Record<string, HostBots>;
  /** Convenience alias for the local host's Bot list (null when local daemon isn't connected) */
  list: BotEntry[] | null;
}

let st: BotsState = { byHost: {}, list: null };
const subs = new Set<() => void>();

function set(nextByHost: Record<string, HostBots>) {
  st = { byHost: nextByHost, list: nextByHost['local']?.list ?? null };
  for (const f of subs) f();
}

export function useBots<T>(sel: (s: BotsState) => T): T {
  return useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    () => sel(st),
  );
}

export function botsState() {
  return st;
}

export function normSrc(src?: string | null): string {
  return src && src.trim() ? src : 'local';
}

const inflight = new Map<string, Promise<void>>();
const again = new Set<string>();
const epochs = new Map<string, number>();

function epochOf(id: string): number {
  return epochs.get(id) ?? 0;
}

/** Refetch Bots from a connected host's `yi-agentd`; concurrent calls fold cleanly. */
export function refreshBots(hostId = 'local'): Promise<void> {
  const id = normSrc(hostId);
  const running = inflight.get(id);
  if (running) {
    again.add(id);
    return running;
  }
  const myEpoch = epochOf(id);
  const startedAt = Date.now();
  const p = rpc<{ bots: BotEntry[]; gateway?: GatewayStatus }>(id, 'bots.list', {})
    .then((r) => {
      if (epochOf(id) !== myEpoch) return;
      const bots = (r.bots ?? []).map((b) => {
        if (!b.attention?.length) return b;
        const filtered = attentionAutoResolver.filterStaleAttention(id, startedAt, b.attention);
        return filtered.length === b.attention.length ? b : { ...b, attention: filtered };
      });
      set({
        ...st.byHost,
        [id]: { hostId: id, list: bots, gateway: r.gateway ?? null },
      });
    })
    .catch((e) => {
      if (epochOf(id) !== myEpoch) return;
      // Older daemons without bots.list simply leave this host with no Bots section
      const msg = String(e?.message ?? e);
      const unsupported = /unknown method|not found|not initialized/i.test(msg);
      if (unsupported) {
        if (st.byHost[id]) {
          const copy = { ...st.byHost };
          delete copy[id];
          set(copy);
        }
      } else {
        set({
          ...st.byHost,
          [id]: { hostId: id, list: st.byHost[id]?.list ?? null, gateway: st.byHost[id]?.gateway ?? null, error: msg },
        });
      }
    })
    .finally(() => {
      if (inflight.get(id) === p) inflight.delete(id);
      if (epochOf(id) !== myEpoch) return;
      if (again.delete(id)) {
        void refreshBots(id);
      }
    });
  inflight.set(id, p);
  return p;
}

export function dropHostBots(hostId: string) {
  const id = normSrc(hostId);
  epochs.set(id, epochOf(id) + 1);
  again.delete(id);
  inflight.delete(id);
  attentionAutoResolver.resetHost(id);
  if (!st.byHost[id]) return;
  const copy = { ...st.byHost };
  delete copy[id];
  set(copy);
}

/** Optimistically remove resolved attention IDs from local state before `bots.changed` refetches. */
export function pruneBotAttentionLocal(hostId: string, botId: string, ids: readonly string[]) {
  if (ids.length === 0) return;
  const id = normSrc(hostId);
  const host = st.byHost[id];
  if (!host?.list?.length) return;
  const drop = new Set(ids.map((x) => x.trim()).filter(Boolean));
  if (drop.size === 0) return;
  let changed = false;
  const nextList = host.list.map((b) => {
    if (b.config.id !== botId || !b.attention?.length) return b;
    const nextAttn = b.attention.filter((a) => !drop.has(a.id.trim()));
    if (nextAttn.length === b.attention.length) return b;
    changed = true;
    return { ...b, attention: nextAttn };
  });
  if (!changed) return;
  set({
    ...st.byHost,
    [id]: { ...host, list: nextList },
  });
}

export { mapHost, unmapHost } from './notes';

/** Run a Bot/Task/Interaction/Connector RPC directly against the target host's `yi-agentd`. */
export function botCall<T = unknown>(cmd: string, args: Record<string, unknown> = {}, src = 'local'): Promise<T> {
  return rpc<T>(normSrc(src), cmd, args);
}

const attentionAutoResolver = createBotAttentionAutoResolver({
  call: (cmd, args, src) => botCall(cmd, args, src),
  onResolved: (hostId, botId, resolvedIds) => pruneBotAttentionLocal(hostId, botId, resolvedIds),
});

/** Auto-resolve chat-backed attention items once viewed in the Bot's active chat session. */
export function autoResolveBotAttention(
  hostId: string,
  botId: string,
  ids: readonly string[],
  opts?: { force?: boolean },
): Promise<AutoResolveResult> {
  return attentionAutoResolver.resolve(normSrc(hostId), botId, ids, opts);
}

/**
 * Manually resolve one attention item (`{ id }`) or all attention for a Bot (`{ botId }`),
 * updating local state immediately and reconciling via `refreshBots` if the daemon already resolved
 * it elsewhere (`resolved === 0`, which suppresses `bots.changed`).
 */
export async function resolveBotAttentionManual(
  hostId: string,
  botId: string,
  args: { id?: string; botId?: string },
): Promise<void> {
  const src = normSrc(hostId);
  // Snapshot targeted IDs *before* awaiting RPC so a brand-new alert arriving concurrently is never falsely pruned.
  const ids = args.id
    ? [args.id]
    : (findBot(botId, src)?.attention ?? []).map((a) => a.id);
  const res = await botCall<{ ok?: boolean; resolved?: number }>('bots.resolve', args, src);
  if (ids.length > 0) {
    attentionAutoResolver.recordResolved(src, ids);
    pruneBotAttentionLocal(src, botId, ids);
  }
  if (res?.resolved === 0) {
    void refreshBots(src);
  }
}

export const BOTS_RECONNECT_EVENT = 'yi-bots-reconnect';

/** Reset attention retry cooldowns and notify mounted Bot views after a transport reconnect (e.g. `yi-web` WS). */
export function notifyBotsTransportReconnected() {
  attentionAutoResolver.resetAll();
  if (typeof window !== 'undefined') {
    window.dispatchEvent(new CustomEvent(BOTS_RECONNECT_EVENT));
  }
}

/** Active host id for Bots components (`BotView`, `ConnectorsView`, `BotEventsView`). */
export const BotSource = createContext('local');

export function useBotSource() {
  return normSrc(useContext(BotSource));
}

export function useBotCall() {
  const src = useBotSource();
  return useCallback(
    <T = unknown,>(cmd: string, args: Record<string, unknown> = {}) => botCall<T>(cmd, args, src),
    [src],
  );
}

export function useBotList(src = 'local'): BotEntry[] | null {
  const id = normSrc(src);
  return useBots((s) => s.byHost[id]?.list ?? null);
}

export function useBotGateway(src = 'local'): GatewayStatus | null {
  const id = normSrc(src);
  return useBots((s) => s.byHost[id]?.gateway ?? null);
}

function listOf(src = 'local'): BotEntry[] {
  return st.byHost[normSrc(src)]?.list ?? [];
}

export function findTask(taskId: string, src = 'local'): TaskRow | undefined {
  for (const b of listOf(src)) {
    const t = b.tasks.find((x) => x.id === taskId);
    if (t) return t;
  }
  return undefined;
}

export function findBot(botId: string, src = 'local'): BotEntry | undefined {
  return listOf(src).find((b) => b.config.id === botId);
}

export const ACTIVE_TASK: TaskState[] = ['queued', 'working', 'needsYou', 'reviewing'];

export const OPEN_CONNECT_APP_EVENT = 'yi-open-connect-app';
export const CONNECTORS_CHANGED_EVENT = 'yi-connectors-changed';
export const OPEN_BOT_MEMORY_EVENT = 'yi-open-bot-memory';
export const OPEN_BOT_SUGGESTIONS_EVENT = 'yi-open-bot-suggestions';
export const OPEN_ADOPT_SESSION_EVENT = 'yi-open-adopt-session';
export const OPEN_CREATE_BOT_EVENT = 'yi-open-create-bot';
export const OPEN_EDIT_BOT_AVATAR_EVENT = 'yi-open-edit-bot-avatar';
export const PREFILL_BOT_COMPOSER_EVENT = 'yi-prefill-bot-composer';

/** Open the lightweight Connect App modal for a specific Bot from any view. */
export function requestConnectApp(hostId: string, botId: string, groupId?: string) {
  window.dispatchEvent(
    new CustomEvent(OPEN_CONNECT_APP_EVENT, {
      detail: { hostId: normSrc(hostId), botId, groupId },
    }),
  );
}

/** Open the transparent Markdown Soul & Memory drawer for a Bot. */
export function requestBotMemoryDrawer(hostId: string, botId: string, tab?: 'soul' | 'memory' | 'history' | 'journal') {
  window.dispatchEvent(
    new CustomEvent(OPEN_BOT_MEMORY_EVENT, {
      detail: { hostId: normSrc(hostId), botId, tab },
    }),
  );
}

/** Open the Look Around / Up Next suggestions drawer for a Bot. */
export function requestBotSuggestionsDrawer(hostId: string, botId: string) {
  window.dispatchEvent(
    new CustomEvent(OPEN_BOT_SUGGESTIONS_EVENT, {
      detail: { hostId: normSrc(hostId), botId },
    }),
  );
}

/** Open the Hand-to-Bot in-place adoption dialog for a regular session. */
export function requestAdoptSession(hostId: string, sessionId: string) {
  window.dispatchEvent(
    new CustomEvent(OPEN_ADOPT_SESSION_EVENT, {
      detail: { hostId: normSrc(hostId), sessionId },
    }),
  );
}

/** Open the streamlined Create Bot dialog (name + built-in avatar picker). */
export function requestCreateBot(hostId?: string, tool?: AgentId) {
  window.dispatchEvent(
    new CustomEvent(OPEN_CREATE_BOT_EVENT, {
      detail: { hostId: hostId ? normSrc(hostId) : undefined, tool },
    }),
  );
}

/** Open the Bot avatar picker dialog to change an existing Bot's built-in avatar. */
export function requestEditBotAvatar(hostId: string, botId: string) {
  window.dispatchEvent(
    new CustomEvent(OPEN_EDIT_BOT_AVATAR_EVENT, {
      detail: { hostId: normSrc(hostId), botId },
    }),
  );
}

/** Update an existing Bot's built-in avatar via `bots.save` (zero session restart). */
export async function updateBotAvatar(hostId: string, botId: string, avatar: string): Promise<BotConfig> {
  const src = normSrc(hostId);
  const trimmed = avatar.trim();
  const full = await botCall<{ config: BotConfig }>('bots.get', { id: botId }, src);
  const saved = await botCall<{ config: BotConfig }>('bots.save', { config: { ...full.config, avatar: trimmed } }, src);
  const persistedAvatar = saved.config.avatar?.trim() || undefined;
  if (trimmed && persistedAvatar !== trimmed) {
    void refreshBots(src).catch(() => {});
    throw new Error(tBots('avatarRequiresDaemonUpgrade'));
  }
  // Update local Bot state from the authoritative server response immediately, then refresh in background.
  const host = st.byHost[src];
  if (host?.list?.length) {
    const nextList = host.list.map((b) =>
      b.config.id === botId ? { ...b, config: { ...b.config, avatar: persistedAvatar } } : b,
    );
    set({ ...st.byHost, [src]: { ...host, list: nextList } });
  }
  void refreshBots(src).catch(() => {});
  return saved.config;
}

const pendingComposerPrefills = new Map<string, string>();

/** Consume any pending composer prefill stored for a session (one-shot). */
export function consumeBotComposerPrefill(sessionId: string): string | null {
  const text = pendingComposerPrefills.get(sessionId);
  if (text === undefined) return null;
  pendingComposerPrefills.delete(sessionId);
  return text;
}

/** Prefill a Bot chat session's composer without sending automatically. */
export function prefillBotComposer(sessionId: string, text: string) {
  if (!sessionId || !text) return;
  pendingComposerPrefills.delete(sessionId);
  const detail = { sessionId, text, handled: false };
  window.dispatchEvent(new CustomEvent(PREFILL_BOT_COMPOSER_EVENT, { detail }));
  if (!detail.handled) {
    if (pendingComposerPrefills.size >= 32) {
      const oldest = pendingComposerPrefills.keys().next().value;
      if (oldest !== undefined) pendingComposerPrefills.delete(oldest);
    }
    pendingComposerPrefills.set(sessionId, text);
  }
}

/**
 * Parse a command string into an argv array, supporting single/double quotes and
 * Windows paths with spaces and backslashes (e.g. `"C:\Program Files\Python312\python.exe" main.py`).
 */
export function parseCommandArgv(raw: string): string[] {
  const argv: string[] = [];
  let cur = '';
  let quote: '"' | "'" | null = null;
  let hasToken = false;
  let i = 0;

  while (i < raw.length) {
    const ch = raw[i];
    if (quote === "'") {
      if (ch === "'") {
        quote = null;
      } else {
        cur += ch;
      }
      i += 1;
      continue;
    }

    if (quote === '"') {
      if (ch === '\\') {
        let bs = 0;
        while (i + bs < raw.length && raw[i + bs] === '\\') bs += 1;
        if (i + bs < raw.length && raw[i + bs] === '"') {
          cur += '\\'.repeat(Math.floor(bs / 2));
          if (bs % 2 === 1) {
            cur += '"';
          } else {
            quote = null;
          }
          i += bs + 1;
        } else {
          cur += '\\'.repeat(bs);
          i += bs;
        }
        continue;
      }
      if (ch === '"') {
        quote = null;
      } else {
        cur += ch;
      }
      i += 1;
      continue;
    }

    if (/\s/.test(ch)) {
      if (hasToken) {
        argv.push(cur);
        cur = '';
        hasToken = false;
      }
      i += 1;
      continue;
    }

    hasToken = true;
    if (ch === '"' || ch === "'") {
      quote = ch;
      i += 1;
      continue;
    }
    if (ch === '\\') {
      let bs = 0;
      while (i + bs < raw.length && raw[i + bs] === '\\') bs += 1;
      if (i + bs < raw.length && raw[i + bs] === '"') {
        cur += '\\'.repeat(Math.floor(bs / 2));
        if (bs % 2 === 1) {
          cur += '"';
        } else {
          quote = '"';
        }
        i += bs + 1;
      } else {
        cur += '\\'.repeat(bs);
        i += bs;
      }
      continue;
    }
    cur += ch;
    i += 1;
  }

  if (hasToken) argv.push(cur);
  return argv;
}

/** Format an argv array into a quote-safe command string that round-trips through `parseCommandArgv`. */
export function formatCommandArgv(argv: readonly string[]): string {
  return argv
    .map((arg) => {
      if (arg.length === 0) return '""';
      if (!/[\s"']/.test(arg)) return arg;
      let out = '"';
      let bs = 0;
      for (let i = 0; i < arg.length; i++) {
        const ch = arg[i];
        if (ch === '\\') {
          bs += 1;
        } else if (ch === '"') {
          out += '\\'.repeat(bs * 2 + 1) + '"';
          bs = 0;
        } else {
          if (bs > 0) {
            out += '\\'.repeat(bs);
            bs = 0;
          }
          out += ch;
        }
      }
      if (bs > 0) out += '\\'.repeat(bs * 2);
      out += '"';
      return out;
    })
    .join(' ');
}

/** Notify open Bot/Connector views on a host to reload `connectors.list`. */
export function notifyConnectorsChanged(hostId: string) {
  window.dispatchEvent(
    new CustomEvent(CONNECTORS_CHANGED_EVENT, {
      detail: { hostId: normSrc(hostId) },
    }),
  );
}

/** The owner typed into a task's active session: mark it manual until handed back. */
export function noteOwnerMessage(hostId: string, s: SessionInfo) {
  if (s.bot?.role !== 'task' || !s.bot.taskId) return;
  const task = findTask(s.bot.taskId, hostId);
  if (!task || task.sessionId !== s.id || task.manual || !ACTIVE_TASK.includes(task.state)) return;
  botCall('tasks.manual', { id: task.id }, hostId).catch(() => {});
}

/** Switch a Bot's brain tool (`target === 'bot'`) or default task tool (`target === 'task'`) and persist via `bots.save`. */
export async function switchBotTool(
  hostId: string,
  botId: string,
  tool: AgentId,
  target: 'bot' | 'task' = 'bot',
): Promise<{ config: BotConfig; session?: { host: string; sessionId: string } | null }> {
  const src = normSrc(hostId);
  const full = await botCall<{ config: BotConfig }>('bots.get', { id: botId }, src);
  const prev = full.config;
  const next: BotConfig =
    target === 'bot'
      ? {
          ...prev,
          bot: {
            ...prev.bot,
            tool,
            model: undefined,
            effort: undefined,
          },
        }
      : {
          ...prev,
          task: {
            ...prev.task,
            tool,
            model: undefined,
            effort: undefined,
          },
        };
  const saved = await botCall<{ config: BotConfig; session?: { host: string; sessionId: string } | null }>(
    'bots.save',
    { config: next },
    src,
  );
  await refreshBots(src).catch(() => {});
  return saved;
}
