import { useEffect, useState, type RefObject } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { isTauri, rpc } from '../transport';
import type { BrowserDownload } from '../types';
import { fmtBytes } from './BrowserProfileModal';
import { Icon } from './Icon';
import { askConfirm } from './Overlay';

const t = getT('browserSession');

function safeHost(u?: string) {
  if (!u) return '';
  try {
    return new URL(u).hostname;
  } catch {
    return '';
  }
}

function fileExtInfo(name: string): { label: string; tone: string } {
  const m = /\.([a-z0-9]{1,8})$/i.exec(name.trim());
  const ext = (m?.[1] ?? '').toUpperCase();
  if (!ext) return { label: 'FILE', tone: 'neutral' };
  if (ext === 'PDF') return { label: 'PDF', tone: 'pdf' };
  if (['ZIP', 'RAR', '7Z', 'TAR', 'GZ', 'TGZ', 'XZ'].includes(ext)) return { label: ext.slice(0, 4), tone: 'archive' };
  if (['PNG', 'JPG', 'JPEG', 'WEBP', 'GIF', 'SVG', 'ICO'].includes(ext)) {
    return { label: ext === 'JPEG' ? 'JPG' : ext.slice(0, 4), tone: 'image' };
  }
  if (['CSV', 'XLS', 'XLSX', 'DOC', 'DOCX', 'PPT', 'PPTX', 'TXT', 'MD', 'JSON'].includes(ext)) {
    return { label: ext.slice(0, 4), tone: 'doc' };
  }
  if (['EXE', 'MSI', 'DMG', 'PKG', 'DEB', 'APK'].includes(ext)) return { label: ext.slice(0, 4), tone: 'app' };
  return { label: ext.slice(0, 4), tone: 'neutral' };
}

