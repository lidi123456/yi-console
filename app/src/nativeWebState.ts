export interface NativeWebStateEvent {
  kind: string;
  url?: string;
  title?: string;
  zoom?: number;
  navSeq?: number;
  navDone?: boolean;
}

export interface NativeWebStateTracker {
  recordEvent(label: string, e: NativeWebStateEvent): boolean;
  markLoading(label: string, value: boolean): void;
  isLoading(label: string): boolean;
  lastUrl(label: string): string | undefined;
  lastTitle(label: string): string | undefined;
  lastZoom(label: string): number | undefined;
  setZoom(label: string, zoom: number): void;
  setRequestedSrc(label: string, src: string): void;
  lastRequestedSrc(label: string): string | undefined;
  beginNav(label: string, src: string, navSeq?: number): void;
  finishNav(label: string, src: string, navSeq: number | undefined, ok: boolean): void;
  pendingNavSeq(label: string): number;
  isPendingNavCommitted(label: string): boolean;
  lastSettledNavSeq(label: string): number;
  clearPendingNav(label: string): void;
  consumeNavSeq(label: string, navSeq?: number): void;
  lastConsumedNavSeq(label: string): number;
  effectiveNavSeq(label: string): number;
  shouldNavigateOnReuse(label: string, nextSrc: string, navSeq?: number): boolean;
  deleteLabel(label: string): void;
  clearAll(): void;
}

