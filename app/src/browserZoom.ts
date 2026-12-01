export const CHROME_ZOOM_LEVELS = [
  0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3,
] as const;

export const MIN_ZOOM: number = CHROME_ZOOM_LEVELS[0];
export const MAX_ZOOM: number = CHROME_ZOOM_LEVELS[CHROME_ZOOM_LEVELS.length - 1];

function normalizeZoomBounds(minZoom: number = MIN_ZOOM, maxZoom: number = MAX_ZOOM): { min: number; max: number } {
  const rawMin = Number.isFinite(minZoom) ? Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, minZoom)) : MIN_ZOOM;
  const rawMax = Number.isFinite(maxZoom) ? Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, maxZoom)) : MAX_ZOOM;
  const min = Math.round(rawMin * 100) / 100;
  const max = Math.max(min, Math.round(rawMax * 100) / 100);
  return { min, max };
}

export function clampZoom(zoom: number, minZoom: number = MIN_ZOOM, maxZoom: number = MAX_ZOOM): number {
  const { min, max } = normalizeZoomBounds(minZoom, maxZoom);
  if (!Number.isFinite(zoom)) return clampZoom(1, min, max);
  const clamped = Math.min(max, Math.max(min, zoom));
  return Math.round(clamped * 100) / 100;
}

export function isDefaultZoom(zoom: number): boolean {
  return Math.abs(clampZoom(zoom) - 1) < 0.005;
}

export function formatZoomPct(zoom: number): string {
  return `${Math.round(clampZoom(zoom) * 100)}%`;
}

export function stepZoom(current: number, dir: 1 | -1, minZoom: number = MIN_ZOOM, maxZoom: number = MAX_ZOOM): number {
  const { min, max } = normalizeZoomBounds(minZoom, maxZoom);
  const z = clampZoom(current, min, max);
  if (dir > 0) {
    for (const level of CHROME_ZOOM_LEVELS) {
      if (level > z + 0.005) return Math.min(level, max);
    }
    return max;
  }
  for (let i = CHROME_ZOOM_LEVELS.length - 1; i >= 0; i--) {
    if (CHROME_ZOOM_LEVELS[i] < z - 0.005) return Math.max(CHROME_ZOOM_LEVELS[i], min);
  }
  return min;
}
