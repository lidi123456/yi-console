// Pure, zero-DOM 5A quota partitioning and bounded-concurrency queue scheduler.
// Contains zero concrete built-in AI agent names (OCP guarded).
import type { AgentId, ToolQuotasGroup } from './types.ts';

export const QUOTA_MAX_CONCURRENCY = 3;

export type ToolQuotaStatus = 'idle' | 'queued' | 'loading' | 'loaded' | 'error';

export interface ToolQuotaState {
  status: ToolQuotaStatus;
  group?: ToolQuotasGroup;
  error?: unknown;
  /** Strictly derived: status === 'queued' || status === 'loading'. */
  loading: boolean;
}

export interface QuotaProbeFlags {
  refresh: boolean;
  refreshInactive: boolean;
}

export function isQuotaBusy(state: ToolQuotaState | undefined): boolean {
  return state?.status === 'queued' || state?.status === 'loading';
}

/** Logical-OR merge so an overlapping refresh(true) never loses refreshInactive. */
export function mergeProbeFlags(
  prev: QuotaProbeFlags | undefined,
  next: QuotaProbeFlags,
): QuotaProbeFlags {
  if (!prev) return { refresh: next.refresh, refreshInactive: next.refreshInactive };
  return {
    refresh: prev.refresh || next.refresh,
    refreshInactive: prev.refreshInactive || next.refreshInactive,
  };
}

/**
 * 5A deterministic partition:
 * - When managed accounts exist (`configured.length > 0`): probe `[currentTool?, ...configured]` eagerly,
 *   fold remaining installed quota tools into `secondaryTools`.
 * - Zero-managed-account fallback (`configured.length === 0`, e.g. native CLI OAuth users):
 *   - `<= 3` quota tools: reveal & probe all without folding.
 *   - `> 3` quota tools: promote the first valid `[currentTool, preferredTool, allQuotaTools[0]]` into
 *     `primaryTools` so the primary pane is never empty while avoiding a probe storm.
 */
export function partitionQuotaTools(input: {
  allQuotaTools: readonly AgentId[];
  configuredIds: ReadonlySet<AgentId>;
  currentTool?: AgentId;
  preferredTool?: AgentId;
}): {
  primaryTools: AgentId[];
  secondaryTools: AgentId[];
} {
  const { allQuotaTools, configuredIds, currentTool, preferredTool } = input;
  if (allQuotaTools.length === 0) {
    return { primaryTools: [], secondaryTools: [] };
  }

  const allSet = new Set(allQuotaTools);
  const configured = allQuotaTools.filter((id) => configuredIds.has(id));

  if (configured.length > 0) {
    const primaryTools =
      currentTool && allSet.has(currentTool)
        ? [currentTool, ...configured.filter((id) => id !== currentTool)]
        : configured;
    const primarySet = new Set(primaryTools);
    const secondaryTools = allQuotaTools.filter((id) => !primarySet.has(id));
    return { primaryTools, secondaryTools };
  }

  if (allQuotaTools.length <= QUOTA_MAX_CONCURRENCY) {
    return { primaryTools: [...allQuotaTools], secondaryTools: [] };
  }

  const picked =
    (currentTool && allSet.has(currentTool) ? currentTool : undefined) ??
    (preferredTool && allSet.has(preferredTool) ? preferredTool : undefined) ??
    allQuotaTools[0];
  return {
    primaryTools: [picked],
    secondaryTools: allQuotaTools.filter((id) => id !== picked),
  };
}

export function computeRevealedQuotaTools(
  primaryTools: readonly AgentId[],
  secondaryTools: readonly AgentId[],
  othersExpanded: boolean,
): AgentId[] {
  return othersExpanded ? [...primaryTools, ...secondaryTools] : [...primaryTools];
}

/**
 * Enqueue a quota probe with logical-OR flag merging:
 * - If already in-flight, merges flags into `reloadWanted` so the post-flight follow-up preserves `refreshInactive`.
 * - Otherwise merges flags into FIFO `queue` (preserving insertion order).
 * Returns true if the tool transitioned into queued state (not already in-flight).
 */
export function enqueueQuotaProbe(
  queue: Map<AgentId, QuotaProbeFlags>,
  inFlight: ReadonlySet<AgentId>,
  reloadWanted: Map<AgentId, QuotaProbeFlags>,
  tool: AgentId,
  flags: QuotaProbeFlags,
): boolean {
  if (inFlight.has(tool)) {
    reloadWanted.set(tool, mergeProbeFlags(reloadWanted.get(tool), flags));
    return false;
  }
  queue.set(tool, mergeProbeFlags(queue.get(tool), flags));
  return true;
}

/** Drain up to `maxConcurrency - inFlight.size` tools from FIFO `queue` into `inFlight`. */
export function dequeueNextQuotaProbes(
  queue: Map<AgentId, QuotaProbeFlags>,
  inFlight: Set<AgentId>,
  maxConcurrency = QUOTA_MAX_CONCURRENCY,
): Array<{ tool: AgentId; flags: QuotaProbeFlags }> {
  const started: Array<{ tool: AgentId; flags: QuotaProbeFlags }> = [];
  while (inFlight.size < maxConcurrency && queue.size > 0) {
    const first = queue.entries().next();
    if (first.done) break;
    const [tool, flags] = first.value;
    queue.delete(tool);
    inFlight.add(tool);
    started.push({ tool, flags });
  }
  return started;
}

/** Mark an in-flight probe done; if a follow-up reload was requested during flight, re-queue with merged flags. */
export function completeQuotaProbe(
  queue: Map<AgentId, QuotaProbeFlags>,
  inFlight: Set<AgentId>,
  reloadWanted: Map<AgentId, QuotaProbeFlags>,
  tool: AgentId,
): boolean {
  inFlight.delete(tool);
  const nextFlags = reloadWanted.get(tool);
  if (!nextFlags) return false;
  reloadWanted.delete(tool);
  queue.set(tool, mergeProbeFlags(queue.get(tool), nextFlags));
  return true;
}

export interface QuotaHostGuard {
  mounted: boolean;
  currentHostId: string | undefined;
  settledHostId: string | undefined;
  currentEpoch: number;
}

/**
 * Only allow draining or enqueuing probes when mounted, a host is active, and no host switch
 * is still pending between render commit and the host-reset effect (`settledHostId === currentHostId`).
 */
export function canPumpQuotaHost(guard: QuotaHostGuard): boolean {
  return guard.mounted && Boolean(guard.currentHostId) && guard.settledHostId === guard.currentHostId;
}

/**
 * Only accept an async probe settlement when it still matches the mounted hook's active host,
 * settled host, and request epoch (closing the render -> microtask -> useEffect host-switch window).
 */
export function isQuotaProbeCurrent(
  guard: QuotaHostGuard,
  reqHostId: string,
  reqEpoch: number,
): boolean {
  return (
    guard.mounted &&
    guard.currentEpoch === reqEpoch &&
    guard.currentHostId === reqHostId &&
    guard.settledHostId === reqHostId
  );
}
