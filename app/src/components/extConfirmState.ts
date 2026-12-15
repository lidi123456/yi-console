import type { PendingConsoleConfirm } from '../types';

export interface ExtConfirmItem {
  hostId: string;
  hostName: string;
  home?: string;
  c: PendingConsoleConfirm;
}

/**
 * Merge authoritative per-host `console.pendingConfirms` snapshots into prior state:
 * - Hosts present in `fetchedByHost` replace their previous entries (so expired/revoked cards disappear).
 * - Connected hosts missing from `fetchedByHost` (e.g. transient RPC failure) keep their prior entries
 *   rather than silently vanishing while retryable.
 * - Disconnected hosts are dropped.
 */
export function mergeExternalConfirms(
  prev: readonly ExtConfirmItem[],
  connectedHostIds: ReadonlySet<string>,
  fetchedByHost: ReadonlyMap<string, readonly ExtConfirmItem[]>,
): ExtConfirmItem[] {
  const next: ExtConfirmItem[] = [];
  for (const item of prev) {
    if (connectedHostIds.has(item.hostId) && !fetchedByHost.has(item.hostId)) {
      next.push(item);
    }
  }
  for (const items of fetchedByHost.values()) {
    next.push(...items);
  }
  next.sort((a, b) => a.c.createdAt - b.c.createdAt);
  return next;
}

/**
 * Execute an external confirmation resolution RPC:
 * - On success: removes the card locally via `onResolved`.
 * - On error: surfaces the error and triggers `onReload` to reconcile against authoritative daemon state
 *   instead of optimistically deleting a still-pending card.
 */
export async function resolveExternalConfirmFlow(params: {
  hostId: string;
  confirmId: string;
  approve: boolean;
  sendResolve: (hostId: string, confirmId: string, approve: boolean) => Promise<unknown>;
  onResolved: (hostId: string, confirmId: string) => void;
  onError: (err: unknown) => void;
  onReload: () => Promise<void>;
}): Promise<boolean> {
  try {
    await params.sendResolve(params.hostId, params.confirmId, params.approve);
    params.onResolved(params.hostId, params.confirmId);
    return true;
  } catch (err) {
    params.onError(err);
    await params.onReload();
    return false;
  }
}
