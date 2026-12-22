// Pure backdrop-dismissal, dirty-form, and input-validation guards for connector modals.
// Prevents drag-select overshoot (pointerdown inside modal, pointerup on backdrop),
// reverse drags (pointerdown on backdrop, pointerup inside modal), accidental clicks during
// in-flight credential checks/saves/QR sessions, and silent loss of typed credentials.

export interface BackdropCloseState {
  startedOnBackdrop: boolean;
  endedOnBackdrop: boolean;
  busy?: boolean;
  dirty?: boolean;
}

export interface BackdropPointerEventLike {
  isPrimary?: boolean;
  pointerType?: string;
  button?: number;
  target: unknown;
  currentTarget: unknown;
}

/** Return true only when a primary pointerdown starts directly on the backdrop element itself. */
export function isPrimaryBackdropPointerDown(ev: BackdropPointerEventLike): boolean {
  if (ev.isPrimary === false) return false;
  if (ev.pointerType === 'mouse' && typeof ev.button === 'number' && ev.button !== 0) return false;
  return ev.target === ev.currentTarget;
}

/** Return true only when a gesture both started and ended on the backdrop and the modal has no busy/unsaved work. */
export function shouldCloseModalOnBackdrop(state: BackdropCloseState): boolean {
  if (!state.startedOnBackdrop || !state.endedOnBackdrop) return false;
  if (state.busy || state.dirty) return false;
  return true;
}

function normalizeConfigValue(value: unknown): unknown {
  if (value === undefined || value === null) return '';
  return value;
}

function valuesEqual(a: unknown, b: unknown): boolean {
  const na = normalizeConfigValue(a);
  const nb = normalizeConfigValue(b);
  if (Object.is(na, nb)) return true;
  if (typeof na === 'object' && typeof nb === 'object' && na !== null && nb !== null) {
    try {
      return JSON.stringify(na) === JSON.stringify(nb);
    } catch {
      return false;
    }
  }
  return false;
}

/** Return true when `current` diverges from `defaults` on any config field. */
export function isConnectorConfigDirty(
  current: Record<string, unknown>,
  defaults: Record<string, unknown>,
): boolean {
  const keys = new Set([...Object.keys(defaults), ...Object.keys(current)]);
  for (const key of keys) {
    if (!valuesEqual(current[key], defaults[key])) {
      return true;
    }
  }
  return false;
}

/** Order-insensitive set equality check for bound Bot ID selections. */
export function areStringSetsEqual(a: readonly string[], b: readonly string[]): boolean {
  const sa = new Set(a);
  const sb = new Set(b);
  if (sa.size !== sb.size) return false;
  for (const item of sa) {
    if (!sb.has(item)) return false;
  }
  return true;
}

/** Return true when every key in `requiredKeys` has a non-empty value in `values`. */
export function areRequiredFieldsFilled(
  values: Record<string, unknown>,
  requiredKeys: Iterable<string>,
): boolean {
  for (const key of requiredKeys) {
    const v = values[key];
    if (v === undefined || v === null) return false;
    if (typeof v === 'string' && !v.trim()) return false;
  }
  return true;
}