/** Tracks per-label loading state and last known URL/title/zoom across parked and mounted native webviews. */
export function createNativeWebStateTracker(): NativeWebStateTracker {
  const loading = new Map<string, boolean>();
  const urls = new Map<string, string>();
  const titles = new Map<string, string>();
  const zooms = new Map<string, number>();
  const requestedSrcs = new Map<string, string>();
  const inFlightSrcs = new Map<string, string>();
  const consumedNavSeqs = new Map<string, number>();
  const inFlightNavSeqs = new Map<string, number>();
  const pendingNavSeqs = new Map<string, number>();
  const pendingCommitted = new Map<string, boolean>();
  const settledNavSeqs = new Map<string, number>();
  return {
    recordEvent(label, e) {
      const isNavEvent =
        e.kind === 'loading' ||
        e.kind === 'loaded' ||
        e.kind === 'title' ||
        e.kind === 'blocked' ||
        e.kind === 'error';
      if (!isNavEvent) {
        if (e.kind === 'zoom' && typeof e.zoom === 'number' && Number.isFinite(e.zoom)) {
          zooms.set(label, e.zoom);
        }
        return true;
      }

      const pending = pendingNavSeqs.get(label) ?? 0;
      if (pending > 0) {
        if (typeof e.navSeq !== 'number' || e.navSeq < pending) {
          return false;
        }
        if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.url && /^https?:/i.test(e.url)) {
          urls.set(label, e.url);
          if (e.kind === 'loaded' || e.kind === 'title') {
            pendingCommitted.set(label, true);
          }
        }
        if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.title !== undefined) {
          titles.set(label, e.title);
          pendingCommitted.set(label, true);
        }
        if (e.kind === 'loading') {
          loading.set(label, true);
        }
        if (e.navDone || e.kind === 'loaded' || e.kind === 'blocked' || e.kind === 'error') {
          if (e.kind !== 'loading') {
            loading.set(label, false);
          }
          pendingNavSeqs.delete(label);
          pendingCommitted.delete(label);
          if (e.navSeq > (settledNavSeqs.get(label) ?? 0)) {
            settledNavSeqs.set(label, e.navSeq);
          }
        }
        return true;
      }

      if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.url && /^https?:/i.test(e.url)) {
        urls.set(label, e.url);
      }
      if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.title !== undefined) {
        titles.set(label, e.title);
      }
      if (e.kind === 'loading') {
        loading.set(label, true);
      } else if (e.kind === 'loaded' || e.kind === 'error' || e.kind === 'blocked') {
        loading.set(label, false);
      }
      if (
        typeof e.navSeq === 'number' &&
        e.navSeq > 0 &&
        (e.navDone || e.kind === 'loaded' || e.kind === 'blocked' || e.kind === 'error') &&
        e.navSeq > (settledNavSeqs.get(label) ?? 0)
      ) {
        settledNavSeqs.set(label, e.navSeq);
      }
      return true;
    },
    markLoading(label, value) {
      loading.set(label, value);
    },
    isLoading(label) {
      return loading.get(label) === true;
    },
    lastUrl(label) {
      return urls.get(label);
    },
    lastTitle(label) {
      return titles.get(label);
    },
    lastZoom(label) {
      return zooms.get(label);
    },
    setZoom(label, zoom) {
      if (Number.isFinite(zoom)) zooms.set(label, zoom);
    },
    setRequestedSrc(label, src) {
      if (src) requestedSrcs.set(label, src);
    },
    lastRequestedSrc(label) {
      return requestedSrcs.get(label);
    },
    beginNav(label, src, navSeq) {
      if (src) inFlightSrcs.set(label, src);
      if (typeof navSeq === 'number' && navSeq > (inFlightNavSeqs.get(label) ?? 0)) {
        inFlightNavSeqs.set(label, navSeq);
      }
      if (typeof navSeq === 'number' && navSeq > 0) {
        pendingNavSeqs.set(label, navSeq);
        pendingCommitted.set(label, false);
      }
    },
    finishNav(label, src, navSeq, ok) {
      if (inFlightSrcs.get(label) === src) inFlightSrcs.delete(label);
      if (typeof navSeq === 'number' && inFlightNavSeqs.get(label) === navSeq) {
        inFlightNavSeqs.delete(label);
      }
      if (ok) {
        if (src) requestedSrcs.set(label, src);
        if (typeof navSeq === 'number' && navSeq > (consumedNavSeqs.get(label) ?? 0)) {
          consumedNavSeqs.set(label, navSeq);
        }
      } else if (typeof navSeq === 'number' && pendingNavSeqs.get(label) === navSeq) {
        pendingNavSeqs.delete(label);
        pendingCommitted.delete(label);
      }
    },
    pendingNavSeq(label) {
      return pendingNavSeqs.get(label) ?? 0;
    },
    isPendingNavCommitted(label) {
      return pendingCommitted.get(label) === true;
    },
    lastSettledNavSeq(label) {
      return settledNavSeqs.get(label) ?? 0;
    },
    clearPendingNav(label) {
      pendingNavSeqs.delete(label);
      pendingCommitted.delete(label);
    },
    consumeNavSeq(label, navSeq) {
      if (typeof navSeq === 'number' && navSeq > (consumedNavSeqs.get(label) ?? 0)) {
        consumedNavSeqs.set(label, navSeq);
      }
    },
    lastConsumedNavSeq(label) {
      return consumedNavSeqs.get(label) ?? 0;
    },
    effectiveNavSeq(label) {
      return Math.max(consumedNavSeqs.get(label) ?? 0, inFlightNavSeqs.get(label) ?? 0);
    },
    shouldNavigateOnReuse(label, nextSrc, navSeq) {
      const clean = nextSrc.trim();
      if (!clean) return false;
      if (typeof navSeq === 'number' && navSeq > 0) {
        return navSeq > Math.max(consumedNavSeqs.get(label) ?? 0, inFlightNavSeqs.get(label) ?? 0);
      }
      return clean !== requestedSrcs.get(label) && clean !== inFlightSrcs.get(label) && clean !== urls.get(label);
    },
    deleteLabel(label) {
      loading.delete(label);
      urls.delete(label);
      titles.delete(label);
      zooms.delete(label);
      requestedSrcs.delete(label);
      inFlightSrcs.delete(label);
      consumedNavSeqs.delete(label);
      inFlightNavSeqs.delete(label);
      pendingNavSeqs.delete(label);
      pendingCommitted.delete(label);
      settledNavSeqs.delete(label);
    },
    clearAll() {
      loading.clear();
      urls.clear();
      titles.clear();
      zooms.clear();
      requestedSrcs.clear();
      inFlightSrcs.clear();
      consumedNavSeqs.clear();
      inFlightNavSeqs.clear();
      pendingNavSeqs.clear();
      pendingCommitted.clear();
      settledNavSeqs.clear();
    },
  };
}
