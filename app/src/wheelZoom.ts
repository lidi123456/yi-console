/** Smooth damped wheel and trackpad pinch-to-zoom helpers for macOS and Windows. */

export interface WheelDeltaLike {
  deltaY: number;
  deltaMode?: number;
  ctrlKey?: boolean;
  metaKey?: boolean;
}

/** Normalize DOM wheel `deltaY` into approximate CSS pixels across pixel / line / page delta modes. */
export function wheelDeltaPx(e: Pick<WheelDeltaLike, 'deltaY' | 'deltaMode'>): number {
  const mode = e.deltaMode ?? 0;
  const scale = mode === 1 ? 40 : mode === 2 ? 600 : 1;
  return e.deltaY * scale;
}

/**
 * Compute a smooth multiplicative zoom factor for a single wheel / trackpad-pinch event:
 * - Discrete Windows mouse-wheel notches (`deltaY ≈ ±100`) scale by ~1.15x (matching classic feel).
 * - High-frequency macOS trackpad inertia / pinch events (`deltaY ≈ 1..8`) scale proportionally
 *   instead of jumping by a fixed 1.15x per frame.
 */
export function wheelZoomMultiplier(
  e: WheelDeltaLike,
  opts?: { sensitivity?: number; pinchSensitivity?: number; maxFactor?: number },
): number {
  const dy = wheelDeltaPx(e);
  if (!Number.isFinite(dy) || dy === 0) return 1;
  const maxFactor = opts?.maxFactor ?? 1.35;
  const sens = e.ctrlKey ? (opts?.pinchSensitivity ?? 0.01) : (opts?.sensitivity ?? 0.0014);
  const raw = Math.exp(-dy * sens);
  return Math.max(1 / maxFactor, Math.min(maxFactor, raw));
}

/**
 * Accumulator for stepped zoom levels (e.g. Chrome's discrete zoom ladder in BrowserSessionView).
 * Prevents macOS trackpad pinch events from skipping straight to 25% / 300% on a single gesture,
 * while letting each discrete mouse-wheel notch step cleanly by 1 level.
 */
export interface SteppedWheelAccumulator {
  push: (e: WheelDeltaLike, now?: number) => -1 | 0 | 1;
  reset: () => void;
}

export function createSteppedWheelAccumulator(threshold = 55, resetMs = 260): SteppedWheelAccumulator {
  let acc = 0;
  let lastTs = 0;
  return {
    push(e: WheelDeltaLike, now = Date.now()): -1 | 0 | 1 {
      const raw = wheelDeltaPx(e);
      if (!Number.isFinite(raw) || raw === 0) return 0;
      if (lastTs && now - lastTs > resetMs) acc = 0;
      lastTs = now;
      // Trackpad pinch emits smaller pixel deltas (~2-10px); boost slightly while still requiring accumulation
      const dy = e.ctrlKey && Math.abs(raw) < 25 ? raw * 2.5 : raw;
      // Reverse direction resets opposing residual momentum immediately
      if ((acc > 0 && dy < 0) || (acc < 0 && dy > 0)) acc = 0;
      acc += dy;
      if (Math.abs(acc) < threshold) return 0;
      const dir: -1 | 1 = acc < 0 ? 1 : -1;
      acc = 0;
      return dir;
    },
    reset() {
      acc = 0;
      lastTs = 0;
    },
  };
}
