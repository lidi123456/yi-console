import { useEffect, useMemo, useRef, useState } from 'react';
import { filePath, type ImgCtx } from '../chatImages';
import { writeClipboard } from '../clipboard';
import { detectExternalHosts, svgHasScripts } from '../embedMarkdown';
import {
  activateSandbox,
  deactivateSandbox,
  nextSandboxId,
  sanitizeDeclarativeSvg,
  setSandboxVisible,
} from '../embedRuntime';
import { getT, trErr, useLang } from '../i18n';
import {
  getCachedPreviewInlineUrl,
  getPreviewTransportGen,
  isPathInsideRoot,
  onPreviewTransportOpen,
  previewChatRootUrl,
  previewFileUrl,
  previewInlineUrl,
} from '../previewUrls';
import { toast } from '../store';
import { rpc } from '../transport';
import { basename, downloadText } from '../util';
import { EmbedFrame } from './EmbedFrame';
import { Icon } from './Icon';
import { openMenu } from './Overlay';
import { openFileInPanel } from './SessionActions';

const t = getT('embeds');

function normWinPath(p: string): string {
  return /^[a-zA-Z]:[\\/]/.test(p) ? p.replace(/\//g, '\\') : p;
}

function decodeBase64Utf8(b64: string): string {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return new TextDecoder('utf-8', { fatal: false }).decode(bytes);
}

function looksLikeHtmlText(s: string): boolean {
  return /<(?:!doctype|html|head|body|script|style|svg|canvas|div|section|main|header|article|meta|link|title)\b/i.test(s);
}

/** Synchronous check matching the IntersectionObserver `200px` rootMargin so bulk-mounted
 *  off-screen sandboxes report `visible = false` before the first async IO callback fires. */
function isNearViewport(el: HTMLElement | null): boolean {
  if (!el || typeof window === 'undefined') return false;
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return false;
  return r.bottom >= -200 && r.top <= window.innerHeight + 200;
}

export function ChatSandboxCodeCard({
  kind,
  source,
  closed,
  streaming,
  autoPreview,
  embedMode = 'full',
  previewOpen,
  onTogglePreview,
  disableFullscreen = false,
}: {
  kind: 'html-code' | 'svg-code';
  source: string;
  closed: boolean;
  streaming: boolean;
  autoPreview: boolean;
  embedMode?: 'full' | 'manual' | 'off';
  previewOpen: boolean;
  onTogglePreview: (open: boolean) => void;
  disableFullscreen?: boolean;
}) {
  useLang();
  const isSvg = kind === 'svg-code';
  const lang = isSvg ? 'svg' : 'html';
  const shouldAutoShow = autoPreview && embedMode === 'full';
  const inFrameMode = shouldAutoShow || previewOpen;
  const [activeTab, setActiveTab] = useState<'preview' | 'source'>(() => (inFrameMode ? 'preview' : 'source'));
  const [copied, setCopied] = useState(false);
  const [allowExternal, setAllowExternal] = useState(false);
  const [reloadTick, setReloadTick] = useState(0);
  const [height, setHeight] = useState(360);
  const [hibernated, setHibernated] = useState(false);
  const [isFullscreen, setIsFullscreen] = useState(false);
  const [iframeUrl, setIframeUrl] = useState<string | null>(() => {
    if (!inFrameMode || !closed) return null;
    if (isSvg && !svgHasScripts(source)) return null;
    return getCachedPreviewInlineUrl(source, isSvg ? 'svg' : 'html', false);
  });
  const [error, setError] = useState<string | null>(null);
  const [tGen, setTGen] = useState(getPreviewTransportGen);
  const sandboxIdRef = useRef<string | null>(null);
  const hostRef = useRef<HTMLDivElement>(null);
  const hibernatedRef = useRef(hibernated);
  hibernatedRef.current = hibernated;
  const lastVisibleRef = useRef<boolean | null>(null);

  useEffect(() => onPreviewTransportOpen(() => setTGen(getPreviewTransportGen())), []);

  // Sync when user toggles ordinary code block preview from collapsed code view
  useEffect(() => {
    if (previewOpen) setActiveTab('preview');
  }, [previewOpen]);

  const declarativeSvg = useMemo(() => {
    if (!isSvg || !closed) return null;
    if (svgHasScripts(source)) return null;
    return sanitizeDeclarativeSvg(source);
  }, [isSvg, closed, source]);

  const useSvgImg = isSvg && closed && !svgHasScripts(source);
  const [svgBlobUrl, setSvgBlobUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!useSvgImg || !declarativeSvg) {
      setSvgBlobUrl(null);
      return;
    }
    const next = URL.createObjectURL(new Blob([declarativeSvg.svg], { type: 'image/svg+xml' }));
    setSvgBlobUrl(next);
    return () => URL.revokeObjectURL(next);
  }, [useSvgImg, declarativeSvg]);

  const externalHosts = useMemo(() => (closed ? detectExternalHosts(source) : []), [closed, source]);
  const wantsIframePreview = inFrameMode && activeTab === 'preview' && closed && !useSvgImg;
  const needsIframe = wantsIframePreview && !hibernated;

  // Bounded resident sandbox pool (up to 16 concurrent iframes; fullscreen sandboxes stay pinned)
  useEffect(() => {
    if (!needsIframe) {
      if (sandboxIdRef.current) {
        deactivateSandbox(sandboxIdRef.current);
        sandboxIdRef.current = null;
      }
      return;
    }
    const id = sandboxIdRef.current ?? nextSandboxId();
    sandboxIdRef.current = id;
    const vis = lastVisibleRef.current ?? isNearViewport(hostRef.current);
    activateSandbox(id, () => setHibernated(true), isFullscreen, vis);
    return () => {
      deactivateSandbox(id);
      if (sandboxIdRef.current === id) sandboxIdRef.current = null;
    };
  }, [needsIframe, isFullscreen]);

  // Persistent IntersectionObserver (never torn down when `hibernated` changes):
  // - Reports latest visibility for LRU eviction priority (>16 cap)
  // - Auto-resumes ONLY on a genuine off-screen -> visible (`false -> true`) scroll transition,
  //   so a sandbox evicted while visible stays paused for manual resume with zero eviction loop.
  useEffect(() => {
    const el = hostRef.current;
    if (!el || !wantsIframePreview || typeof IntersectionObserver === 'undefined') {
      lastVisibleRef.current = null;
      return;
    }
    lastVisibleRef.current = isNearViewport(el);
    const io = new IntersectionObserver(
      (entries) => {
        const latest = entries[entries.length - 1];
        if (!latest) return;
        const visible = latest.isIntersecting;
        const prevVisible = lastVisibleRef.current;
        lastVisibleRef.current = visible;
        if (sandboxIdRef.current) setSandboxVisible(sandboxIdRef.current, visible);
        if (prevVisible === false && visible && hibernatedRef.current) {
          setHibernated(false);
        }
      },
      { rootMargin: '200px' },
    );
    io.observe(el);
    return () => {
      io.disconnect();
      lastVisibleRef.current = null;
    };
  }, [wantsIframePreview]);

  // Issue preview.inline token for sandbox iframe (synchronous cache hit on initial load; manual reload forces fresh token)
  useEffect(() => {
    if (!needsIframe) {
      setIframeUrl(null);
      return;
    }
    let alive = true;
    setError(null);
    const kindParam = isSvg ? 'svg' : 'html';
    const forceRefresh = reloadTick > 0;
    if (!forceRefresh) {
      const cached = getCachedPreviewInlineUrl(source, kindParam, allowExternal);
      if (cached) {
        setIframeUrl(cached);
        return;
      }
    }
    previewInlineUrl(source, kindParam, allowExternal, forceRefresh)
      .then((u) => {
        if (!alive) return;
        setIframeUrl(`${u}${reloadTick ? `?r=${reloadTick}` : ''}`);
      })
      .catch((e) => {
        if (!alive) return;
        setError(trErr(e).replace(/^Error:\s*/, ''));
      });
    return () => {
      alive = false;
    };
  }, [needsIframe, source, isSvg, allowExternal, reloadTick, tGen]);

  const doCopy = async () => {
    const ok = await writeClipboard(source);
    if (ok) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  const doDownload = () => {
    const ext = isSvg ? 'svg' : 'html';
    const mime = isSvg ? 'image/svg+xml' : 'text/html';
    void downloadText(`animation.${ext}`, source, mime).catch((e) => {
      toast(e instanceof Error ? e.message : String(e), 'error');
    });
  };

  const onMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    openMenu(e, [
      { label: t('copySource'), icon: 'copy', run: () => void doCopy() },
      { label: t('download'), icon: 'download', run: doDownload },
      ...(inFrameMode && !useSvgImg
        ? [{ label: t('reloadPreview'), icon: 'refresh', run: () => { setHibernated(false); setReloadTick((n) => n + 1); } }]
        : []),
    ]);
  };

  // Ordinary `html` / `svg` code block before the user clicks "Preview": match standard `.md-code-wrap.has-lang` chrome
  if (!inFrameMode) {
    return (
      <div className="md-code-wrap has-lang" onClick={(e) => e.stopPropagation()}>
        <div className="copy-float-anchor embed-code-float">
          {embedMode !== 'off' && (
            <button
              type="button"
              className="embed-code-run-btn"
              disabled={!closed}
              title={closed ? t('previewCode') : t('waitingForFence')}
              onClick={() => {
                setHibernated(false);
                onTogglePreview(true);
              }}
            >
              <Icon name="play" size={11} />
              <span>{t('preview')}</span>
            </button>
          )}
          <button
            type="button"
            className={`copy-float-btn ${copied ? 'copied' : ''}`.trim()}
            aria-label={copied ? t('copied') : t('copySource')}
            title={copied ? t('copied') : t('copySource')}
            onClick={() => void doCopy()}
          >
            <Icon name={copied ? 'check' : 'copy'} size={13} />
          </button>
        </div>
        <div className="md-code-head" aria-hidden="true">
          <span className="md-code-lang mono">{lang}</span>
        </div>
        <pre>
          <code className={`language-${lang}`}>{source}</code>
        </pre>
      </div>
    );
  }

  const showCdnBanner = !useSvgImg && closed && activeTab === 'preview' && externalHosts.length > 0 && !allowExternal;

  return (
    <div ref={hostRef}>
      <EmbedFrame
        badge={isSvg ? t('svg') : t('html')}
        badgeTone={isSvg ? 'svg' : 'html'}
        tabs={{
          active: activeTab,
          onChange: (next) => {
            setActiveTab(next);
            if (next === 'preview') setHibernated(false);
          },
        }}
        canFullscreen={!disableFullscreen && activeTab === 'preview' && closed}
        resizable={!useSvgImg && activeTab === 'preview' && closed && !hibernated}
        height={height}
        onHeightChange={setHeight}
        onFullscreenChange={setIsFullscreen}
        onContextMenu={onMenu}
        banner={
          showCdnBanner ? (
            <div className="embed-cdn-banner">
              <span className="embed-cdn-text">
                <Icon name="shield" size={13} />
                <span>{t('externalResourcesBlocked', { hosts: externalHosts.slice(0, 3).join(', ') })}</span>
              </span>
              <button
                type="button"
                className="btn xs"
                onClick={() => {
                  setHibernated(false);
                  setAllowExternal(true);
                }}
              >
                {t('allowExternal')}
              </button>
            </div>
          ) : undefined
        }
        actions={
          <>
            {!useSvgImg && activeTab === 'preview' && closed && (
              <button
                type="button"
                title={t('reloadPreview')}
                aria-label={t('reloadPreview')}
                onClick={() => {
                  setHibernated(false);
                  setReloadTick((n) => n + 1);
                }}
              >
                <Icon name="refresh" size={14} />
              </button>
            )}
            <button type="button" title={t('copySource')} aria-label={t('copySource')} onClick={() => void doCopy()}>
              <Icon name={copied ? 'check' : 'copy'} size={14} />
            </button>
            <button type="button" title={t('download')} aria-label={t('download')} onClick={doDownload}>
              <Icon name="download" size={14} />
            </button>
          </>
        }
      >
        {activeTab === 'source' || (!closed && !streaming) ? (
          <pre className="embed-source-pre">
            <code>{source}</code>
          </pre>
        ) : !closed && streaming ? (
          <div className="embed-status" role="status">
            <span className="spinner mini" />
            <span>{t('generatingPreview')}</span>
          </div>
        ) : error ? (
          <div className="embed-fallback">
            <div className="embed-fallback-msg">
              <Icon name="alert" size={16} />
              <span>{error}</span>
            </div>
          </div>
        ) : useSvgImg ? (
          svgBlobUrl && declarativeSvg ? (
            <div className="embed-svg-stage">
              <img
                src={svgBlobUrl}
                alt={t('svgPreview')}
                className="embed-svg-img"
                style={{ maxWidth: '100%', height: 'auto' }}
              />
            </div>
          ) : (
            <div className="embed-fallback">
              <div className="embed-fallback-msg">
                <Icon name="alert" size={16} />
                <span>{t('svgRenderFailed')}</span>
              </div>
            </div>
          )
        ) : hibernated ? (
          <div className="embed-hibernated" style={{ minHeight: height }}>
            <span>{t('sandboxPaused')}</span>
            <button type="button" className="btn small" onClick={() => setHibernated(false)}>
              {t('resumePreview')}
            </button>
          </div>
        ) : iframeUrl ? (
          <iframe
            className="embed-iframe"
            src={iframeUrl}
            sandbox="allow-scripts"
            title={isSvg ? t('svgPreview') : t('htmlPreview')}
            style={{ height }}
          />
        ) : (
          <div className="embed-status" role="status" style={{ minHeight: height }}>
            <span className="spinner mini" />
            <span>{t('loadingPreview')}</span>
          </div>
        )}
      </EmbedFrame>
    </div>
  );
}

