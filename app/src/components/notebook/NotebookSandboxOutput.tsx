// Sandboxed interactive output renderer for Jupyter Notebooks:
// - Chart Shell mode ('plotly' | 'vega'): loads persistent read-only routes from `previewBaseUrl()`
//   (`_nb-shell/{plotly,vega}{,-cdn}.html?ch=<channelId>`), injects spec via postMessage, enforces
//   strict `ev.source === iframe.contentWindow && channelId` verification, and clamps height to [120, 1600]px.
// - Inline Sandbox mode ('html' | 'svg'): reuses `previewInlineUrl` with external CDN warning & explicit opt-in.
// Both modes share the bounded 16-instance offscreen-first LRU sandbox pool (`embedRuntime.ts`).

import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react';
import { writeClipboard } from '../../clipboard';
import { detectExternalHosts } from '../../embedMarkdown';
import {
  activateSandbox,
  deactivateSandbox,
  nextSandboxId,
  setSandboxVisible,
} from '../../embedRuntime';
import { getT, trErr, useLang } from '../../i18n';
import {
  getCachedPreviewInlineUrl,
  getPreviewTransportGen,
  onPreviewTransportOpen,
  previewBaseUrl,
  previewInlineUrl,
} from '../../previewUrls';
import { toast } from '../../store';
import { useTheme } from '../../theme';
import { EmbedFrame } from '../EmbedFrame';
import { Icon } from '../Icon';

const t = getT('notebook');

const MIN_SANDBOX_HEIGHT = 120;
const MAX_SANDBOX_HEIGHT = 1600;

function isNearViewport(el: HTMLElement | null): boolean {
  if (!el || typeof window === 'undefined') return false;
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return false;
  return r.bottom >= -200 && r.top <= window.innerHeight + 200;
}

function clampHeight(raw: unknown): number | null {
  const n = typeof raw === 'number' ? raw : Number(raw);
  if (!Number.isFinite(n) || n <= 0) return null;
  return Math.max(MIN_SANDBOX_HEIGHT, Math.min(MAX_SANDBOX_HEIGHT, Math.round(n)));
}

export type NotebookSandboxProps =
  | {
      mode: 'plotly' | 'vega';
      spec: unknown;
      badgeLabel?: string;
      onSwitchStatic?: () => void;
      extraActions?: ReactNode;
    }
  | {
      mode: 'html' | 'svg';
      source: string;
      badgeLabel?: string;
      onSwitchStatic?: () => void;
      extraActions?: ReactNode;
    };

