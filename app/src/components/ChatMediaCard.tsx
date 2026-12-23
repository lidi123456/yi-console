import { useEffect, useRef, useState } from 'react';
import { filePath, type ImgCtx } from '../chatImages';
import { writeClipboard } from '../clipboard';
import {
  allowRemoteMedia,
  allowWebMedia,
  isRemoteMediaAllowed,
  isWebMediaAllowed,
  registerActiveMedia,
} from '../embedRuntime';
import { isMobilePlatform } from '../dropFiles';
import { getT, trErr, useLang } from '../i18n';
import { isHttpPreviewBase } from '../previewSupport';
import {
  getPreviewTransportGen,
  onPreviewTransportOpen,
  previewFileUrl,
  supportsStreamingFilePreview,
} from '../previewUrls';
import { toast } from '../store';
import { isTauri, rpc } from '../transport';
import { basename, fmtSize, saveBytesFile } from '../util';
import { EmbedFrame } from './EmbedFrame';
import { Icon } from './Icon';
import { askConfirm, openMenu } from './Overlay';
import { openUrl } from './PortsView';
import { openFileInPanel } from './SessionActions';

const t = getT('embeds');

function normWinPath(p: string): string {
  return /^[a-zA-Z]:[\\/]/.test(p) ? p.replace(/\//g, '\\') : p;
}

function hostOf(url: string): string {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

export function ChatMediaCard({
  kind,
  sourceKind,
  src,
  title,
  ctx = null,
  compact = false,
  standalone = false,
  disableFullscreen = false,
  initialUrl,
  initialSize,
}: {
  kind: 'video' | 'audio';
  sourceKind: 'file' | 'web';
  src: string;
  title?: string;
  ctx?: ImgCtx | null;
  compact?: boolean;
  standalone?: boolean;
  disableFullscreen?: boolean;
  initialUrl?: string;
  initialSize?: number;
}) {
  useLang();
  const absPath = sourceKind === 'file' ? filePath(src, ctx?.cwd) : src;
  const label = title || basename(absPath.split(/[?#]/)[0]) || absPath;
  const isLocalFile = sourceKind === 'file' && !!ctx?.local;
  const isRemoteFile = sourceKind === 'file' && !!ctx && !ctx.local;

  const [tGen, setTGen] = useState(getPreviewTransportGen);
  const initialTGenRef = useRef(tGen);
  const [retryNonce, setRetryNonce] = useState(0);
  useEffect(() => onPreviewTransportOpen(() => setTGen(getPreviewTransportGen())), []);

  const [allowed, setAllowed] = useState<boolean>(() => {
    if (standalone || initialUrl) return true;
    if (sourceKind === 'web') return isWebMediaAllowed(src);
    if (isLocalFile) return true;
    if (isRemoteFile && ctx) return isRemoteMediaAllowed(ctx.hostId, absPath);
    return false;
  });

  const [mediaUrl, setMediaUrl] = useState<string | null>(() => {
    if (initialUrl) return initialUrl;
    if (sourceKind === 'web' && isWebMediaAllowed(src)) return src;
    return null;
  });
  const [blobFallbackUrl, setBlobFallbackUrl] = useState<string | null>(null);
  const [size, setSize] = useState<number | undefined>(initialSize);
  const [rangeSupported, setRangeSupported] = useState<boolean | undefined>(undefined);
  const [dims, setDims] = useState<string>('');
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [codecError, setCodecError] = useState(false);
  const retryCountRef = useRef(0);
  const mediaRef = useRef<HTMLVideoElement | HTMLAudioElement | null>(null);

  // Sync initialUrl changes when reused inside FilePanel tabs
  useEffect(() => {
    if (initialUrl) {
      initialTGenRef.current = getPreviewTransportGen();
      setRetryNonce(0);
      setMediaUrl(initialUrl);
      setBlobFallbackUrl(null);
      setAllowed(true);
      setError(null);
      setCodecError(false);
    }
  }, [initialUrl]);

  useEffect(() => {
    if (initialSize !== undefined) setSize(initialSize);
  }, [initialSize]);

  // Clean up any Blob URL created by the macOS/iOS custom-scheme fallback
  useEffect(() => {
    return () => {
      if (blobFallbackUrl) URL.revokeObjectURL(blobFallbackUrl);
    };
  }, [blobFallbackUrl]);

  // Register active media element for global playback mutual exclusion (never auto-paused on scroll)
  useEffect(() => {
    const el = mediaRef.current;
    if (!el) return;
    return registerActiveMedia(el);
  }, [mediaUrl, blobFallbackUrl, kind]);

  // Fetch / re-issue preview.file URL for host files once allowed (including manual Retry and reconnect in standalone mode)
  useEffect(() => {
    if (!allowed || sourceKind !== 'file' || !ctx) return;
    const isFreshInitial = !!initialUrl && retryNonce === 0 && tGen === initialTGenRef.current;
    if (isFreshInitial) return;
    let alive = true;
    setLoading(true);
    setError(null);
    setCodecError(false);
    retryCountRef.current = 0;
    const needsBust = retryNonce > 0 || tGen !== initialTGenRef.current;
    previewFileUrl(ctx.hostId, absPath, kind, needsBust ? { cacheBust: Date.now() } : undefined)
      .then((r) => {
        if (!alive) return;
        setMediaUrl(r.url);
        if (typeof r.size === 'number') setSize(r.size);
        setRangeSupported(r.rangeSupported);
        setLoading(false);
      })
      .catch((e) => {
        if (!alive) return;
        setLoading(false);
        setError(trErr(e).replace(/^Error:\s*/, ''));
      });
    return () => {
      alive = false;
    };
  }, [allowed, sourceKind, ctx?.hostId, absPath, kind, tGen, initialUrl, retryNonce]);

  const requestRemoteLoad = async () => {
    if (!ctx) return;
    setLoading(true);
    setError(null);
    setCodecError(false);
    try {
      const r = await previewFileUrl(ctx.hostId, absPath, kind);
      // For legacy remote daemons that lack Range streaming, confirm before downloading > 10 MB in full
      if (r.rangeSupported === false && typeof r.size === 'number' && r.size > 10 * 1024 * 1024) {
        setLoading(false);
        const ok = await askConfirm({
          title: kind === 'video' ? t('loadRemoteVideo') : t('loadRemoteAudio'),
          message: t('loadRemoteLegacyConfirm', {
            hostName: ctx.hostName,
            name: label,
            size: fmtSize(r.size),
          }),
          okText: t('load'),
        });
        if (!ok) return;
      }
      allowRemoteMedia(ctx.hostId, absPath);
      setSize(r.size);
      setRangeSupported(r.rangeSupported);
      setMediaUrl(r.url);
      setAllowed(true);
      setLoading(false);
    } catch (e) {
      setLoading(false);
      setError(trErr(e).replace(/^Error:\s*/, ''));
    }
  };

  const requestWebLoad = () => {
    allowWebMedia(src);
    setMediaUrl(src);
    setAllowed(true);
    setError(null);
    setCodecError(false);
  };

  const handleMediaError = async () => {
    // 1) Self-heal once on file replacement (`(dev, ino)` changed -> 404) or expired preview token
    if (sourceKind === 'file' && ctx && retryCountRef.current === 0) {
      retryCountRef.current = 1;
      try {
        const r = await previewFileUrl(ctx.hostId, absPath, kind, { cacheBust: Date.now() });
        setMediaUrl(r.url);
        if (typeof r.size === 'number') setSize(r.size);
        setRangeSupported(r.rangeSupported);
        return;
      } catch (e) {
        setError(trErr(e).replace(/^Error:\s*/, ''));
        return;
      }
    }
    // 2) On non-HTTP custom-scheme preview bases (e.g. `ahfs://` on macOS/iOS/Linux), try a Blob URL fallback for <= 50 MB files
    if (
      sourceKind === 'file' &&
      ctx &&
      mediaUrl &&
      retryCountRef.current === 1 &&
      !blobFallbackUrl &&
      (size == null || size <= 50 * 1024 * 1024)
    ) {
      retryCountRef.current = 2;
      const isHttp = isHttpPreviewBase(mediaUrl) || (await supportsStreamingFilePreview());
      if (!isHttp) {
        try {
          const resp = await fetch(mediaUrl);
          if (resp.ok) {
            const blob = await resp.blob();
            const next = URL.createObjectURL(blob);
            setBlobFallbackUrl(next);
            return;
          }
        } catch {
          /* fall through to codec error */
        }
      }
    }
    setCodecError(true);
  };

  const openNative = async (reveal = false) => {
    if (!ctx?.local) return;
    try {
      await rpc(ctx.hostId, 'fs.open', { path: absPath, reveal });
    } catch (e) {
      toast(trErr(e), 'error');
    }
  };

  const openInPanel = () => {
    if (!ctx?.sessionId || sourceKind !== 'file') return;
    openFileInPanel(ctx.hostId, ctx.sessionId, normWinPath(absPath));
  };

  const downloadMedia = async () => {
    if (sourceKind === 'web') {
      void openUrl(src);
      return;
    }
    if (ctx?.local && size != null && size > 50 * 1024 * 1024) {
      await openNative(true);
      return;
    }
    const targetUrl = blobFallbackUrl || mediaUrl;
    if (!targetUrl) return;
    if (isTauri && !isMobilePlatform()) {
      try {
        const resp = await fetch(targetUrl);
        if (resp.ok) {
          const bytes = new Uint8Array(await resp.arrayBuffer());
          await saveBytesFile(label, bytes, resp.headers.get('content-type') || 'application/octet-stream');
          return;
        }
      } catch {
        // Fall through to daemon fs.read for local/remote host files
      }
      if (sourceKind === 'file' && ctx) {
        try {
          const r = await rpc<{ base64: string }>(ctx.hostId, 'fs.read', { path: absPath, raw: true });
          const { invoke } = await import('@tauri-apps/api/core');
          await invoke<boolean>('save_file', { name: label, data: r.base64 });
          return;
        } catch (e) {
          toast(trErr(e), 'error');
          return;
        }
      }
    }
    const triggerDownload = (href: string, revokeAfter = false) => {
      const a = document.createElement('a');
      a.href = href;
      a.download = label;
      document.body.appendChild(a);
      a.click();
      a.remove();
      if (revokeAfter) window.setTimeout(() => URL.revokeObjectURL(href), 30_000);
    };
    if (/^(blob|data):/i.test(targetUrl)) {
      triggerDownload(targetUrl);
      return;
    }
    try {
      const resp = await fetch(targetUrl);
      if (resp.ok) {
        const blob = await resp.blob();
        triggerDownload(URL.createObjectURL(blob), true);
        return;
      }
    } catch {
      // Fall through to daemon fs.read fallback below
    }
    if (sourceKind === 'file' && ctx) {
      try {
        const r = await rpc<{ base64: string }>(ctx.hostId, 'fs.read', { path: absPath, raw: true });
        triggerDownload(`data:application/octet-stream;base64,${r.base64}`);
        return;
      } catch (e) {
        toast(trErr(e), 'error');
        return;
      }
    }
    toast(t('mediaUnavailable', { name: label }), 'error');
  };

  const copyRef = async () => {
    const ok = await writeClipboard(absPath);
    toast(ok ? t('copied') : t('copyFailed'));
  };

  const onMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    const items: Parameters<typeof openMenu>[1] = [
      { label: sourceKind === 'web' ? t('copyUrl') : t('copyPath'), icon: 'copy', run: () => void copyRef() },
    ];
    if (sourceKind === 'file' && ctx?.sessionId && !standalone) {
      items.push({ label: t('openInFilePanel'), icon: 'panel', run: openInPanel });
    }
    if (ctx?.local && sourceKind === 'file') {
      items.push({ label: t('openInSystemPlayer'), icon: 'external', run: () => void openNative(false) });
    }
    if (sourceKind === 'web') {
      items.push({ label: t('openInBrowser'), icon: 'external', run: () => void openUrl(src) });
    } else if (mediaUrl || blobFallbackUrl) {
      items.push({ label: t('download'), icon: 'download', run: () => void downloadMedia() });
    }
    openMenu(e, items);
  };

  // Unconfirmed placeholder (remote host file or public web URL)
  if (!allowed) {
    const hint =
      sourceKind === 'web'
        ? `${hostOf(src)} · ${t('clickToLoad')}`
        : `${ctx?.hostName || t('remoteHost')} · ${t('clickToLoad')}`;
    return (
      <div className={`embed-placeholder-wrap ${compact ? 'is-compact' : ''}`.trim()} onClick={(e) => e.stopPropagation()}>
        <button
          type="button"
          className="embed-placeholder"
          onClick={() => (sourceKind === 'web' ? requestWebLoad() : void requestRemoteLoad())}
          onContextMenu={onMenu}
        >
          <span className="embed-ph-icon">
            <Icon name={kind === 'video' ? 'film' : 'music'} size={15} />
          </span>
          <span className="embed-ph-name">{label}</span>
          <span className="embed-ph-hint">{loading ? t('loading') : hint}</span>
        </button>
        {error && <div className="embed-inline-err">{error}</div>}
      </div>
    );
  }

  // Unavailable host context
  if (sourceKind === 'file' && !ctx && !initialUrl) {
    return (
      <div className="embed-inline-err">
        {t('mediaUnavailable', { name: label })}
      </div>
    );
  }

  const activeSrc = blobFallbackUrl || mediaUrl;
  const metaParts: string[] = [];
  if (dims) metaParts.push(dims);
  if (typeof size === 'number' && size > 0) metaParts.push(fmtSize(size));
  const metaStr = metaParts.join(' · ');

  const playerContent = error ? (
    <div className="embed-fallback">
      <div className="embed-fallback-msg">
        <Icon name="alert" size={16} />
        <span>{error}</span>
      </div>
      <div className="embed-fallback-actions">
        <button
          type="button"
          className="btn small"
          onClick={() => {
            setError(null);
            setCodecError(false);
            setBlobFallbackUrl(null);
            retryCountRef.current = 0;
            setRetryNonce((n) => n + 1);
          }}
        >
          {t('retry')}
        </button>
        {ctx?.local && sourceKind === 'file' && (
          <button type="button" className="btn small" onClick={() => void openNative(false)}>
            {t('openInSystemPlayer')}
          </button>
        )}
      </div>
    </div>
  ) : codecError ? (
    <div className="embed-fallback">
      <div className="embed-fallback-msg">
        <Icon name="alert" size={16} />
        <span>{kind === 'video' ? t('videoCodecUnsupported') : t('audioCodecUnsupported')}</span>
      </div>
      <div className="embed-fallback-actions">
        {ctx?.local && sourceKind === 'file' && (
          <button type="button" className="btn small primary" onClick={() => void openNative(false)}>
            {t('openInSystemPlayer')}
          </button>
        )}
        {sourceKind === 'web' ? (
          <button type="button" className="btn small" onClick={() => void openUrl(src)}>
            {t('openInBrowser')}
          </button>
        ) : (
          <button type="button" className="btn small" onClick={() => void downloadMedia()}>
            {t('download')}
          </button>
        )}
      </div>
    </div>
  ) : loading || !activeSrc ? (
    <div className="embed-status" role="status">
      <span className="spinner mini" />
      <span>{t('loadingMedia')}</span>
    </div>
  ) : kind === 'video' ? (
    <div className={`embed-video-stage ${standalone ? 'is-standalone' : ''}`.trim()}>
      <video
        ref={(el) => {
          mediaRef.current = el;
        }}
        className="embed-video"
        src={activeSrc}
        controls
        playsInline
        preload="metadata"
        onLoadedMetadata={(e) => {
          const v = e.currentTarget;
          if (v.videoWidth > 0 && v.videoHeight > 0) {
            setDims(`${v.videoWidth}×${v.videoHeight}`);
          }
        }}
        onError={() => void handleMediaError()}
      />
    </div>
  ) : (
    <div className="embed-audio-stage">
      <audio
        ref={(el) => {
          mediaRef.current = el;
        }}
        className="embed-audio"
        src={activeSrc}
        controls
        preload="metadata"
        onError={() => void handleMediaError()}
      />
    </div>
  );

  if (standalone) {
    return (
      <div className="wp-media-view" onContextMenu={onMenu}>
        <div className="wp-media-canvas">{playerContent}</div>
        <div className="wp-media-foot">
          <span className="muted small">{metaStr || label}</span>
          <div className="wp-media-foot-actions">
            {ctx?.local && sourceKind === 'file' && (
              <button type="button" className="btn small" onClick={() => void openNative(false)}>
                {t('openInSystemPlayer')}
              </button>
            )}
            <button type="button" className="btn small" onClick={() => void downloadMedia()}>
              {t('download')}
            </button>
          </div>
        </div>
      </div>
    );
  }

  return (
    <EmbedFrame
      badge={kind === 'video' ? t('video') : t('audio')}
      badgeTone="media"
      title={label}
      meta={metaStr || (rangeSupported === false ? t('fullLoadMode') : undefined)}
      canFullscreen={kind === 'video' && !disableFullscreen && !error && !codecError}
      onContextMenu={onMenu}
      className={`${kind === 'audio' ? 'is-audio' : 'is-video'} ${compact ? 'is-compact' : ''}`.trim()}
      actions={
        <>
          {sourceKind === 'file' && ctx?.sessionId && (
            <button type="button" title={t('openInFilePanel')} aria-label={t('openInFilePanel')} onClick={openInPanel}>
              <Icon name="panel" size={14} />
            </button>
          )}
          {ctx?.local && sourceKind === 'file' && (
            <button
              type="button"
              title={t('openInSystemPlayer')}
              aria-label={t('openInSystemPlayer')}
              onClick={() => void openNative(false)}
            >
              <Icon name="external" size={14} />
            </button>
          )}
          <button
            type="button"
            title={sourceKind === 'web' ? t('openInBrowser') : t('download')}
            aria-label={sourceKind === 'web' ? t('openInBrowser') : t('download')}
            onClick={() => void downloadMedia()}
          >
            <Icon name={sourceKind === 'web' ? 'external' : 'download'} size={14} />
          </button>
        </>
      }
    >
      {playerContent}
    </EmbedFrame>
  );
}