/** Disk `.html` file card referenced as a standalone link: NEVER auto-executes scripts.
 *  - Inside workspace: runs offline via `preview.root(mode: 'chat')` (relative CSS/JS/assets work; external network blocked).
 *  - Clicking "Allow external resources" seamlessly downgrades to single-file `preview.file(kind: 'html', allowExternal: true)`,
 *    enforcing strict mutual exclusion between directory read access and external network access. */
export function ChatHtmlFileCard({
  path,
  title,
  ctx = null,
  disableFullscreen = false,
}: {
  path: string;
  title?: string;
  ctx?: ImgCtx | null;
  disableFullscreen?: boolean;
}) {
  useLang();
  const absPath = filePath(path, ctx?.cwd);
  const label = title || basename(absPath) || absPath;
  const inWorkspace = !!(ctx?.cwd && isPathInsideRoot(ctx.cwd, absPath));

  const [started, setStarted] = useState(false);
  const [allowExternal, setAllowExternal] = useState(false);
  const [hibernated, setHibernated] = useState(false);
  const [isFullscreen, setIsFullscreen] = useState(false);
  const [height, setHeight] = useState(380);
  const [reloadTick, setReloadTick] = useState(0);
  const [iframeUrl, setIframeUrl] = useState<string | null>(null);
  const [externalHosts, setExternalHosts] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [tGen, setTGen] = useState(getPreviewTransportGen);
  const sandboxIdRef = useRef<string | null>(null);
  const hostRef = useRef<HTMLDivElement>(null);
  const hibernatedRef = useRef(hibernated);
  hibernatedRef.current = hibernated;
  const lastVisibleRef = useRef<boolean | null>(null);

  useEffect(() => onPreviewTransportOpen(() => setTGen(getPreviewTransportGen())), []);

  const wantsActive = started && !!ctx;
  const active = wantsActive && !hibernated;

  useEffect(() => {
    if (!active) {
      if (sandboxIdRef.current) {
        deactivateSandbox(sandboxIdRef.current);
        sandboxIdRef.current = null;
      }
      return;
    }
    const id = sandboxIdRef.current ?? nextSandboxId();
    sandboxIdRef.current = id;
    const vis = lastVisibleRef.current ?? isNearViewport(hostRef.current);
    activateSandbox(id, () => setHibernated(true), isFullscreen, vis);
    return () => {
      deactivateSandbox(id);
      if (sandboxIdRef.current === id) sandboxIdRef.current = null;
    };
  }, [active, isFullscreen]);

  // Persistent IntersectionObserver: auto-resumes only on off-screen -> visible transitions (prevents >16 eviction loop)
  useEffect(() => {
    const el = hostRef.current;
    if (!el || !wantsActive || typeof IntersectionObserver === 'undefined') {
      lastVisibleRef.current = null;
      return;
    }
    lastVisibleRef.current = isNearViewport(el);
    const io = new IntersectionObserver(
      (entries) => {
        const latest = entries[entries.length - 1];
        if (!latest) return;
        const visible = latest.isIntersecting;
        const prevVisible = lastVisibleRef.current;
        lastVisibleRef.current = visible;
        if (sandboxIdRef.current) setSandboxVisible(sandboxIdRef.current, visible);
        if (prevVisible === false && visible && hibernatedRef.current) {
          setHibernated(false);
        }
      },
      { rootMargin: '200px' },
    );
    io.observe(el);
    return () => {
      io.disconnect();
      lastVisibleRef.current = null;
    };
  }, [wantsActive]);

  useEffect(() => {
    if (!active || !ctx) {
      setIframeUrl(null);
      return;
    }
    let alive = true;
    setError(null);
    setExternalHosts([]);

    // Workspace HTML offline -> `preview.root(mode: 'chat')`; external allowed OR outside workspace -> single-file `preview.file(html)`
    const loadUrl =
      inWorkspace && !allowExternal && ctx.cwd
        ? previewChatRootUrl(ctx.hostId, ctx.cwd, absPath)
        : previewFileUrl(ctx.hostId, absPath, 'html', {
            allowExternal,
            cacheBust: reloadTick || undefined,
          }).then((r) => r.url);

    loadUrl
      .then((u) => {
        if (!alive) return;
        const sep = u.includes('?') ? '&' : '?';
        setIframeUrl(reloadTick ? `${u}${sep}r=${reloadTick}` : u);
        if (!allowExternal) {
          // Only scan for external CDN hosts AFTER preview validation succeeds, using strict HTML sniffing
          // bounded to the first 256 KiB so non-HTML files never leak internal URLs and large files stay fast.
          rpc<{ base64?: string; content?: string }>(ctx.hostId, 'fs.read', {
            path: absPath,
            media: 'html',
            strict: true,
            offset: 0,
            length: 262144,
          })
            .then((r) => {
              if (!alive) return;
              if (typeof r.base64 === 'string') {
                setExternalHosts(detectExternalHosts(decodeBase64Utf8(r.base64)));
              } else if (typeof r.content === 'string' && looksLikeHtmlText(r.content)) {
                setExternalHosts(detectExternalHosts(r.content));
              }
            })
            .catch(() => {});
        }
      })
      .catch((e) => {
        if (!alive) return;
        setExternalHosts([]);
        setError(trErr(e).replace(/^Error:\s*/, ''));
      });
    return () => {
      alive = false;
    };
  }, [active, ctx?.hostId, ctx?.cwd, absPath, inWorkspace, allowExternal, reloadTick, tGen]);

  const openInPanel = () => {
    if (!ctx?.sessionId) return;
    openFileInPanel(ctx.hostId, ctx.sessionId, normWinPath(absPath));
  };

  const openNative = async () => {
    if (!ctx?.local) return;
    try {
      await rpc(ctx.hostId, 'fs.open', { path: absPath, reveal: false });
    } catch (e) {
      toast(trErr(e), 'error');
    }
  };

  if (!started) {
    return (
      <div className="embed-placeholder-wrap" onClick={(e) => e.stopPropagation()}>
        <div className="embed-disk-html-card">
          <button
            type="button"
            className="embed-placeholder"
            disabled={!ctx}
            onClick={() => {
              setHibernated(false);
              setStarted(true);
            }}
          >
            <span className="embed-ph-icon">
              <Icon name="play" size={14} />
            </span>
            <span className="embed-badge tone-html">{t('html')}</span>
            <span className="embed-ph-name">{label}</span>
            <span className="embed-ph-hint">{t('clickToRunHtml')}</span>
          </button>
          {ctx?.sessionId && (
            <button
              type="button"
              className="btn xs embed-disk-open-btn"
              title={t('openInFilePanel')}
              onClick={openInPanel}
            >
              <Icon name="panel" size={13} />
            </button>
          )}
        </div>
      </div>
    );
  }

  return (
    <div ref={hostRef}>
      <EmbedFrame
        badge={t('html')}
        badgeTone="html"
        title={label}
        meta={allowExternal && inWorkspace ? t('singleFileExternalMode') : undefined}
        canFullscreen={!disableFullscreen}
        resizable={!hibernated}
        height={height}
        onHeightChange={setHeight}
        onFullscreenChange={setIsFullscreen}
        banner={
          !error && externalHosts.length > 0 && !allowExternal ? (
            <div className="embed-cdn-banner">
              <span className="embed-cdn-text">
                <Icon name="shield" size={13} />
                <span>
                  {inWorkspace
                    ? t('externalResourcesBlockedWorkspace', { hosts: externalHosts.slice(0, 3).join(', ') })
                    : t('externalResourcesBlocked', { hosts: externalHosts.slice(0, 3).join(', ') })}
                </span>
              </span>
              <button
                type="button"
                className="btn xs"
                onClick={() => {
                  setHibernated(false);
                  setAllowExternal(true);
                }}
              >
                {t('allowExternal')}
              </button>
            </div>
          ) : undefined
        }
        actions={
          <>
            <button
              type="button"
              title={t('reloadPreview')}
              aria-label={t('reloadPreview')}
              onClick={() => {
                setHibernated(false);
                setReloadTick((n) => n + 1);
              }}
            >
              <Icon name="refresh" size={14} />
            </button>
            {ctx?.sessionId && (
              <button type="button" title={t('openInFilePanel')} aria-label={t('openInFilePanel')} onClick={openInPanel}>
                <Icon name="panel" size={14} />
              </button>
            )}
            {ctx?.local && (
              <button
                type="button"
                title={t('openInBrowser')}
                aria-label={t('openInBrowser')}
                onClick={() => void openNative()}
              >
                <Icon name="external" size={14} />
              </button>
            )}
          </>
        }
      >
        {error ? (
          <div className="embed-fallback">
            <div className="embed-fallback-msg">
              <Icon name="alert" size={16} />
              <span>{error}</span>
            </div>
          </div>
        ) : hibernated ? (
          <div className="embed-hibernated" style={{ minHeight: height }}>
            <span>{t('sandboxPaused')}</span>
            <button type="button" className="btn small" onClick={() => setHibernated(false)}>
              {t('resumePreview')}
            </button>
          </div>
        ) : iframeUrl ? (
          <iframe className="embed-iframe" src={iframeUrl} sandbox="allow-scripts" title={label} style={{ height }} />
        ) : (
          <div className="embed-status" role="status" style={{ minHeight: height }}>
            <span className="spinner mini" />
            <span>{t('loadingPreview')}</span>
          </div>
        )}
      </EmbedFrame>
    </div>
  );
}