export function NotebookSandboxOutput(props: NotebookSandboxProps) {
  useLang();
  const [, dark] = useTheme();
  const isChartShell = props.mode === 'plotly' || props.mode === 'vega';
  const chartSpec: unknown = props.mode === 'plotly' || props.mode === 'vega' ? props.spec : null;
  const inlineSource = props.mode === 'html' || props.mode === 'svg' ? props.source : '';
  const inlineKind: 'html' | 'svg' = props.mode === 'svg' ? 'svg' : 'html';
  const rawUid = useId().replace(/[^a-zA-Z0-9_-]/g, '');
  const channelId = useMemo(() => `nbch-${rawUid}`, [rawUid]);

  // Scope external-resource consent & iframe URL strictly to the current mode + inline source
  // so switching MIME/output never leaks prior consent or renders a stale iframe URL for even one frame.
  const consentKey = isChartShell ? props.mode : `${props.mode}\0${inlineSource}`;
  const [externalConsent, setExternalConsent] = useState<{ key: string; allow: boolean }>(() => ({
    key: consentKey,
    allow: false,
  }));
  const allowExternal = externalConsent.key === consentKey ? externalConsent.allow : false;
  const setAllowExternal = (next: boolean | ((prev: boolean) => boolean)) => {
    setExternalConsent((prev) => {
      const cur = prev.key === consentKey ? prev.allow : false;
      const resolved = typeof next === 'function' ? next(cur) : next;
      return { key: consentKey, allow: resolved };
    });
  };

  const [reloadTick, setReloadTick] = useState(0);
  const [height, setHeight] = useState(isChartShell ? 360 : 340);
  const [hibernated, setHibernated] = useState(false);
  const [isFullscreen, setIsFullscreen] = useState(false);
  const [copied, setCopied] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [tGen, setTGen] = useState(getPreviewTransportGen);
  const urlRequestKey = `${consentKey}\0${allowExternal ? '1' : '0'}\0${reloadTick}\0${tGen}\0${hibernated ? '0' : '1'}`;
  const [iframeState, setIframeState] = useState<{ key: string; url: string | null }>(() => ({
    key: urlRequestKey,
    url: isChartShell ? null : getCachedPreviewInlineUrl(inlineSource, inlineKind, false),
  }));
  const syncInlineHit =
    !hibernated && !isChartShell && reloadTick === 0
      ? getCachedPreviewInlineUrl(inlineSource, inlineKind, allowExternal)
      : null;
  const iframeUrl =
    hibernated
      ? null
      : iframeState.key === urlRequestKey
        ? iframeState.url
        : syncInlineHit;

  const hostRef = useRef<HTMLDivElement>(null);
  const iframeRef = useRef<HTMLIFrameElement>(null);
  const sandboxIdRef = useRef<string | null>(null);
  const shellReadyRef = useRef(false);
  const hibernatedRef = useRef(hibernated);
  hibernatedRef.current = hibernated;
  const lastVisibleRef = useRef<boolean | null>(null);
  const specRef = useRef<unknown>(chartSpec);
  specRef.current = chartSpec;
  const darkRef = useRef(dark);
  darkRef.current = dark;

  useEffect(() => onPreviewTransportOpen(() => setTGen(getPreviewTransportGen())), []);

  const externalHosts = useMemo(
    () => (isChartShell ? [] : detectExternalHosts(inlineSource)),
    [isChartShell, inlineSource],
  );

  const needsIframe = !hibernated;

  // Register in the shared 16-instance offscreen-first LRU sandbox pool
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

  // Persistent IntersectionObserver: updates LRU visibility & resumes on genuine off-screen -> visible scroll
  useEffect(() => {
    const el = hostRef.current;
    if (!el || typeof IntersectionObserver === 'undefined') {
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
  }, []);

  // Resolve iframe URL (persistent `_nb-shell/*` route for Plotly/Vega, or `preview.inline` for HTML/SVG)
  useEffect(() => {
    if (!needsIframe) {
      shellReadyRef.current = false;
      setIframeState({ key: urlRequestKey, url: null });
      return;
    }
    let alive = true;
    setError(null);
    shellReadyRef.current = false;

    if (isChartShell) {
      const shellFile =
        props.mode === 'plotly'
          ? allowExternal
            ? 'plotly-cdn.html'
            : 'plotly.html'
          : allowExternal
            ? 'vega-cdn.html'
            : 'vega.html';
      previewBaseUrl()
        .then((base) => {
          if (!alive) return;
          const r = reloadTick ? `&r=${reloadTick}` : '';
          setIframeState({
            key: urlRequestKey,
            url: `${base}_nb-shell/${shellFile}?ch=${encodeURIComponent(channelId)}${r}`,
          });
        })
        .catch((e) => {
          if (!alive) return;
          setError(trErr(e).replace(/^Error:\s*/, ''));
        });
      return () => {
        alive = false;
      };
    }

    const forceRefresh = reloadTick > 0;
    if (!forceRefresh) {
      const cached = getCachedPreviewInlineUrl(inlineSource, inlineKind, allowExternal);
      if (cached) {
        setIframeState({ key: urlRequestKey, url: cached });
        return;
      }
    }
    previewInlineUrl(inlineSource, inlineKind, allowExternal, forceRefresh)
      .then((u) => {
        if (!alive) return;
        setIframeState({ key: urlRequestKey, url: `${u}${reloadTick ? `?r=${reloadTick}` : ''}` });
      })
      .catch((e) => {
        if (!alive) return;
        setError(trErr(e).replace(/^Error:\s*/, ''));
      });
    return () => {
      alive = false;
    };
  }, [needsIframe, isChartShell, props.mode, inlineSource, inlineKind, allowExternal, reloadTick, channelId, tGen, urlRequestKey]);

  // Verified postMessage bridge for persistent Plotly / Vega chart shells
  useEffect(() => {
    if (!isChartShell || !needsIframe) return;
    const onMessage = (ev: MessageEvent) => {
      const win = iframeRef.current?.contentWindow;
      if (!win || ev.source !== win) return;
      const d = ev.data as { type?: unknown; channelId?: unknown; height?: unknown } | null;
      if (!d || typeof d !== 'object' || d.channelId !== channelId) return;
      if (d.type === 'yi-nb-ready') {
        shellReadyRef.current = true;
        win.postMessage(
          {
            type: 'yi-nb-render',
            channelId,
            theme: darkRef.current ? 'dark' : 'light',
            spec: specRef.current,
          },
          '*',
        );
      } else if (d.type === 'yi-nb-height') {
        const clamped = clampHeight(d.height);
        if (clamped !== null) setHeight(clamped);
      }
    };
    window.addEventListener('message', onMessage);
    return () => window.removeEventListener('message', onMessage);
  }, [isChartShell, needsIframe, channelId]);

  // Re-send spec whenever theme or spec updates while chart shell is active and ready
  useEffect(() => {
    if (!isChartShell || !needsIframe || !shellReadyRef.current) return;
    const win = iframeRef.current?.contentWindow;
    if (!win) return;
    win.postMessage(
      {
        type: 'yi-nb-render',
        channelId,
        theme: dark ? 'dark' : 'light',
        spec: chartSpec,
      },
      '*',
    );
  }, [isChartShell, needsIframe, dark, chartSpec, channelId]);

  const onIframeLoad = () => {
    if (!isChartShell || shellReadyRef.current) return;
    const win = iframeRef.current?.contentWindow;
    if (!win) return;
    // Belt-and-suspenders init handshake if `yi-nb-ready` fired before the listener attached
    win.postMessage(
      {
        type: 'yi-nb-init',
        channelId,
        theme: darkRef.current ? 'dark' : 'light',
        spec: specRef.current,
      },
      '*',
    );
  };

  const copyPayload = async () => {
    const text = isChartShell ? JSON.stringify(chartSpec, null, 2) : inlineSource;
    const ok = await writeClipboard(text);
    if (ok) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  const badge =
    props.badgeLabel ??
    (props.mode === 'plotly'
      ? 'Plotly'
      : props.mode === 'vega'
        ? 'Vega'
        : props.mode === 'svg'
          ? 'SVG'
          : 'HTML');

  const badgeTone = props.mode === 'svg' ? 'svg' : props.mode === 'html' ? 'html' : 'media';
  const cdnLibName = props.mode === 'plotly' ? 'Plotly.js' : 'Vega-Embed';
  const showHtmlCdnBanner = !isChartShell && externalHosts.length > 0 && !allowExternal;

  return (
    <div ref={hostRef} className="nb-sandbox-wrap">
      <EmbedFrame
        badge={badge}
        badgeTone={badgeTone}
        meta={isChartShell ? (allowExternal ? t('sandboxFullCdnMode', { lib: cdnLibName }) : t('sandboxOfflineMode')) : undefined}
        canFullscreen
        resizable={!hibernated}
        height={height}
        minHeight={MIN_SANDBOX_HEIGHT}
        maxHeight={MAX_SANDBOX_HEIGHT}
        onHeightChange={setHeight}
        onFullscreenChange={setIsFullscreen}
        banner={
          showHtmlCdnBanner ? (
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
            {isChartShell && (
              <button
                type="button"
                className={`nb-frame-pill ${allowExternal ? 'is-active' : ''}`}
                title={allowExternal ? t('switchOfflineChart') : t('enableCdnChart', { lib: cdnLibName })}
                onClick={() => {
                  setHibernated(false);
                  setAllowExternal((v) => !v);
                }}
              >
                {allowExternal ? t('offlineChartShort') : t('cdnChartShort', { lib: cdnLibName })}
              </button>
            )}
            {props.onSwitchStatic && (
              <button
                type="button"
                className="nb-frame-pill"
                title={t('switchToStatic')}
                onClick={props.onSwitchStatic}
              >
                {t('staticView')}
              </button>
            )}
            <button
              type="button"
              title={t('reloadOutput')}
              aria-label={t('reloadOutput')}
              onClick={() => {
                setHibernated(false);
                setReloadTick((n) => n + 1);
              }}
            >
              <Icon name="refresh" size={14} />
            </button>
            <button
              type="button"
              title={copied ? t('copied') : t('copySource')}
              aria-label={copied ? t('copied') : t('copySource')}
              onClick={() => void copyPayload()}
            >
              <Icon name={copied ? 'check' : 'copy'} size={14} />
            </button>
            {props.extraActions}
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
          <div className="embed-hibernated" style={{ minHeight: Math.min(height, 220) }}>
            <span>{t('sandboxPaused')}</span>
            <button type="button" className="btn small" onClick={() => setHibernated(false)}>
              {t('resumeOutput')}
            </button>
          </div>
        ) : iframeUrl ? (
          <iframe
            ref={iframeRef}
            className={`embed-iframe nb-sandbox-iframe ${isChartShell ? 'is-transparent' : ''}`}
            src={iframeUrl}
            sandbox="allow-scripts"
            title={badge}
            style={{ height }}
            onLoad={onIframeLoad}
          />
        ) : (
          <div className="embed-status" role="status" style={{ minHeight: Math.min(height, 200) }}>
            <span className="spinner mini" />
            <span>{t('loadingOutput')}</span>
          </div>
        )}
      </EmbedFrame>
    </div>
  );
}
