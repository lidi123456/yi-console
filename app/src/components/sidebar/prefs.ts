import { useEffect, useState } from 'react';
import {
  getState,
  hasLoadedSessions,
  hasLoadedSidebarOrder,
  updateSidebarOrder,
} from '../../store';
import { lsGet, lsSet } from '../../util';
import { buildRecentOrderSnapshot, isSidebarOrderEmpty } from '../../sidebarOrder';

/** Sidebar preferences (this device only): grouping layout, sort mode, and idle-session fold window */
export type SideLayout = 'project' | 'time';
export type SideSort = 'recent' | 'custom';
export type SidePrefs = { layout: SideLayout; sort: SideSort; staleDays: number };
export const STALE_OPTIONS = [1, 3, 7, 14, 30, 0];
const SIDE_EVENT = 'yi-console:side-prefs';

export function sidePrefs(): SidePrefs {
  const p = lsGet<Partial<SidePrefs>>('side-prefs', {});
  return {
    layout: p.layout === 'time' ? 'time' : 'project',
    sort: p.sort === 'custom' ? 'custom' : 'recent',
    staleDays: STALE_OPTIONS.includes(p.staleDays as number) ? (p.staleDays as number) : 3,
  };
}

export function setSidePrefs(patch: Partial<SidePrefs>) {
  lsSet('side-prefs', { ...sidePrefs(), ...patch });
  window.dispatchEvent(new Event(SIDE_EVENT));
}

/**
 * Switch sidebar sort mode (`recent` vs `custom`). When entering `custom` on a connected host whose
 * sessions and order have finished syncing and whose order has never been initialized (`rev === 0`
 * and empty), freeze its current recent-activity visual order as the initial snapshot so switching
 * never causes a sudden list jump. Explicit resets bump `rev >= 1`, so they are never overwritten.
 * When `targetHostId` is provided (from a host drawer menu), only that host is considered.
 */
export function setSideSort(sort: SideSort, targetHostId?: string) {
  if (sidePrefs().sort === sort) return;
  setSidePrefs({ sort });
  if (sort !== 'custom') return;
  const st = getState();
  for (const h of st.hosts) {
    if (h.status.status !== 'connected') continue;
    const hid = h.config.id;
    if (targetHostId && hid !== targetHostId) continue;
    if (!hasLoadedSidebarOrder(hid) || !hasLoadedSessions(hid)) continue;
    const curOrder = st.sidebarOrder[hid];
    if ((curOrder?.rev ?? 0) !== 0 || !isSidebarOrderEmpty(curOrder)) continue;
    const snap = buildRecentOrderSnapshot(st.sessions[hid] ?? []);
    if (!isSidebarOrderEmpty(snap)) {
      void updateSidebarOrder(hid, { scope: 'all', order: snap });
    }
  }
}

export function useSidePrefs() {
  const [v, setV] = useState(sidePrefs);
  useEffect(() => {
    const f = () => setV(sidePrefs());
    window.addEventListener(SIDE_EVENT, f);
    return () => window.removeEventListener(SIDE_EVENT, f);
  }, []);
  return v;
}

export function useSlowClock() {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 600_000);
    return () => clearInterval(t);
  }, []);
  return now;
}
