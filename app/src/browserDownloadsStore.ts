import { findNativeDownloadIndex } from './browserDownloadUtils';
import { getT } from './i18n';
import { toast } from './store';
import type { BrowserDownload } from './types';
import { NATIVE_WEB, nativeCancelDownload, onNativeDownloadEvent } from './components/NativeWeb';

export { isExecutableFileName } from './browserDownloadUtils';

const t = getT('browserSession');

type DownloadSubscriber = (
  list: BrowserDownload[],
  event?: { kind: 'start' | 'done'; ok?: boolean; autoOpen?: boolean },
) => void;

const nativeDownloadsMap = new Map<string, BrowserDownload[]>();
const nativeUnreadMap = new Map<string, number>();
const nativeDownloadSubscribers = new Map<string, DownloadSubscriber>();
const nativeDownloadTargets = new Map<string, { label: string; downloadId: string }>();

export function mergeDownloads(live: BrowserDownload[] | undefined, disk: BrowserDownload[]): BrowserDownload[] {
  const seenNames = new Set<string>();
  const out: BrowserDownload[] = [];
  for (const d of live ?? []) {
    if (d.state === 'completed' && !d.path) continue;
    out.push(d);
    if (d.name) seenNames.add(d.name.toLowerCase());
    if (d.path) {
      const base = d.path.split(/[\\/]/).pop();
      if (base) seenNames.add(base.toLowerCase());
    }
  }
  for (const d of disk) {
    const key = d.name.toLowerCase();
    if (seenNames.has(key)) continue;
    seenNames.add(key);
    out.push(d);
  }
  out.sort((a, b) => {
    const aActive = a.state === 'inProgress' ? 0 : 1;
    const bActive = b.state === 'inProgress' ? 0 : 1;
    if (aActive !== bActive) return aActive - bActive;
    return b.updatedAt - a.updatedAt;
  });
  return out;
}

