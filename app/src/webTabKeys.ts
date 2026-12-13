import type { BrowserEngine, BrowserProfileView } from './types.ts';

export const WEB_PREFIX = 'web:';
export const AI_PREFIX = 'aiweb:';

const META_WEB_TAB_RE = /^web:(?:@([A-Za-z0-9_-]{1,64})(\+cdp)?(?:~([A-Za-z0-9]{1,16}))?:|~([A-Za-z0-9]{1,16}):)(.*)$/;

export interface ParsedWebTab {
  isAi: boolean;
  /** Empty string = lightweight unprofiled mode */
  profileId: string;
  /** Explicit engine override stored on the tab key (currently `'cdp'` when toggled on Windows local host) */
  engine?: BrowserEngine;
  /** Short slot disambiguator when multiple tabs open the same profile + URL */
  instance: string;
  /** Target URL (or `file:<absPath>` for static HTML preview, or `''` for new-tab start page) */
  url: string;
  /** Absolute path on host when `url` starts with `file:` */
  file: string | null;
}

export function parseWebTab(tab: string): ParsedWebTab {
  if (tab.startsWith(AI_PREFIX)) {
    return { isAi: true, profileId: '', instance: '', url: '', file: null };
  }
  const m = META_WEB_TAB_RE.exec(tab);
  if (m) {
    const profileId = m[1] ?? '';
    const engine: BrowserEngine | undefined = m[2] === '+cdp' ? 'cdp' : undefined;
    const instance = m[3] ?? m[4] ?? '';
    const url = m[5] ?? '';
    const file = url.startsWith('file:') ? url.slice(5) : null;
    return { isAi: false, profileId, engine, instance, url, file };
  }
  const url = tab.startsWith(WEB_PREFIX) ? tab.slice(WEB_PREFIX.length) : '';
  const file = url.startsWith('file:') ? url.slice(5) : null;
  return { isAi: false, profileId: '', instance: '', url, file };
}

export function buildWebTabKey(opts: {
  url: string;
  profileId?: string | null;
  engine?: BrowserEngine;
  instance?: string;
}): string {
  const url = opts.url ?? '';
  if (url.startsWith('file:')) {
    return `${WEB_PREFIX}${url}`;
  }
  const pid = (opts.profileId ?? '').trim();
  const inst = (opts.instance ?? '').trim();
  if (!pid) {
    return inst ? `${WEB_PREFIX}~${inst}:${url}` : `${WEB_PREFIX}${url}`;
  }
  const eng = opts.engine === 'cdp' ? '+cdp' : '';
  const instPart = inst ? `~${inst}` : '';
  return `${WEB_PREFIX}@${pid}${eng}${instPart}:${url}`;
}

let nextTabInstSeq = 1;

/**
 * Build a web tab key guaranteed not to collide with `existingTabs` (excluding `replacingTab` when navigating/switching in place).
 */
export function buildUniqueWebTabKey(
  opts: {
    url: string;
    profileId?: string | null;
    engine?: BrowserEngine;
    instance?: string;
  },
  existingTabs: readonly string[],
  replacingTab?: string,
): string {
  const otherTabs = replacingTab ? existingTabs.filter((t) => t !== replacingTab) : existingTabs;
  const candidate = buildWebTabKey(opts);
  if (!otherTabs.includes(candidate)) return candidate;
  for (let i = 0; i < 32; i++) {
    const inst = `t${(nextTabInstSeq++).toString(36)}`;
    const alt = buildWebTabKey({ ...opts, instance: inst });
    if (!otherTabs.includes(alt)) return alt;
  }
  return buildWebTabKey({ ...opts, instance: `${Date.now().toString(36)}` });
}

export interface SavedWebProfileChoice {
  chosen: boolean;
  profileId: string;
}

export function resolveWebProfileChoice(
  saved: SavedWebProfileChoice | null | undefined,
  profiles: readonly Pick<BrowserProfileView, 'id' | 'isDefault'>[],
): string {
  if (saved?.chosen) {
    if (!saved.profileId) return '';
    if (profiles.length === 0 || profiles.some((p) => p.id === saved.profileId)) {
      return saved.profileId;
    }
  }
  return profiles.find((p) => p.isDefault)?.id ?? '';
}

/**
 * Resolve an incoming bare `web:<http-url>` request (e.g. clicked from TerminalView) to the session's selected or
 * host-default Browser Profile when it is not already open as an explicit unprofiled tab.
 */
export function resolveBareWebTabKey(
  tab: string,
  resolveProfileId: () => string,
  existingTabs: readonly string[] = [],
): string {
  if (!tab.startsWith(WEB_PREFIX) || tab.startsWith(AI_PREFIX) || existingTabs.includes(tab)) {
    return tab;
  }
  const pw = parseWebTab(tab);
  if (pw.isAi || pw.file || pw.profileId || pw.instance) {
    return tab;
  }
  const pid = (resolveProfileId() ?? '').trim();
  return pid ? buildWebTabKey({ url: pw.url, profileId: pid }) : tab;
}

export interface PanelCdpViewEntry {
  hostId: string;
  viewSid: string;
  currentTabKey: string;
  profileId: string;
  lastNavKey: string;
  lastNavSeq: number;
  lastUrl: string;
}

