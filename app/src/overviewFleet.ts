// Pure helpers for the Overview Command Center (Triage Deck & Live Running Monitor).
import type { PermissionOption } from './types.ts';

export type ActivityKind = 'plan' | 'web' | 'command' | 'edit' | 'read' | 'search' | 'agent' | 'other';

/** Classify a reported tool call into a short activity verb for the running monitor. */
export function actKind(name: string): ActivityKind {
  const n = name.toLowerCase();
  if (n.includes('todo')) return 'plan';
  if (/web|fetch|http|browser|url/.test(n)) return 'web';
  if (/bash|shell|exec|command|terminal/.test(n)) return 'command';
  if (/edit|write|patch|notebook|delete|move|create/.test(n)) return 'edit';
  if (/read|view|cat/.test(n)) return 'read';
  if (/grep|glob|search|find|list|ls/.test(n)) return 'search';
  if (/task|agent/.test(n)) return 'agent';
  return 'other';
}

export function permOptionOrder(kind: string): number {
  if (kind === 'reject_always') return 0;
  if (kind === 'reject_once') return 1;
  if (kind.startsWith('reject')) return 2;
  if (kind === 'allow_once') return 5;
  if (kind.startsWith('allow')) return 4;
  return 3;
}

/** Pick up to 4 compact permission actions for a triage card, placing reject on the left and primary allow on the right. */
export function pickCardPermissionOptions(options?: readonly PermissionOption[]): PermissionOption[] {
  if (!options?.length) return [];
  const seen = new Set<string>();
  const deduped: PermissionOption[] = [];
  for (const o of options) {
    if (!o.id || !o.id.trim() || seen.has(o.id)) continue;
    seen.add(o.id);
    deduped.push(o);
  }
  if (deduped.length <= 4) {
    return [...deduped].sort((a, b) => permOptionOrder(a.kind) - permOptionOrder(b.kind));
  }
  const picked: PermissionOption[] = [];
  const add = (opt?: PermissionOption) => {
    if (opt && !picked.some((x) => x.id === opt.id)) picked.push(opt);
  };
  add(deduped.find((o) => o.kind === 'reject_once') ?? deduped.find((o) => o.kind.startsWith('reject')));
  add(deduped.find((o) => o.kind === 'allow_always'));
  add(deduped.find((o) => o.kind === 'allow_once') ?? deduped.find((o) => o.kind.startsWith('allow')));
  for (const o of deduped) {
    if (picked.length >= 4) break;
    add(o);
  }
  return picked.sort((a, b) => permOptionOrder(a.kind) - permOptionOrder(b.kind));
}

export function resolvePrimaryAllowId(options: readonly PermissionOption[]): string | undefined {
  return options.find((o) => o.kind === 'allow_once')?.id ?? options.find((o) => o.kind.startsWith('allow'))?.id;
}

export function permButtonClass(o: PermissionOption, primaryAllowId?: string): string {
  if (o.id === primaryAllowId) return 'btn small ov-allow-btn';
  if (o.kind.startsWith('reject')) return 'btn small danger-ghost';
  return 'btn small';
}

/** Derive the action-identity scope key for a triage card so busy state isolates sequential permissions and states. */
export function triageActionKey(params: {
  pendingRequestId?: string | null;
  hasPendingWait: boolean;
  restartInterrupted?: boolean;
  hasPausedAutoResume: boolean;
}): string {
  if (params.pendingRequestId) return `perm:${params.pendingRequestId}`;
  if (params.hasPendingWait) return 'perm:none';
  if (params.restartInterrupted) return 'interrupted';
  if (params.hasPausedAutoResume) return 'paused';
  return 'other';
}

export interface ScopedBusyEntry {
  key: string;
  seq: number;
}

/** Begin a scoped in-flight action; returns null if the same `key` is already in flight. */
export function beginScopedAction(
  current: ScopedBusyEntry | null,
  key: string,
  nextSeq: number,
): ScopedBusyEntry | null {
  if (current?.key === key) return null;
  return { key, seq: nextSeq };
}

/** Finish a scoped action; ignores stale completions whose `seq` no longer matches the active entry. */
export function finishScopedAction(
  current: ScopedBusyEntry | null,
  seq: number,
): ScopedBusyEntry | null {
  return current?.seq === seq ? null : current;
}
