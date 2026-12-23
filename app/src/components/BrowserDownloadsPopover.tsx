import { useEffect, useRef, useState, type RefObject } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { isExecutableFileName } from '../browserDownloadUtils';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { isTauri, rpc } from '../transport';
import type { BrowserDownload } from '../types';
import { fmtBytes } from './BrowserProfileModal';
import { Icon } from './Icon';
import { nativeDownloadsDir, nativeOpenPath } from './NativeWeb';
import { askConfirm } from './Overlay';
import { useAnchoredPopover } from './useAnchoredPopover';

const t = getT('browserSession');

function fileExtInfo(name: string): { label: string; tone: string } {
  const m = /\.([a-z0-9]{1,8})$/i.exec(name.trim());
  const ext = (m?.[1] ?? '').toUpperCase();
  if (!ext) return { label: 'FILE', tone: 'neutral' };
  if (ext === 'PDF') return { label: 'PDF', tone: 'pdf' };
  if (['MP4', 'MOV', 'WEBM', 'MKV', 'AVI'].includes(ext)) return { label: ext.slice(0, 4), tone: 'video' };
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
  onInteract,
  onCancel,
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
  onInteract?: () => void;
  onCancel?: (item: BrowserDownload) => Promise<void>;
  onDelete: (item: BrowserDownload) => Promise<void>;
  onClear: () => Promise<void>;
}) {
  useLang();
  useBack(open, onClose);
  const popRef = useRef<HTMLDivElement>(null);
  const popStyle = useAnchoredPopover(open, anchorRef, popRef, { align: 'right', gap: 6 });
  const [busyId, setBusyId] = useState<string | null>(null);
  const [clearing, setClearing] = useState(false);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as HTMLElement | null;
      if (!target) return;
      if (popRef.current?.contains(target) || anchorRef.current?.contains(target)) return;
      // Do not dismiss while user interacts with confirm/context dialogs above this popover.
      if (target.closest('.modal-bg, .dlg-bg, .ctx-menu, .ctx-scrim')) return;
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

  const canOpenLocally = effectiveEngine === 'native' ? isTauri : isLocalHost;

  const openPath = (path: string, reveal: boolean) => {
    if (effectiveEngine === 'native' && isTauri) {
      nativeOpenPath(path, reveal).catch(errorToast);
      return;
    }
    rpc(hostId, 'fs.open', { path, reveal }).catch(errorToast);
  };

  const handleOpenFile = async (item: BrowserDownload) => {
    if (!item.path || item.state !== 'completed') return;
    const label = item.name || item.path;
    if (isExecutableFileName(label)) {
      const ok = await askConfirm({
        title: t('openExecutableConfirmTitle'),
        message: t('openExecutableConfirmMsg', { name: label }),
        okText: t('openDownloadedFile'),
        danger: true,
      });
      if (!ok) return;
    }
    openPath(item.path, false);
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

  const handleCancel = async (item: BrowserDownload) => {
    if (!onCancel) return;
    onInteract?.();
    setBusyId(item.id);
    try {
      await onCancel(item);
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyId(null);
    }
  };

  const handleDelete = async (item: BrowserDownload) => {
    onInteract?.();
    setBusyId(item.id);
    try {
      const removingLast = downloads.length <= 1;
      await onDelete(item);
      toast(t('downloadDeletedToast'));
      if (removingLast) onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyId(null);
    }
  };

  const handleClear = async () => {
    onInteract?.();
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
      if (!downloads.some((d) => d.state === 'inProgress')) {
        onClose();
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setClearing(false);
    }
  };

  const handleOpenFolder = async () => {
    let dir = effectiveEngine === 'cdp' ? downloadsDir : '';
    if (effectiveEngine === 'native') {
      try {
        if (isTauri) dir = await nativeDownloadsDir();
      } catch {
        // Fall back to parent folder of a completed item if command is unavailable
      }
      if (!dir) {
        const withPath = downloads.find((d) => d.state === 'completed' && d.path);
        if (withPath?.path) {
          dir = withPath.path.replace(/[\\/][^\\/]+$/, '');
        }
      }
    }
    if (!dir) return;
    if (effectiveEngine === 'cdp') {
      // Ensure the per-container downloads directory exists before opening on a fresh session.
      await rpc(hostId, 'fs.mkdir', { path: dir }).catch(() => {});
    }
    openPath(dir, false);
    onClose();
  };

  const statusText = (state: BrowserDownload['state']) => {
    if (state === 'inProgress') return t('downloadStatusInProgress');
    if (state === 'completed') return t('downloadStatusCompleted');
    if (state === 'canceled') return t('downloadStatusCanceled');
    return t('downloadStatusFailed');
  };

  const hasClearable = downloads.some((d) => d.state !== 'inProgress');
  const showOpenFolder = effectiveEngine === 'native' ? isTauri : (isLocalHost && Boolean(downloadsDir));

  return createPortal(
    <div
      ref={popRef}
      className="pop bs-dl-pop"
      role="dialog"
      aria-label={t('downloadsRecentTitle')}
      style={popStyle}
      onMouseEnter={onInteract}
      onFocusCapture={onInteract}
    >
      <div className="bs-dl-pop-head">
        <span className="bs-dl-pop-title">{t('downloadsRecentTitle')}</span>
        <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
          <Icon name="x" size={13} />
        </button>
      </div>

      <div className="bs-dl-pop-list">
        {loading && downloads.length === 0 ? (
          <div className="bs-dl-pop-empty">
            <span className="spinner" />
          </div>
        ) : downloads.length === 0 ? (
          <div className="bs-dl-pop-empty">
            <Icon name="download" size={20} />
            <div className="small muted pre-line">{t('noDownloadsYet')}</div>
          </div>
        ) : (
          downloads.map((item) => {
            const pct =
              item.totalBytes > 0 ? Math.min(100, Math.round((item.receivedBytes / item.totalBytes) * 100)) : 0;
            const sizeText =
              item.totalBytes > 0 || item.receivedBytes > 0
                ? fmtBytes(item.totalBytes || item.receivedBytes)
                : '';
            const subLabel =
              item.state === 'inProgress'
                ? item.totalBytes > 0
                  ? t('downloadingProgressKnown', {
                      received: fmtBytes(item.receivedBytes),
                      total: fmtBytes(item.totalBytes),
                      pct,
                    })
                  : t('downloadingProgressUnknown', { received: fmtBytes(item.receivedBytes) })
                : [sizeText, statusText(item.state)].filter(Boolean).join(' · ');
            const rowBusy = busyId === item.id;
            const ext = fileExtInfo(item.name || '');
            const canClickOpen = item.state === 'completed' && !!item.path && (canOpenLocally || effectiveEngine === 'cdp');
            return (
              <div key={item.id} className="bs-dl-pop-row">
                <button
                  type="button"
                  className="bs-dl-row-trigger"
                  disabled={!canClickOpen || rowBusy}
                  title={canClickOpen ? (canOpenLocally ? t('openDownloadedFile') : t('saveToLocal')) : item.name}
                  onClick={() => {
                    onInteract?.();
                    if (!item.path || item.state !== 'completed') return;
                    if (canOpenLocally) void handleOpenFile(item);
                    else void handleSave(item);
                  }}
                >
                  <div className={`bs-dl-ftype tone-${ext.tone}`} aria-hidden="true">
                    {ext.label}
                  </div>
                  <div className="bs-dl-pop-main">
                    <div className="bs-dl-name truncate">{item.name}</div>
                    <div className={`bs-dl-sub truncate ${item.state === 'failed' || item.state === 'canceled' ? 'err' : 'muted'}`}>
                      {subLabel}
                    </div>
                    {item.state === 'inProgress' && (
                      <div className={`bs-dl-bar ${item.totalBytes <= 0 ? 'indet' : ''}`}>
                        <div className="bs-dl-bar-fill" style={item.totalBytes > 0 ? { width: `${pct}%` } : undefined} />
                      </div>
                    )}
                  </div>
                </button>
                {item.state === 'inProgress' ? (
                  onCancel && (
                    <div className="bs-dl-row-acts always">
                      <button
                        type="button"
                        className="icon-btn"
                        title={t('cancelDownload')}
                        aria-label={t('cancelDownload')}
                        disabled={rowBusy}
                        onClick={() => void handleCancel(item)}
                      >
                        {rowBusy ? <span className="spinner mini" /> : <Icon name="x" size={13} />}
                      </button>
                    </div>
                  )
                ) : (
                  <div className="bs-dl-row-acts">
                    {effectiveEngine === 'cdp' && item.state === 'completed' && item.path && (
                      <button
                        type="button"
                        className="icon-btn"
                        title={t('saveToLocal')}
                        aria-label={t('saveToLocal')}
                        disabled={rowBusy}
                        onClick={() => {
                          onInteract?.();
                          void handleSave(item);
                        }}
                      >
                        {rowBusy ? <span className="spinner mini" /> : <Icon name="download" size={13} />}
                      </button>
                    )}
                    {canOpenLocally && item.state === 'completed' && item.path && (
                      <button
                        type="button"
                        className="icon-btn"
                        title={t('showInFolder')}
                        aria-label={t('showInFolder')}
                        onClick={() => {
                          onInteract?.();
                          openPath(item.path!, true);
                        }}
                      >
                        <Icon name="folder" size={13} />
                      </button>
                    )}
                    <button
                      type="button"
                      className="icon-btn"
                      title={t('deleteDownloadedFile')}
                      aria-label={t('deleteDownloadedFile')}
                      disabled={rowBusy}
                      onClick={() => void handleDelete(item)}
                    >
                      <Icon name="trash" size={13} />
                    </button>
                  </div>
                )}
              </div>
            );
          })
        )}
      </div>

      {(showOpenFolder || hasClearable) && (
        <div className="bs-dl-pop-foot">
          {showOpenFolder ? (
            <button
              type="button"
              className="bs-dl-foot-btn"
              onClick={() => void handleOpenFolder()}
            >
              <Icon name="folder" size={13} />
              <span>{t('openDownloadsFolderFull')}</span>
              <Icon name="external" size={11} />
            </button>
          ) : (
            <span />
          )}
          {hasClearable && (
            <button
              type="button"
              className="bs-dl-clear-btn"
              disabled={clearing}
              onClick={() => void handleClear()}
            >
              {t('clearShort')}
            </button>
          )}
        </div>
      )}
    </div>,
    document.body,
  );
}