async function saveHostFileLocally(hostId: string, path: string, name: string) {
  const r = await rpc<{ base64: string }>(hostId, 'fs.read', { path, raw: true });
  if (isTauri) {
    const { invoke } = await import('@tauri-apps/api/core');
    try {
      if (await invoke<boolean>('save_file', { name, data: r.base64 })) {
        toast(t('downloadSavedLocally', { name }));
      }
      return;
    } catch {
      // Fall back to browser blob download when save dialog is unavailable
    }
  }
  const bin = atob(r.base64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  const blobUrl = URL.createObjectURL(new Blob([bytes], { type: 'application/octet-stream' }));
  const a = document.createElement('a');
  a.href = blobUrl;
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  window.setTimeout(() => URL.revokeObjectURL(blobUrl), 30_000);
}

export function BrowserDownloadsPopover({
  open,
  anchorRef,
  hostId,
  effectiveEngine,
  isLocalHost,
  downloads,
  downloadsDir,
  loading,
  onClose,
  onRefresh,
  onDelete,
  onClear,
}: {
  open: boolean;
  anchorRef: RefObject<HTMLElement | null>;
  hostId: string;
  effectiveEngine: 'native' | 'cdp';
  isLocalHost: boolean;
  downloads: BrowserDownload[];
  downloadsDir: string;
  loading: boolean;
  onClose: () => void;
  onRefresh: () => void;
  onDelete: (item: BrowserDownload) => Promise<void>;
  onClear: () => Promise<void>;
}) {
  useLang();
  useBack(open, onClose);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [clearing, setClearing] = useState(false);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as HTMLElement | null;
      if (!target) return;
      if (anchorRef.current?.contains(target)) return;
      // Do not dismiss while user interacts with confirm/context dialogs above this popover.
      if (target.closest('.modal-bg, .ctx-menu, .ctx-scrim')) return;
      onClose();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [open, anchorRef, onClose]);

  if (!open) return null;

  const openPath = (path: string, reveal: boolean) => {
    rpc(hostId, 'fs.open', { path, reveal }).catch(errorToast);
  };

  const handleSave = async (item: BrowserDownload) => {
    if (!item.path) return;
    setBusyId(item.id);
    try {
      await saveHostFileLocally(hostId, item.path, item.name || 'download');
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyId(null);
    }
  };

  const handleDelete = async (item: BrowserDownload) => {
    setBusyId(item.id);
    try {
      await onDelete(item);
      toast(t('downloadDeletedToast'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyId(null);
    }
  };

  const handleClear = async () => {
    const clearableCount = downloads.filter((d) => d.state !== 'inProgress').length;
    if (clearableCount === 0) return;
    if (effectiveEngine === 'cdp') {
      const ok = await askConfirm({
        title: t('clearDownloadsConfirmTitle'),
        message: t('clearDownloadsConfirmMsg', { count: clearableCount }),
        okText: t('confirmClear'),
        danger: true,
      });
      if (!ok) return;
    }
    setClearing(true);
    try {
      await onClear();
      toast(t('downloadClearedToast'));
    } catch (e) {
      errorToast(e);
    } finally {
      setClearing(false);
    }
  };

  const statusText = (state: BrowserDownload['state']) => {
    if (state === 'inProgress') return t('downloadStatusInProgress');
    if (state === 'completed') return t('downloadStatusCompleted');
    if (state === 'canceled') return t('downloadStatusCanceled');
    return t('downloadStatusFailed');
  };

  const statusClass = (state: BrowserDownload['state']) => {
    if (state === 'completed') return 'ok';
    if (state === 'inProgress') return 'active';
    return 'err';
  };

  const hasClearable = downloads.some((d) => d.state !== 'inProgress');

  return (
    <div className="pop bs-dl-pop" role="dialog" aria-label={t('downloadsRecentTitle')}>
      <div className="bs-dl-pop-head">
        <span className="bs-dl-pop-title">{t('downloadsRecentTitle')}</span>
        <div className="bs-dl-pop-head-acts">
          {effectiveEngine === 'cdp' && (
            <button
              type="button"
              className="icon-btn"
              title={t('refresh')}
              disabled={loading}
              onClick={onRefresh}
            >
              <Icon name="refresh" size={13} />
            </button>
          )}
          {hasClearable && (
            <button
              type="button"
              className="icon-btn"
              title={t('clearDownloadsList')}
              disabled={clearing}
              onClick={() => void handleClear()}
            >
              <Icon name="trash" size={13} />
            </button>
          )}
          <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
            <Icon name="x" size={13} />
          </button>
        </div>
      </div>

      <div className="bs-dl-pop-hint muted tiny truncate" title={effectiveEngine === 'cdp' ? downloadsDir : undefined}>
        {effectiveEngine === 'cdp'
          ? downloadsDir
            ? t('downloadsFolderHintCdp', { dir: downloadsDir })
            : t('downloadsShort')
          : t('downloadsFolderHintNative')}
      </div>

      <div className="bs-dl-pop-list">
        {loading && downloads.length === 0 ? (
          <div className="bs-dl-pop-empty">
            <span className="spinner" />
          </div>
        ) : downloads.length === 0 ? (
          <div className="bs-dl-pop-empty">
            <Icon name="download" size={22} />
            <div className="small muted pre-line">{t('noDownloadsYet')}</div>
          </div>
        ) : (
          downloads.map((item) => {
            const pct =
              item.totalBytes > 0 ? Math.min(100, Math.round((item.receivedBytes / item.totalBytes) * 100)) : 0;
            const host = safeHost(item.url);
            const sizeLabel =
              item.state === 'inProgress'
                ? item.totalBytes > 0
                  ? t('downloadingProgressKnown', {
                      received: fmtBytes(item.receivedBytes),
                      total: fmtBytes(item.totalBytes),
                      pct,
                    })
                  : t('downloadingProgressUnknown', { received: fmtBytes(item.receivedBytes) })
                : item.totalBytes > 0 || item.receivedBytes > 0
                  ? fmtBytes(item.totalBytes || item.receivedBytes)
                  : '';
            const rowBusy = busyId === item.id;
            const ext = fileExtInfo(item.name || '');
            return (
              <div key={item.id} className="bs-dl-pop-row">
                <div className={`bs-dl-ftype tone-${ext.tone}`} aria-hidden="true">
                  {ext.label}
                </div>
                <div className="bs-dl-pop-main">
                  <div className="bs-dl-top">
                    <span className="bs-dl-name truncate" title={item.name}>
                      {item.name}
                    </span>
                    <span className={`bs-flag bs-dl-state ${statusClass(item.state)}`}>{statusText(item.state)}</span>
                  </div>
                  {(host || sizeLabel) && (
                    <div className="bs-dl-meta muted tiny">
                      {host && (
                        <span className="bs-dl-meta-item truncate" title={item.url}>
                          {host}
                        </span>
                      )}
                      {sizeLabel && <span className="bs-dl-meta-item mono">{sizeLabel}</span>}
                    </div>
                  )}
                  {item.state === 'inProgress' && (
                    <div className={`bs-dl-bar ${item.totalBytes <= 0 ? 'indet' : ''}`}>
                      <div className="bs-dl-bar-fill" style={item.totalBytes > 0 ? { width: `${pct}%` } : undefined} />
                    </div>
                  )}
                  {item.state !== 'inProgress' && (
                    <div className="bs-dl-actions">
                      {effectiveEngine === 'cdp' && item.state === 'completed' && item.path && (
                        <button
                          type="button"
                          className="btn small"
                          title={t('saveToLocal')}
                          disabled={rowBusy}
                          onClick={() => void handleSave(item)}
                        >
                          {rowBusy ? <span className="spinner mini" /> : <Icon name="download" size={12} />}{' '}
                          {t('saveToLocal')}
                        </button>
                      )}
                      {isLocalHost && item.state === 'completed' && item.path && (
                        <>
                          <button
                            type="button"
                            className="btn small"
                            title={t('openDownloadedFile')}
                            onClick={() => openPath(item.path!, false)}
                          >
                            <Icon name="external" size={12} /> {t('openDownloadedFile')}
                          </button>
                          <button
                            type="button"
                            className="icon-btn"
                            title={t('showInFolder')}
                            onClick={() => openPath(item.path!, true)}
                          >
                            <Icon name="folder" size={13} />
                          </button>
                        </>
                      )}
                      <span className="grow" />
                      <button
                        type="button"
                        className="icon-btn"
                        title={t('deleteDownloadedFile')}
                        disabled={rowBusy}
                        onClick={() => void handleDelete(item)}
                      >
                        <Icon name="trash" size={13} />
                      </button>
                    </div>
                  )}
                </div>
              </div>
            );
          })
        )}
      </div>

      {effectiveEngine === 'cdp' && isLocalHost && downloadsDir && (
        <div className="bs-dl-pop-foot">
          <button
            type="button"
            className="bs-dl-foot-btn"
            onClick={() => {
              openPath(downloadsDir, false);
              onClose();
            }}
          >
            <Icon name="folder" size={13} />
            <span>{t('openDownloadsFolder')}</span>
            <Icon name="external" size={12} />
          </button>
        </div>
      )}
    </div>
  );
}
