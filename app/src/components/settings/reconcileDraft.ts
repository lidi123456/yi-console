import type { DaemonSettings } from '../../types';

export function sameJson(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * Reconcile a flat object level between the current draft, the pre-save baseline,
 * the optimistically expected value, and the actual committed (or rolled-back) value.
 * Preserves concurrent edits to unrelated fields or later edits to the same field.
 */
function reconcileObjectLevel<T extends Record<string, unknown>>(
  cur: T | undefined,
  prev: T | undefined,
  expected: T | undefined,
  actual: T | undefined,
  nestedKeys?: ReadonlySet<string>,
): T | undefined {
  const out: Record<string, unknown> = { ...(cur ?? {}) };
  const keys = new Set([
    ...Object.keys(prev ?? {}),
    ...Object.keys(expected ?? {}),
    ...Object.keys(actual ?? {}),
  ]);
  for (const k of keys) {
    const prevV = prev?.[k];
    const expV = expected?.[k];
    const actV = actual?.[k];
    if (sameJson(expV, prevV) && sameJson(actV, prevV)) continue;
    if (nestedKeys?.has(k)) {
      const nextNested = reconcileObjectLevel(
        out[k] as Record<string, unknown> | undefined,
        prevV as Record<string, unknown> | undefined,
        expV as Record<string, unknown> | undefined,
        actV as Record<string, unknown> | undefined,
      );
      if (nextNested === undefined) delete out[k];
      else out[k] = nextNested;
      continue;
    }
    if (sameJson(out[k], expV)) {
      if (actV === undefined) delete out[k];
      else out[k] = actV;
    }
  }
  if (actual === undefined && Object.keys(out).length === 0) return undefined;
  return out as T;
}

const NESTED_SECTIONS = new Set(['browser', 'statusLine', 'memory', 'consoleMcp']);
const CONSOLE_MCP_NESTED = new Set(['external']);

export function reconcileDraft(
  cur: DaemonSettings | null,
  prev: DaemonSettings,
  expected: DaemonSettings,
  actual: DaemonSettings,
): DaemonSettings {
  if (!cur) return actual;
  const out: Record<string, unknown> = { ...cur };
  const keys = new Set([
    ...Object.keys(prev),
    ...Object.keys(expected),
    ...Object.keys(actual),
  ]);
  for (const k of keys) {
    const prevV = (prev as unknown as Record<string, unknown>)[k];
    const expV = (expected as unknown as Record<string, unknown>)[k];
    const actV = (actual as unknown as Record<string, unknown>)[k];
    if (sameJson(expV, prevV) && sameJson(actV, prevV)) continue;
    if (NESTED_SECTIONS.has(k)) {
      const nextSec = reconcileObjectLevel(
        out[k] as Record<string, unknown> | undefined,
        prevV as Record<string, unknown> | undefined,
        expV as Record<string, unknown> | undefined,
        actV as Record<string, unknown> | undefined,
        k === 'consoleMcp' ? CONSOLE_MCP_NESTED : undefined,
      );
      if (nextSec === undefined) delete out[k];
      else out[k] = nextSec;
      continue;
    }
    if (sameJson(out[k], expV)) {
      if (actV === undefined) delete out[k];
      else out[k] = actV;
    }
  }
  return out as unknown as DaemonSettings;
}