export type PanelCdpNavState = Pick<PanelCdpViewEntry, 'profileId' | 'lastNavKey' | 'lastNavSeq' | 'lastUrl'>;

/**
 * Decide whether `CdpViewportPane` can skip sending an explicit `action: "open"` navigation because the underlying
 * `fpweb-*` Chrome scope has already navigated to `url` at or after `navSeq` (preserving forward history on Back /
 * in-page navigation even when returning to a URL previously submitted via the address bar).
 */
export function shouldSkipPanelCdpOpen(opts: {
  saved: PanelCdpNavState | undefined;
  profileId: string;
  navKey: string;
  navSeq: number;
  url: string;
  retryN: number;
  lastReportedUrl?: string;
  running?: boolean;
}): boolean {
  if (opts.retryN !== 0 || !opts.profileId) return false;
  const { saved } = opts;
  const highWaterSeq = saved?.profileId === opts.profileId ? saved.lastNavSeq : -1;
  if (
    saved?.profileId === opts.profileId &&
    (saved.lastNavKey === opts.navKey || (opts.navSeq <= saved.lastNavSeq && saved.lastUrl === opts.url))
  ) {
    return true;
  }
  return opts.navSeq <= highWaterSeq && opts.lastReportedUrl === opts.url && !!opts.running;
}

export function createPanelCdpViewRegistry(opts?: {
  makeSid?: () => string;
  onStop?: (hostId: string, viewSid: string) => void;
}) {
  const entries = new Map<string, PanelCdpViewEntry>();
  const makeSid =
    opts?.makeSid ??
    (() => {
      const rand = Math.random().toString(36).slice(2, 10) + Date.now().toString(36).slice(-4);
      return `fpweb-${rand.replace(/[^a-z0-9]/gi, '')}`;
    });
  const onStop = opts?.onStop;

  return {
    acquire(hostId: string, viewIdent: string, currentTabKey: string): string {
      const mapKey = `${hostId}|${viewIdent}`;
      const existing = entries.get(mapKey);
      if (existing) {
        existing.currentTabKey = currentTabKey;
        return existing.viewSid;
      }
      for (const [oldKey, entry] of entries.entries()) {
        if (entry.hostId === hostId && entry.currentTabKey === currentTabKey) {
          entries.delete(oldKey);
          entries.set(mapKey, entry);
          return entry.viewSid;
        }
      }
      const viewSid = makeSid();
      entries.set(mapKey, {
        hostId,
        viewSid,
        currentTabKey,
        profileId: '',
        lastNavKey: '',
        lastNavSeq: -1,
        lastUrl: '',
      });
      return viewSid;
    },

    updateTabKey(hostId: string, viewIdent: string, nextTabKey: string): void {
      const existing = entries.get(`${hostId}|${viewIdent}`);
      if (existing) {
        existing.currentTabKey = nextTabKey;
        return;
      }
      for (const entry of entries.values()) {
        if (entry.hostId === hostId && entry.currentTabKey === viewIdent) {
          entry.currentTabKey = nextTabKey;
          return;
        }
      }
    },

    getNavState(hostId: string, viewSid: string): PanelCdpNavState | undefined {
      for (const entry of entries.values()) {
        if (entry.hostId === hostId && entry.viewSid === viewSid) {
          return {
            profileId: entry.profileId,
            lastNavKey: entry.lastNavKey,
            lastNavSeq: entry.lastNavSeq,
            lastUrl: entry.lastUrl,
          };
        }
      }
      return undefined;
    },

    recordNavState(hostId: string, viewSid: string, patch: Partial<PanelCdpNavState>): void {
      for (const entry of entries.values()) {
        if (entry.hostId === hostId && entry.viewSid === viewSid) {
          if (patch.profileId !== undefined) entry.profileId = patch.profileId;
          if (patch.lastNavKey !== undefined) entry.lastNavKey = patch.lastNavKey;
          if (patch.lastNavSeq !== undefined) entry.lastNavSeq = patch.lastNavSeq;
          if (patch.lastUrl !== undefined) entry.lastUrl = patch.lastUrl;
          return;
        }
      }
    },

    releaseByIdent(hostId: string, viewIdent: string): void {
      const mapKey = `${hostId}|${viewIdent}`;
      const direct = entries.get(mapKey);
      if (direct) {
        entries.delete(mapKey);
        onStop?.(hostId, direct.viewSid);
        return;
      }
      for (const [k, entry] of [...entries.entries()]) {
        if (entry.hostId === hostId && entry.currentTabKey === viewIdent) {
          entries.delete(k);
          onStop?.(hostId, entry.viewSid);
          return;
        }
      }
    },

    cleanupClosedTab(hostId: string, closedTabKey: string): void {
      for (const [k, entry] of [...entries.entries()]) {
        if (entry.hostId === hostId && (entry.currentTabKey === closedTabKey || k === `${hostId}|${closedTabKey}`)) {
          entries.delete(k);
          onStop?.(hostId, entry.viewSid);
        }
      }
    },

    size(): number {
      return entries.size;
    },
  };
}