if (NATIVE_WEB) {
  onNativeDownloadEvent((dk, e) => {
    if (e.kind === 'downloadStart') {
      const dlName = e.name || 'download';
      const now = Date.now();
      const prev = nativeDownloadsMap.get(dk) ?? [];
      const fallbackId = `${e.url || dlName}:${e.path || ''}`;
      const existing = e.downloadId
        ? prev.find((x) => x.id === e.downloadId)
        : prev.find((x) => x.state === 'inProgress' && x.id.startsWith(fallbackId));
      const id = e.downloadId || (existing ? existing.id : `${fallbackId}:${now}`);
      if (e.downloadId && e.label) {
        nativeDownloadTargets.set(id, { label: e.label, downloadId: e.downloadId });
      }
      const item: BrowserDownload = {
        id,
        name: dlName,
        url: e.url ?? '',
        state: 'inProgress',
        path: e.path ?? null,
        receivedBytes: e.receivedBytes ?? 0,
        totalBytes: e.totalBytes ?? 0,
        updatedAt: now,
      };
      const next = [item, ...prev.filter((x) => x.id !== item.id)].slice(0, 50);
      nativeDownloadsMap.set(dk, next);
      nativeDownloadSubscribers.get(dk)?.(next, { kind: 'start', autoOpen: true });
    } else if (e.kind === 'downloadProgress') {
      const prev = nativeDownloadsMap.get(dk) ?? [];
      const idx = findNativeDownloadIndex(prev, {
        downloadId: e.downloadId,
        path: e.path,
        url: e.url,
        inProgressOnly: true,
      });
      if (idx < 0) return;
      const cur = prev[idx];
      const next = [...prev];
      next[idx] = {
        ...cur,
        receivedBytes: e.receivedBytes ?? cur.receivedBytes,
        totalBytes: e.totalBytes ?? cur.totalBytes,
        updatedAt: Date.now(),
      };
      nativeDownloadsMap.set(dk, next);
      nativeDownloadSubscribers.get(dk)?.(next);
    } else if (e.kind === 'downloadDone') {
      const dlName = e.name || (e.path ? e.path.split(/[\\/]/).pop() || 'download' : 'download');
      const ok = e.ok !== false;
      const canceled = !ok && e.canceled === true;
      const size = e.size ?? e.receivedBytes ?? 0;
      const now = Date.now();
      const prev = nativeDownloadsMap.get(dk) ?? [];
      const idx = findNativeDownloadIndex(prev, {
        downloadId: e.downloadId,
        path: e.path,
        url: e.url,
        name: dlName,
        inProgressOnly: false,
      });
      if (e.downloadId) nativeDownloadTargets.delete(e.downloadId);
      const next = [...prev];
      if (idx >= 0) {
        nativeDownloadTargets.delete(next[idx].id);
        next[idx] = {
          ...next[idx],
          name: dlName,
          path: e.path ?? next[idx].path,
          state: ok ? 'completed' : canceled ? 'canceled' : 'failed',
          receivedBytes: e.receivedBytes ?? size,
          totalBytes: e.totalBytes ?? size,
          updatedAt: now,
        };
      } else {
        next.unshift({
          id: e.downloadId || `native:${now}:${dlName}`,
          name: dlName,
          url: e.url ?? '',
          state: ok ? 'completed' : canceled ? 'canceled' : 'failed',
          path: e.path ?? null,
          receivedBytes: e.receivedBytes ?? size,
          totalBytes: e.totalBytes ?? size,
          updatedAt: now,
        });
      }
      const trimmed = next.slice(0, 50);
      nativeDownloadsMap.set(dk, trimmed);
      const sub = nativeDownloadSubscribers.get(dk);
      if (sub) {
        if (canceled) toast(t('downloadCanceledToast', { name: dlName }));
        else if (!ok) toast(t('downloadFailedToast', { name: dlName }), 'error');
        sub(trimmed, { kind: 'done', ok, autoOpen: ok });
      } else {
        toast(
          ok
            ? t('downloadCompletedToast', { name: dlName })
            : canceled
              ? t('downloadCanceledToast', { name: dlName })
              : t('downloadFailedToast', { name: dlName }),
          ok || canceled ? 'info' : 'error',
        );
        if (ok) {
          nativeUnreadMap.set(dk, (nativeUnreadMap.get(dk) ?? 0) + 1);
        }
      }
    }
  });
}

export function getNativeDownloads(dk: string): BrowserDownload[] {
  return nativeDownloadsMap.get(dk) ?? [];
}

export function getNativeUnread(dk: string): number {
  return nativeUnreadMap.get(dk) ?? 0;
}

export function clearNativeUnread(dk: string): void {
  nativeUnreadMap.delete(dk);
}

export function subscribeNativeDownloads(dk: string, fn: DownloadSubscriber): () => void {
  nativeDownloadSubscribers.set(dk, fn);
  return () => {
    if (nativeDownloadSubscribers.get(dk) === fn) {
      nativeDownloadSubscribers.delete(dk);
    }
  };
}

export function removeNativeDownload(dk: string, id: string): BrowserDownload[] {
  nativeDownloadTargets.delete(id);
  const next = (nativeDownloadsMap.get(dk) ?? []).filter((x) => x.id !== id);
  nativeDownloadsMap.set(dk, next);
  return next;
}

export async function cancelNativeDownload(
  dk: string,
  id: string,
  fallbackLabel = '',
): Promise<BrowserDownload[]> {
  const target = nativeDownloadTargets.get(id);
  const label = target?.label ?? fallbackLabel;
  const downloadId = target?.downloadId ?? id;
  if (NATIVE_WEB && downloadId) {
    await nativeCancelDownload(label, downloadId);
  }
  return nativeDownloadsMap.get(dk) ?? [];
}

export function clearFinishedNativeDownloads(dk: string): BrowserDownload[] {
  const next = (nativeDownloadsMap.get(dk) ?? []).filter((x) => x.state === 'inProgress');
  nativeDownloadsMap.set(dk, next);
  return next;
}
