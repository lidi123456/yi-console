import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react';
import {
  ensureNativeToCdpCookiesSynced,
  getPanelCdpNavState,
  recordPanelCdpNavState,
  shouldSkipPanelCdpOpen,
} from '../browserProfiles';
import { getT } from '../i18n';
import { isImeComposing, isMacPlatform, isPrimaryMod } from '../keyboard';
import { errText, errorToast, onBrowserView, openSettings } from '../store';
import { rpc } from '../transport';
import type { BrowserViewStatus } from '../types';
import type { DesignPickedElement } from './DesignModeOverlay';
import { Icon } from './Icon';
import { NATIVE_WEB } from './NativeWeb';

const tu = getT('browserUse');
const tbs = getT('browserSession');
const tb = getT('browser');

const QUALITY: Record<string, { maxFps: number; maxWidth: number; quality: number }> = {
  low: { maxFps: 2, maxWidth: 640, quality: 40 },
  medium: { maxFps: 6, maxWidth: 960, quality: 55 },
  high: { maxFps: 20, maxWidth: 2560, quality: 80 },
};

const MOD = (e: { altKey: boolean; ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }) =>
  (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
const BUTTON = ['left', 'middle', 'right', 'back', 'forward'];

const panelViewOps = new Map<string, Promise<void>>();
function enqueuePanelViewOp(key: string, fn: () => Promise<void>): Promise<void> {
  const prev = panelViewOps.get(key) ?? Promise.resolve();
  const next = prev.catch(() => {}).then(fn);
  panelViewOps.set(key, next);
  next.finally(() => {
    if (panelViewOps.get(key) === next) panelViewOps.delete(key);
  });
  return next;
}

export function CdpViewportPane({
  hostId,
  isLocal = false,
  viewSid,
  profileId,
  url,
  navSeq,
  reloadSeq,
  quality,
  connected,
  designMode,
  emptyView,
  onStatus,
  onPageUrlChange,
  onPopupUrl,
  onElementPicked,
  onFrameDim,
}: {
  hostId: string;
  isLocal?: boolean;
  viewSid: string;
  profileId: string;
  url: string;
  navSeq: number;
  reloadSeq: number;
  quality: string | null;
  connected: boolean;
  designMode: boolean;
  emptyView: ReactNode;
  onStatus: (st: BrowserViewStatus | null) => void;
  onPageUrlChange: (liveUrl: string) => void;
  onPopupUrl?: (popupUrl: string) => void;
  onElementPicked: (el: DesignPickedElement) => void;
  onFrameDim?: (box: { aw: number; ah: number; cw: number; ch: number }) => void;
}) {
  const [status, setStatus] = useState<BrowserViewStatus | null>(null);
  const [hasFrame, setHasFrame] = useState(false);
  const [startupErr, setStartupErr] = useState('');
  const [retryN, setRetryN] = useState(0);
  const [visible, setVisible] = useState(() => document.visibilityState === 'visible');
  const [promptText, setPromptText] = useState('');

  const canvasRef = useRef<HTMLCanvasElement>(null);
  const boxRef = useRef<HTMLDivElement>(null);
  const keysRef = useRef<HTMLTextAreaElement>(null);
  const frameMetaRef = useRef<{ deviceWidth?: number; deviceHeight?: number }>({});
  const composingRef = useRef(false);
  const savedInit = getPanelCdpNavState(hostId, viewSid);
  const lastReportedUrlRef = useRef(savedInit?.profileId === profileId ? savedInit.lastUrl : '');
  const lastExplicitNavRef = useRef('');
  const skippedSavedOpenRef = useRef(false);
  const urlRef = useRef(url);
  urlRef.current = url;
  const handledPopupsRef = useRef<Set<string>>(new Set());

  useEffect(() => {
    const onVis = () => setVisible(document.visibilityState === 'visible');
    document.addEventListener('visibilitychange', onVis);
    return () => document.removeEventListener('visibilitychange', onVis);
  }, []);

  const reportDims = useCallback(() => {
    if (!onFrameDim) return;
    const b = boxRef.current;
    onFrameDim({
      aw: Math.floor(b?.clientWidth ?? 0),
      ah: Math.floor(b?.clientHeight ?? 0),
      cw: frameMetaRef.current.deviceWidth ?? 0,
      ch: frameMetaRef.current.deviceHeight ?? 0,
    });
  }, [onFrameDim]);

  const fitCanvas = useCallback(() => {
    const c = canvasRef.current;
    const b = boxRef.current;
    if (!c || !b || !c.width || !c.height) return;
    const s = Math.min(b.clientWidth / c.width, b.clientHeight / c.height);
    c.style.width = `${Math.floor(c.width * s)}px`;
    c.style.height = `${Math.floor(c.height * s)}px`;
    reportDims();
  }, [reportDims]);

  useEffect(() => {
    const b = boxRef.current;
    if (!b) return;
    const ro = new ResizeObserver(fitCanvas);
    ro.observe(b);
    return () => ro.disconnect();
  }, [fitCanvas]);

  const shouldAttach = connected && visible && !!profileId && /^https?:/i.test(url);

  useEffect(() => {
    if (!shouldAttach) {
      setStatus(null);
      onStatus(null);
      setHasFrame(false);
      return;
    }
    let alive = true;
    let drawing = false;
    let pending: { seq: number; data: string; metadata: { deviceWidth?: number; deviceHeight?: number } } | null = null;
    const draw = async () => {
      if (drawing || !pending) return;
      drawing = true;
      const f = pending;
      pending = null;
      try {
        const img = new Image();
        img.src = `data:image/jpeg;base64,${f.data}`;
        await img.decode();
        const c = canvasRef.current;
        if (alive && c) {
          if (c.width !== img.naturalWidth || c.height !== img.naturalHeight) {
            c.width = img.naturalWidth;
            c.height = img.naturalHeight;
            fitCanvas();
          }
          c.getContext('2d')?.drawImage(img, 0, 0);
          frameMetaRef.current = f.metadata ?? {};
          reportDims();
          setHasFrame(true);
        }
      } catch {
        // Skip invalid frame
      }
      rpc(hostId, 'browser.view.ack', { sessionId: viewSid, seq: f.seq }).catch(() => {});
      drawing = false;
      if (pending) void draw();
    };

    const off = onBrowserView((h, method, p) => {
      if (h !== hostId || p?.sessionId !== viewSid) return;
      if (method === 'browser.status') {
        const st = p as BrowserViewStatus;
        setStatus(st);
        onStatus(st);
        if (st.running && st.url && /^https?:/i.test(st.url)) {
          skippedSavedOpenRef.current = false;
          recordPanelCdpNavState(hostId, viewSid, { profileId, lastUrl: st.url });
          if (st.url !== lastReportedUrlRef.current) {
            lastReportedUrlRef.current = st.url;
            onPageUrlChange(st.url);
          }
        } else if (skippedSavedOpenRef.current && /^https?:/i.test(urlRef.current)) {
          // Underlying slot was restarted or reaped while detached; trigger a fresh open now.
          skippedSavedOpenRef.current = false;
          recordPanelCdpNavState(hostId, viewSid, { profileId, lastNavKey: '', lastNavSeq: -1, lastUrl: '' });
          setRetryN((x) => x + 1);
        }
        // Forward popup tabs (`window.open` / `target=_blank`) out into a new FilePanel web tab
        if (st.tabs && st.tabs.length > 1) {
          for (const t of st.tabs) {
            if (!t.current && /^https?:/i.test(t.url) && !handledPopupsRef.current.has(t.id)) {
              handledPopupsRef.current.add(t.id);
              onPopupUrl?.(t.url);
              void rpc(hostId, 'session.browserUse', {
                sessionId: viewSid,
                profileId,
                action: 'close',
                tab: t.id,
              }).catch(() => {});
            }
          }
        }
      } else {
        pending = p;
        void draw();
      }
    });

    const viewKey = `${hostId}/${viewSid}`;
    void enqueuePanelViewOp(viewKey, async () => {
      if (!alive) return;
      try {
        await rpc(hostId, 'browser.view.attach', {
          sessionId: viewSid,
          profileId,
          ...(quality ? QUALITY[quality] : {}),
        });
        if (alive) setStartupErr('');
      } catch (e) {
        if (alive) setStartupErr(errText(e));
      }
    });

    return () => {
      alive = false;
      off();
      void enqueuePanelViewOp(viewKey, () =>
        rpc(hostId, 'browser.view.detach', { sessionId: viewSid }).catch(() => {}),
      );
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [shouldAttach, hostId, viewSid, profileId, quality, retryN, fitCanvas]);

  // Open or navigate explicitly when `url` (from address bar / initial open) or `profileId` changes
  useEffect(() => {
    if (!connected || !profileId || !/^https?:/i.test(url)) return;
    const navKey = `${viewSid}|${profileId}|${navSeq}|${url}|${retryN}`;
    if (lastExplicitNavRef.current === navKey) return;
    const saved = getPanelCdpNavState(hostId, viewSid);
    const highWaterSeq = saved?.profileId === profileId ? saved.lastNavSeq : -1;
    // Skip re-opening if this view slot already navigated to the target URL (across remounts, back/forward, or in-page navigations)
    if (
      shouldSkipPanelCdpOpen({
        saved,
        profileId,
        navKey,
        navSeq,
        url,
        retryN,
        lastReportedUrl: lastReportedUrlRef.current,
        running: status?.running,
      })
    ) {
      lastExplicitNavRef.current = navKey;
      lastReportedUrlRef.current = url;
      if (!status?.running) skippedSavedOpenRef.current = true;
      recordPanelCdpNavState(hostId, viewSid, {
        profileId,
        lastNavKey: navKey,
        lastNavSeq: Math.max(highWaterSeq, navSeq),
        lastUrl: url,
      });
      return;
    }
    skippedSavedOpenRef.current = false;
    lastExplicitNavRef.current = navKey;
    lastReportedUrlRef.current = url;
    recordPanelCdpNavState(hostId, viewSid, {
      profileId,
      lastNavKey: navKey,
      lastNavSeq: Math.max(highWaterSeq, navSeq),
      lastUrl: url,
    });
    let alive = true;
    setStartupErr('');
    void (async () => {
      if (NATIVE_WEB && isLocal) {
        await ensureNativeToCdpCookiesSynced(hostId, true, profileId);
        if (!alive) {
          if (lastExplicitNavRef.current === navKey) {
            lastExplicitNavRef.current = '';
            recordPanelCdpNavState(hostId, viewSid, { lastNavKey: '', lastNavSeq: -1, lastUrl: '' });
          }
          return;
        }
      }
      await rpc(hostId, 'session.browserUse', {
        sessionId: viewSid,
        profileId,
        action: 'open',
        url,
      });
    })().catch((e) => {
      if (lastExplicitNavRef.current === navKey) {
        lastExplicitNavRef.current = '';
        recordPanelCdpNavState(hostId, viewSid, { lastNavKey: '', lastNavSeq: -1, lastUrl: '' });
      }
      if (alive) setStartupErr(errText(e));
    });
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connected, hostId, isLocal, viewSid, profileId, url, navSeq, retryN]);

  const prevReloadRef = useRef(reloadSeq);
  useEffect(() => {
    if (prevReloadRef.current === reloadSeq) return;
    prevReloadRef.current = reloadSeq;
    if (!connected || !profileId || !/^https?:/i.test(url)) return;
    void rpc(hostId, 'session.browserUse', {
      sessionId: viewSid,
      profileId,
      action: 'reload',
    }).catch(errorToast);
  }, [reloadSeq, connected, hostId, viewSid, profileId, url]);

  const queueRef = useRef<object[]>([]);
  const sendingRef = useRef(false);
  const lastMoveRef = useRef(0);
  const touchRef = useRef<{ x: number; y: number; moved: boolean } | null>(null);

  const flush = async () => {
    if (sendingRef.current || !queueRef.current.length) return;
    sendingRef.current = true;
    const events = queueRef.current.splice(0);
    try {
      await rpc(hostId, 'browser.view.input', { sessionId: viewSid, events });
    } catch (e) {
      errorToast(e);
    } finally {
      sendingRef.current = false;
      if (queueRef.current.length) void flush();
    }
  };

  const send = (ev: object) => {
    queueRef.current.push(ev);
    void flush();
  };

  const at = (e: { clientX: number; clientY: number }) => {
    const c = canvasRef.current!;
    const r = c.getBoundingClientRect();
    const w = frameMetaRef.current.deviceWidth || c.width;
    const h = frameMetaRef.current.deviceHeight || c.height;
    return {
      x: Math.round(((e.clientX - r.left) / r.width) * w),
      y: Math.round(((e.clientY - r.top) / r.height) * h),
    };
  };

  const running = !!status?.running;
  const canInput = running && hasFrame;
  const dialog = status?.dialog;

  if (!url) {
    return <>{emptyView}</>;
  }

  if (!/^https?:/i.test(url)) {
    return (
      <div className="wp-empty">
        <div className="wp-empty-title">{tb('cannotOpenThisAddress')}</div>
        <div className="muted small">{tb('onlyHttpAndHttpsAddresses')}</div>
      </div>
    );
  }

  return (
    <div className="wb-cdp-wrap" style={{ display: 'flex', flexDirection: 'column', flex: 1, minHeight: 0, position: 'relative' }}>
      {dialog && (
        <div className="aiweb-dialog" role="alertdialog">
          <div>
            <strong>{tu('viewDialog', { kind: dialog.kind })}</strong> {dialog.message}
          </div>
          {dialog.kind === 'prompt' && (
            <input value={promptText} placeholder={dialog.defaultPrompt} onChange={(e) => setPromptText(e.target.value)} />
          )}
          <div className="dlg-actions">
            <button className="btn" onClick={() => send({ type: 'dialog', accept: false })}>
              {tu('viewDismiss')}
            </button>
            <button
              className="btn primary"
              onClick={() =>
                send({
                  type: 'dialog',
                  accept: true,
                  ...(dialog.kind === 'prompt' ? { text: promptText || dialog.defaultPrompt } : {}),
                })
              }
            >
              {tu('viewAccept')}
            </button>
          </div>
        </div>
      )}
      <div className="aiweb-body" ref={boxRef}>
        <div className={`aiweb-stage ${hasFrame && running ? '' : 'hidden'} ${designMode ? 'design-mode' : ''}`}>
          <canvas
            ref={canvasRef}
            className="aiweb-canvas"
            tabIndex={-1}
            aria-label={tu('viewCanvas')}
            onPointerDown={(e) => {
              if (!canInput) return;
              if (designMode) {
                e.preventDefault();
                const pt = at(e);
                void rpc<DesignPickedElement>(hostId, 'browser.inspect.pick', { sessionId: viewSid, x: pt.x, y: pt.y })
                  .then((res) => onElementPicked(res))
                  .catch(errorToast);
                return;
              }
              keysRef.current?.focus({ preventScroll: true });
              e.preventDefault();
              if (e.pointerType === 'touch') {
                touchRef.current = { x: e.clientX, y: e.clientY, moved: false };
                return;
              }
              e.currentTarget.setPointerCapture(e.pointerId);
              send({
                type: 'mouse',
                event: 'down',
                ...at(e),
                button: BUTTON[e.button] ?? 'left',
                buttons: e.buttons,
                clickCount: e.detail || 1,
                modifiers: MOD(e),
              });
            }}
            onPointerMove={(e) => {
              if (!canInput) return;
              if (e.pointerType === 'touch') {
                const t0 = touchRef.current;
                if (!t0) return;
                const dx = t0.x - e.clientX;
                const dy = t0.y - e.clientY;
                if (!t0.moved && Math.hypot(dx, dy) < 8) return;
                const r = e.currentTarget.getBoundingClientRect();
                const scale = (frameMetaRef.current.deviceWidth || e.currentTarget.width) / r.width;
                touchRef.current = { x: e.clientX, y: e.clientY, moved: true };
                send({ type: 'mouse', event: 'wheel', ...at(e), deltaX: dx * scale, deltaY: dy * scale });
                return;
              }
              const now = performance.now();
              if (!e.buttons && now - lastMoveRef.current < 50) return;
              lastMoveRef.current = now;
              send({ type: 'mouse', event: 'move', ...at(e), buttons: e.buttons, modifiers: MOD(e) });
            }}
            onPointerUp={(e) => {
              if (!canInput) return;
              if (e.pointerType === 'touch') {
                const t0 = touchRef.current;
                touchRef.current = null;
                if (t0 && !t0.moved) {
                  send({ type: 'mouse', event: 'down', ...at(e), button: 'left', buttons: 1, clickCount: 1 });
                  send({ type: 'mouse', event: 'up', ...at(e), button: 'left', buttons: 0, clickCount: 1 });
                }
                return;
              }
              send({
                type: 'mouse',
                event: 'up',
                ...at(e),
                button: BUTTON[e.button] ?? 'left',
                buttons: e.buttons,
                clickCount: e.detail || 1,
                modifiers: MOD(e),
              });
            }}
            onWheel={(e) => {
              if (!canInput) return;
              const k = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 600 : 1;
              send({ type: 'mouse', event: 'wheel', ...at(e), deltaX: e.deltaX * k, deltaY: e.deltaY * k, modifiers: MOD(e) });
            }}
            onContextMenu={(e) => e.preventDefault()}
          />
        </div>
        <textarea
          ref={keysRef}
          className="aiweb-keys"
          aria-label={tu('viewKeyboard')}
          autoCapitalize="off"
          autoComplete="off"
          spellCheck={false}
          onKeyDown={(e) => {
            if (!canInput || composingRef.current || isImeComposing(e) || e.key === 'Dead') return;
            if (isPrimaryMod(e) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'v') return;
            e.preventDefault();
            const macAltChar = isMacPlatform() && e.altKey && !e.ctrlKey && !e.metaKey;
            const printable = e.key.length === 1 && !e.ctrlKey && !e.metaKey && (!e.altKey || macAltChar);
            const text = printable ? e.key : e.key === 'Enter' ? '\r' : '';
            send({ type: 'key', event: 'down', key: e.key, code: e.code, keyCode: e.keyCode, text, modifiers: MOD(e), repeat: e.repeat });
          }}
          onKeyUp={(e) => {
            if (!canInput || composingRef.current || isImeComposing(e)) return;
            if (isPrimaryMod(e) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'v') return;
            e.preventDefault();
            send({ type: 'key', event: 'up', key: e.key, code: e.code, keyCode: e.keyCode, modifiers: MOD(e) });
          }}
          onCompositionStart={() => {
            composingRef.current = true;
          }}
          onCompositionEnd={(e) => {
            composingRef.current = false;
            if (canInput && e.data) send({ type: 'text', text: e.data });
            e.currentTarget.value = '';
          }}
          onInput={(e) => {
            const el = e.currentTarget;
            if (composingRef.current) return;
            if (canInput && el.value) send({ type: 'text', text: el.value });
            el.value = '';
          }}
          onPaste={(e) => {
            e.preventDefault();
            const text = e.clipboardData.getData('text/plain');
            if (canInput && text) send({ type: 'text', text });
          }}
        />
        {!(hasFrame && running) && (
          <div className="wp-empty aiweb-empty">
            {startupErr ? (
              <>
                <div className="wp-empty-title">{tb('cannotOpenThisAddress')}</div>
                <div className="muted small">{startupErr}</div>
                <div style={{ display: 'flex', gap: 8, marginTop: 8 }}>
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => {
                      setStartupErr('');
                      setRetryN((x) => x + 1);
                    }}
                  >
                    <Icon name="refresh" size={13} /> {tbs('retry')}
                  </button>
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => openSettings({ hostId, section: 'ai' })}
                  >
                    <Icon name="settings" size={13} /> {tbs('openHostBrowserSettings')}
                  </button>
                </div>
              </>
            ) : !connected ? (
              <div className="muted small">{tu('viewConnecting')}</div>
            ) : (
              <div className="muted small">
                <span className="spinner mini" /> {tu('viewWaitingFrame')}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
