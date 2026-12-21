import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import {
  ensureNativeToCdpCookiesSynced,
  getCachedBrowserProfiles,
  useBrowserProfiles,
} from '../browserProfiles';
import { getT, useLang } from '../i18n';
import { isImeComposing, isMacPlatform, isPrimaryMod } from '../keyboard';
import { errorToast, isLocalHostId, onBrowserView, sessionInfo, useStore } from '../store';
import { rpc } from '../transport';
import type { BrowserViewStatus } from '../types';
import { openBrowserProfileModal } from './BrowserProfileModal';
import { DesignModeOverlay, type DesignPickedElement, type DesignTrayItem } from './DesignModeOverlay';
import { Icon } from './Icon';
import { askText, openMenu } from './Overlay';

const t = getT('browserUse');
const tbs = getT('browserSession');

/** File panel tab of a session's AI browser: the live picture of the Chrome the AI drives on the session's host */
export const AI_PREFIX = 'aiweb:';
export const isAiTab = (tab: string) => tab.startsWith(AI_PREFIX);
export const aiTabSession = (tab: string) => tab.slice(AI_PREFIX.length);

/** Whether the AI is acting in a session's browser, for the tab bar (fed by the open live view) */
const busyMap = new Map<string, boolean>();
const busySubs = new Set<() => void>();
const viewOps = new Map<string, Promise<void>>();
/** Serialize attach/detach per session so older remote daemons cannot reorder rapid view lifecycle calls. */
function enqueueViewOp(key: string, fn: () => Promise<void>): Promise<void> {
  const prev = viewOps.get(key) ?? Promise.resolve();
  const next = prev.catch(() => {}).then(fn);
  viewOps.set(key, next);
  next.finally(() => {
    if (viewOps.get(key) === next) viewOps.delete(key);
  });
  return next;
}
function setAiBusy(key: string, v: boolean) {
  if ((busyMap.get(key) ?? false) === v) return;
  busyMap.set(key, v);
  for (const fn of busySubs) fn();
}
export function useAiBrowserBusy(hostId: string, sessionId: string): boolean {
  const [, bump] = useState(0);
  useEffect(() => {
    const fn = () => bump((n) => n + 1);
    busySubs.add(fn);
    return () => void busySubs.delete(fn);
  }, []);
  return busyMap.get(`${hostId}/${sessionId}`) ?? false;
}

/** Page size presets of the size menu: the largest size of that ratio in the panel */
const RATIOS: [number, number][] = [
  [16, 9],
  [4, 3],
  [1, 1],
  [9, 16],
];
/** Device presets known to the engine (`browser_set device`) */
const DEVICES = ['iPhone 15', 'iPhone SE', 'Pixel 8', 'Galaxy S23', 'iPad'];
const MIN_SIZE = 200;

/** Largest w×h of ratio rw:rh inside aw×ah */
export function ratioSize(rw: number, rh: number, aw: number, ah: number): [number, number] {
  const s = Math.min(aw / rw, ah / rh);
  return [Math.max(MIN_SIZE, Math.floor(rw * s)), Math.max(MIN_SIZE, Math.floor(rh * s))];
}

interface Meta {
  deviceWidth?: number;
  deviceHeight?: number;
}

/** Picture quality presets; null leaves the daemon's default for this connection (local: sharp, remote: light) */
const QUALITY: Record<string, { maxFps: number; maxWidth: number; quality: number }> = {
  low: { maxFps: 2, maxWidth: 640, quality: 40 },
  medium: { maxFps: 6, maxWidth: 960, quality: 55 },
  high: { maxFps: 20, maxWidth: 2560, quality: 80 },
};

const MOD = (e: { altKey: boolean; ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }) =>
  (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
const BUTTON = ['left', 'middle', 'right', 'back', 'forward'];

export function AiBrowserPane({ hostId, sessionId }: { hostId: string; sessionId: string }) {
  const [, lang] = useLang();
  const connected = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
  const isLocal = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.config.kind === 'local');
  const enabledInfo = useStore((s) => !!s.sessions[hostId]?.find((x) => x.id === sessionId)?.browserUse);
  const sessionProfileId = useStore((s) => s.sessions[hostId]?.find((x) => x.id === sessionId)?.browserProfileId ?? '');
  const sessionStatus = useStore((s) => s.sessions[hostId]?.find((x) => x.id === sessionId)?.status);
  const { profiles, defaultProfile } = useBrowserProfiles(hostId, connected);
  const [status, setStatus] = useState<BrowserViewStatus | null>(null);
  const [hasFrame, setHasFrame] = useState(false);
  const [visible, setVisible] = useState(() => document.visibilityState === 'visible');
  const [quality, setQuality] = useState<string | null>(null);
  const [address, setAddress] = useState('');
  const [editing, setEditing] = useState(false);
  const [busy, setBusy] = useState(false);
  const [promptText, setPromptText] = useState('');
  const [hasDisplay, setHasDisplay] = useState(false);
  const [designMode, setDesignMode] = useState(false);
  const [picked, setPicked] = useState<DesignPickedElement | null>(null);
  const [designTray, setDesignTray] = useState<DesignTrayItem[]>([]);
  const canvas = useRef<HTMLCanvasElement>(null);
  const box = useRef<HTMLDivElement>(null);
  const keys = useRef<HTMLTextAreaElement>(null);
  const meta = useRef<Meta>({});
  const composing = useRef(false);

  useEffect(() => {
    const on = () => setVisible(document.visibilityState === 'visible');
    document.addEventListener('visibilitychange', on);
    return () => document.removeEventListener('visibilitychange', on);
  }, []);

  // Size the canvas to fit the panel at the viewport's aspect ratio, so pointer positions map straight to the page
  const fit = () => {
    const c = canvas.current;
    const b = box.current;
    if (!c || !b || !c.width || !c.height) return;
    const s = Math.min(b.clientWidth / c.width, b.clientHeight / c.height);
    c.style.width = `${Math.floor(c.width * s)}px`;
    c.style.height = `${Math.floor(c.height * s)}px`;
  };
  useEffect(() => {
    const b = box.current;
    if (!b) return;
    const ro = new ResizeObserver(fit);
    ro.observe(b);
    return () => ro.disconnect();
  }, []);

  // Watch while the tab is on screen: frames and status come only to this connection
  const attached = connected && visible && enabledInfo;
  useEffect(() => {
    if (!attached) return;
    let alive = true;
    let drawing = false;
    let pending: { seq: number; data: string; metadata: Meta } | null = null;
    const draw = async () => {
      if (drawing || !pending) return;
      drawing = true;
      const f = pending;
      pending = null;
      try {
        const img = new Image();
        img.src = `data:image/jpeg;base64,${f.data}`;
        await img.decode();
        const c = canvas.current;
        if (alive && c) {
          if (c.width !== img.naturalWidth || c.height !== img.naturalHeight) {
            c.width = img.naturalWidth;
            c.height = img.naturalHeight;
            fit();
          }
          c.getContext('2d')?.drawImage(img, 0, 0);
          meta.current = f.metadata ?? {};
          setHasFrame(true);
        }
      } catch {
        // A frame that doesn't decode is skipped; the next one replaces it
      }
      // Drawn: the daemon may send the next frame now
      rpc(hostId, 'browser.view.ack', { sessionId, seq: f.seq }).catch(() => {});
      drawing = false;
      if (pending) void draw();
    };
    const off = onBrowserView((h, method, p) => {
      if (h !== hostId || p?.sessionId !== sessionId) return;
      if (method === 'browser.status') setStatus(p as BrowserViewStatus);
      else {
        pending = p;
        void draw();
      }
    });
    const viewKey = `${hostId}/${sessionId}`;
    void enqueueViewOp(viewKey, async () => {
      if (!alive) return;
      try {
        await rpc(hostId, 'browser.view.attach', { sessionId, ...(quality ? QUALITY[quality] : {}) });
      } catch (e) {
        if (alive) errorToast(e);
      }
    });
    rpc<{ hasDisplay?: boolean }>(hostId, 'browserUse.status', { sessionId })
      .then((r) => alive && setHasDisplay(!!r.hasDisplay))
      .catch(() => {});
    return () => {
      alive = false;
      off();
      void enqueueViewOp(viewKey, () => rpc(hostId, 'browser.view.detach', { sessionId }).catch(() => {}));
    };
  }, [attached, hostId, sessionId, quality]); // eslint-disable-line react-hooks/exhaustive-deps

  // Like Claude in Chrome: the page glows while the AI acts, and stays lit briefly between its steps
  const [glow, setGlow] = useState(false);
  const lastTool = useRef('');
  if (status?.busy) lastTool.current = status.busy;
  useEffect(() => {
    if (status?.busy && !status.paused) {
      setGlow(true);
      return;
    }
    const timer = setTimeout(() => setGlow(false), 1500);
    return () => clearTimeout(timer);
  }, [status?.busy, status?.paused]);
  useEffect(() => {
    setAiBusy(`${hostId}/${sessionId}`, glow);
    return () => setAiBusy(`${hostId}/${sessionId}`, false);
  }, [glow, hostId, sessionId]);
  const stop = () => rpc(hostId, 'session.interrupt', { sessionId }).catch(errorToast);

  useEffect(() => {
    if (!editing) setAddress(status?.url && status.url !== 'about:blank' ? status.url : '');
  }, [status?.url, editing]);

  const activeProfileId = status?.profileId !== undefined ? (status.profileId ?? '') : sessionProfileId;
  const activeProfile = useMemo(
    () => (activeProfileId ? profiles.find((p) => p.id === activeProfileId) : undefined),
    [profiles, activeProfileId],
  );

  const control = async (action: string, params: Record<string, unknown> = {}) => {
    setBusy(true);
    try {
      if ((action === 'start' || action === 'open') && isLocal && activeProfileId) {
        await ensureNativeToCdpCookiesSynced(hostId, true, activeProfileId);
      }
      await rpc(hostId, 'session.browserUse', { sessionId, action, ...params });
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const switchProfile = async (nextPid: string) => {
    if ((nextPid || '') === (activeProfileId || '') || busy) return;
    setBusy(true);
    try {
      if (nextPid && isLocal) {
        await ensureNativeToCdpCookiesSynced(hostId, true, nextPid);
      }
      await rpc(hostId, 'session.browserUse', {
        sessionId,
        action: 'setProfile',
        profileId: nextPid || 'ephemeral',
      });
      setHasFrame(false);
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const openProfileMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
      {
        label: t('ephemeralProfileOption'),
        icon: 'globe',
        active: !activeProfileId,
        run: () => void switchProfile(''),
      },
      ...(profiles.length > 0
        ? [
            '-' as const,
            ...profiles.map((p) => ({
              label: p.isDefault ? tbs('profileOptionDefault', { name: p.name }) : p.name,
              icon: 'layers',
              active: activeProfileId === p.id,
              run: () => void switchProfile(p.id),
            })),
          ]
        : []),
      '-',
      {
        label: tbs('manageContainersMenu'),
        icon: 'settings',
        run: () => openBrowserProfileModal(hostId),
      },
    ]);
  };

  // Input is sent in order, one batch in flight (AGENTS.md: ordered input is queued in the frontend)
  const queue = useRef<object[]>([]);
  const sending = useRef(false);
  const lastMove = useRef(0);
  const flush = async () => {
    if (sending.current || !queue.current.length) return;
    sending.current = true;
    const events = queue.current.splice(0);
    try {
      await rpc(hostId, 'browser.view.input', { sessionId, events });
    } catch (e) {
      errorToast(e);
    } finally {
      sending.current = false;
      if (queue.current.length) void flush();
    }
  };
  const send = (ev: object) => {
    queue.current.push(ev);
    void flush();
  };

  /** Viewport CSS pixels of a pointer position over the canvas */
  const at = (e: { clientX: number; clientY: number }) => {
    const c = canvas.current!;
    const r = c.getBoundingClientRect();
    const w = meta.current.deviceWidth || c.width;
    const h = meta.current.deviceHeight || c.height;
    return { x: Math.round(((e.clientX - r.left) / r.width) * w), y: Math.round(((e.clientY - r.top) / r.height) * h) };
  };
  const canInput = !!status?.running && hasFrame;
  // Touch: a drag scrolls, a tap clicks (the page sees a desktop mouse, like the AI's clicks)
  const touch = useRef<{ x: number; y: number; moved: boolean } | null>(null);
  const designModeRef = useRef(designMode);
  designModeRef.current = designMode;

  const toggleDesignMode = async (next?: boolean) => {
    const target = next ?? !designModeRef.current;
    setDesignMode(target);
    if (!target) setPicked(null);
    try {
      await rpc(hostId, 'browser.inspect.toggle', { sessionId, enabled: target });
    } catch (e) {
      if (target) {
        setDesignMode(false);
        errorToast(e);
      }
    }
  };

  useBack(designMode, () => void toggleDesignMode(false));

  useEffect(() => {
    if (!status?.running) return;
    const onKey = (e: KeyboardEvent) => {
      if (isPrimaryMod(e) && e.shiftKey && !e.altKey && e.key.toLowerCase() === 'c') {
        if (document.querySelector('.modal-bg, .dlg-bg, .palette-scrim')) return;
        e.preventDefault();
        void toggleDesignMode();
      } else if (e.key === 'Escape' && designModeRef.current) {
        e.preventDefault();
        void toggleDesignMode(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [status?.running, hostId, sessionId]);

  useEffect(
    () => () => {
      if (designModeRef.current) void rpc(hostId, 'browser.inspect.toggle', { sessionId, enabled: false }).catch(() => {});
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [],
  );

  const pointerHandlers = {
    onPointerDown: (e: React.PointerEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      if (designMode) {
        e.preventDefault();
        const pt = at(e);
        void rpc<DesignPickedElement>(hostId, 'browser.inspect.pick', { sessionId, x: pt.x, y: pt.y })
          .then((res) => setPicked(res))
          .catch(errorToast);
        return;
      }
      keys.current?.focus({ preventScroll: true });
      e.preventDefault();
      if (e.pointerType === 'touch') {
        touch.current = { x: e.clientX, y: e.clientY, moved: false };
        return;
      }
      e.currentTarget.setPointerCapture(e.pointerId);
      send({ type: 'mouse', event: 'down', ...at(e), button: BUTTON[e.button] ?? 'left', buttons: e.buttons, clickCount: e.detail || 1, modifiers: MOD(e) });
    },
    onPointerMove: (e: React.PointerEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      if (e.pointerType === 'touch') {
        const t0 = touch.current;
        if (!t0) return;
        const dx = t0.x - e.clientX;
        const dy = t0.y - e.clientY;
        if (!t0.moved && Math.hypot(dx, dy) < 8) return;
        const r = e.currentTarget.getBoundingClientRect();
        const scale = (meta.current.deviceWidth || e.currentTarget.width) / r.width;
        touch.current = { x: e.clientX, y: e.clientY, moved: true };
        send({ type: 'mouse', event: 'wheel', ...at(e), deltaX: dx * scale, deltaY: dy * scale });
        return;
      }
      // Hover matters (menus, tooltips) but not every pixel of it
      const now = performance.now();
      if (!e.buttons && now - lastMove.current < 50) return;
      lastMove.current = now;
      send({ type: 'mouse', event: 'move', ...at(e), buttons: e.buttons, modifiers: MOD(e) });
    },
    onPointerUp: (e: React.PointerEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      if (e.pointerType === 'touch') {
        const t0 = touch.current;
        touch.current = null;
        if (t0 && !t0.moved) {
          send({ type: 'mouse', event: 'down', ...at(e), button: 'left', buttons: 1, clickCount: 1 });
          send({ type: 'mouse', event: 'up', ...at(e), button: 'left', buttons: 0, clickCount: 1 });
        }
        return;
      }
      send({ type: 'mouse', event: 'up', ...at(e), button: BUTTON[e.button] ?? 'left', buttons: e.buttons, clickCount: e.detail || 1, modifiers: MOD(e) });
    },
    onWheel: (e: React.WheelEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      const k = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 600 : 1;
      send({ type: 'mouse', event: 'wheel', ...at(e), deltaX: e.deltaX * k, deltaY: e.deltaY * k, modifiers: MOD(e) });
    },
    onContextMenu: (e: React.MouseEvent) => e.preventDefault(),
  };
  // A hidden textarea takes the keyboard: plain keys go as key events, IME and pastes as committed text
  const keyHandlers = {
    onKeyDown: (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (!canInput || composing.current || isImeComposing(e) || e.key === 'Dead') return;
      if (isPrimaryMod(e) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'v') return;
      e.preventDefault();
      const macAltChar = isMacPlatform() && e.altKey && !e.ctrlKey && !e.metaKey;
      const printable = e.key.length === 1 && !e.ctrlKey && !e.metaKey && (!e.altKey || macAltChar);
      const text = printable ? e.key : e.key === 'Enter' ? '\r' : '';
      send({ type: 'key', event: 'down', key: e.key, code: e.code, keyCode: e.keyCode, text, modifiers: MOD(e), repeat: e.repeat });
    },
    onKeyUp: (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (!canInput || composing.current || isImeComposing(e)) return;
      if (isPrimaryMod(e) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'v') return;
      e.preventDefault();
      send({ type: 'key', event: 'up', key: e.key, code: e.code, keyCode: e.keyCode, modifiers: MOD(e) });
    },
    onCompositionStart: () => {
      composing.current = true;
    },
    onCompositionEnd: (e: React.CompositionEvent<HTMLTextAreaElement>) => {
      composing.current = false;
      if (canInput && e.data) send({ type: 'text', text: e.data });
      e.currentTarget.value = '';
    },
    // Text that arrives without key events (mobile keyboards, dictation)
    onInput: (e: React.FormEvent<HTMLTextAreaElement>) => {
      const el = e.currentTarget;
      if (composing.current) return;
      if (canInput && el.value) send({ type: 'text', text: el.value });
      el.value = '';
    },
    onPaste: (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
      e.preventDefault();
      const text = e.clipboardData.getData('text/plain');
      if (canInput && text) send({ type: 'text', text });
    },
  };

  const label = useMemo(() => {
    if (!status) return '';
    if (!status.enabled) return t('viewOff');
    if (status.paused) return t('viewPaused');
    if (status.busy || glow) return t('viewAiActing', { tool: (status.busy || lastTool.current).replace(/^browser_/, '') });
    if (!status.running) return t('viewNotStarted');
    if (!status.headless) return t('viewHeaded');
    return status.loading ? t('viewLoading') : t('viewIdle');
  }, [status, glow, lang]); // eslint-disable-line react-hooks/exhaustive-deps

  const turn = sessionStatus === 'running' || sessionStatus === 'waiting-permission';
  if (!enabledInfo)
    return (
      <div className="wb">
        <div className="wp-empty">
          <div className="wp-empty-title">{t('viewOffTitle')}</div>
          <div className="muted small">{t('viewOffHint')}</div>
          {defaultProfile && (
            <div className="muted small" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <span className={`bs-dot bs-bg-${defaultProfile.color || 'blue'}`} />
              <span>{t('defaultProfileReadyHint', { name: defaultProfile.name })}</span>
            </div>
          )}
          <button
            className="btn primary"
            disabled={busy || turn || !connected}
            onClick={() => {
              void (async () => {
                if (defaultProfile && isLocal) {
                  await ensureNativeToCdpCookiesSynced(hostId, true, defaultProfile.id);
                }
                await control('enable');
              })();
            }}
          >
            {t('enable')}
          </button>
          {turn && <div className="muted small">{t('waitForTurn')}</div>}
        </div>
      </div>
    );

  const tabs = status?.tabs ?? [];
  const tabMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.left, clientY: r.bottom + 4 },
      tabs.map((x) => ({ label: x.title || x.url, hint: x.id, active: x.current, run: () => void control('tab', { tab: x.id }) })),
    );
  };
  const qualityMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.right - 200, clientY: r.bottom + 4 },
      [
        { label: t('qualityAuto'), active: quality === null, run: () => setQuality(null) },
        { label: t('qualityLow'), active: quality === 'low', run: () => setQuality('low') },
        { label: t('qualityMedium'), active: quality === 'medium', run: () => setQuality('medium') },
        { label: t('qualityHigh'), active: quality === 'high', run: () => setQuality('high') },
      ],
    );
  };
  const sizeMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    const b = box.current;
    const aw = Math.max(MIN_SIZE, Math.floor(b?.clientWidth ?? 0));
    const ah = Math.max(MIN_SIZE, Math.floor(b?.clientHeight ?? 0));
    const cw = meta.current.deviceWidth ?? 0;
    const ch = meta.current.deviceHeight ?? 0;
    const device = status?.device ?? null;
    // Scrollbars may take a few pixels off the reported viewport
    const near = (w: number, h: number) => !device && Math.abs(cw - w) <= 20 && Math.abs(ch - h) <= 2;
    const size = (w: number, h: number) => void control('size', { width: w, height: h });
    openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, [
      { label: t('sizeFit'), hint: `${aw}×${ah}`, icon: 'fit', active: near(aw, ah), run: () => size(aw, ah) },
      ...RATIOS.map(([rw, rh]) => {
        const [w, h] = ratioSize(rw, rh, aw, ah);
        return { label: `${rw}:${rh}`, hint: `${w}×${h}`, active: near(w, h) && !near(aw, ah), run: () => size(w, h) };
      }),
      '-',
      ...DEVICES.map((d) => ({ label: d, active: device === d, run: () => void control('size', { device: d }) })),
      '-',
      {
        label: t('sizeCustom'),
        hint: cw && ch ? `${cw}×${ch}` : undefined,
        run: async () => {
          const v = await askText({ title: t('sizeCustomTitle'), value: cw && ch ? `${cw}x${ch}` : '1280x720', placeholder: '1280x720' });
          const m = v?.trim().match(/^(\d+)\s*[x×*, ]\s*(\d+)$/i);
          if (m) size(Number(m[1]), Number(m[2]));
        },
      },
      { label: t('sizeDefault'), run: () => void control('size') },
    ]);
  };
  const running = !!status?.running;
  const dialog = status?.dialog;
  return (
    <div className="wb aiweb">
      <div className="wb-bar">
        <button className="icon-btn" title={t('viewBack')} disabled={!running || busy} onClick={() => void control('back')}>
          <Icon name="back" size={14} />
        </button>
        <button className="icon-btn" title={t('viewForward')} disabled={!running || busy} onClick={() => void control('forward')}>
          <Icon name="forward" size={14} />
        </button>
        <button className="icon-btn" title={t('viewReload')} disabled={!running || busy} onClick={() => void control('reload')}>
          <Icon name="refresh" size={14} />
        </button>
        <button
          type="button"
          className="bs-pill"
          title={t('profilePickerTip')}
          disabled={busy || !connected}
          onClick={openProfileMenu}
        >
          {activeProfileId ? (
            <>
              <span className={`bs-dot bs-bg-${activeProfile?.color || status?.profileColor || 'blue'}`} />
              <span className="truncate">{activeProfile?.name || status?.profileName || activeProfileId}</span>
            </>
          ) : (
            <>
              <Icon name="globe" size={12} />
              <span className="truncate">{t('ephemeralProfileShort')}</span>
            </>
          )}
          <Icon name="down" size={11} />
        </button>
        <form
          className="wb-addr"
          onSubmit={(e) => {
            e.preventDefault();
            const v = address.trim();
            setEditing(false);
            (e.currentTarget.querySelector('input') as HTMLInputElement | null)?.blur();
            if (v) void control('open', { url: v });
          }}
        >
          {(status?.loading || status?.busy) && <span className="spinner" />}
          <input
            value={address}
            onChange={(e) => setAddress(e.target.value)}
            onFocus={(e) => {
              setEditing(true);
              e.target.select();
            }}
            onBlur={() => setEditing(false)}
            placeholder={t('viewAddress')}
            aria-label={t('viewAddress')}
            spellCheck={false}
          />
        </form>
        {tabs.length > 1 && (
          <button className="icon-btn aiweb-tabs" title={t('viewTabs', { count: tabs.length })} onClick={tabMenu}>
            {tabs.length}
          </button>
        )}
        <button
          type="button"
          className={`dm-toggle-pill ${designMode ? 'active' : ''}`}
          title={t('designModeToggleHint')}
          aria-pressed={designMode}
          disabled={!running || busy}
          onClick={() => void toggleDesignMode()}
        >
          <Icon name="target" size={13} />
          <span className="dm-toggle-label">{t('pickElementShort')}</span>
        </button>
        <button className="icon-btn" title={t('sizeMenu')} disabled={!running || busy} onClick={sizeMenu}>
          <Icon name="maximize" size={14} />
        </button>
        <button className="icon-btn" title={t('quality')} onClick={qualityMenu}>
          <Icon name="settings" size={14} />
        </button>
        {status?.paused ? (
          <button className="icon-btn" title={t('viewResume')} disabled={busy} onClick={() => void control('resume')}>
            <Icon name="play" size={14} />
          </button>
        ) : (
          <button className="icon-btn" title={t('viewPause')} disabled={busy} onClick={() => void control('pause')}>
            <Icon name="pause" size={14} />
          </button>
        )}
        {isLocal && hasDisplay && running && (
          <button
            className="icon-btn"
            title={status?.headless ? t('viewHeadedButton') : t('viewHeadlessButton')}
            disabled={busy}
            onClick={() => void control(status?.headless ? 'headed' : 'headless')}
          >
            <Icon name={status?.headless ? 'external' : 'minimize'} size={14} />
          </button>
        )}
        <button
          type="button"
          className="icon-btn"
          title={t('browserStatusSettings')}
          disabled={busy}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.right - 180, clientY: r.bottom + 4 }, [
              {
                label: status?.paused ? t('viewResume') : t('viewPause'),
                icon: status?.paused ? 'play' : 'pause',
                run: () => void control(status?.paused ? 'resume' : 'pause'),
              },
              '-',
              {
                label: t('disable'),
                icon: 'power',
                danger: true,
                run: () => void rpc(hostId, 'session.browserUse', { sessionId, action: 'stop' }).catch(errorToast),
              },
            ]);
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
      <div className={`aiweb-status ${status?.busy || glow ? 'acting' : ''} ${status?.paused ? 'paused' : ''}`} role="status">
        <span className="aiweb-dot" />
        <span className="truncate">{label}</span>
        {status?.frame && <span className="muted truncate">{t('viewInFrame', { frame: status.frame })}</span>}
        {status?.title && <span className="muted truncate aiweb-title">{status.title}</span>}
      </div>
      {dialog && (
        <div className="aiweb-dialog" role="alertdialog">
          <div>
            <strong>{t('viewDialog', { kind: dialog.kind })}</strong> {dialog.message}
          </div>
          {dialog.kind === 'prompt' && <input value={promptText} placeholder={dialog.defaultPrompt} onChange={(e) => setPromptText(e.target.value)} />}
          <div className="dlg-actions">
            <button className="btn" onClick={() => send({ type: 'dialog', accept: false })}>
              {t('viewDismiss')}
            </button>
            <button className="btn primary" onClick={() => send({ type: 'dialog', accept: true, ...(dialog.kind === 'prompt' ? { text: promptText || dialog.defaultPrompt } : {}) })}>
              {t('viewAccept')}
            </button>
          </div>
        </div>
      )}
      <div className="aiweb-body" ref={box}>
        <div className={`aiweb-stage ${hasFrame && running ? '' : 'hidden'} ${glow ? 'glow' : ''} ${designMode ? 'design-mode' : ''}`}>
          <canvas ref={canvas} className="aiweb-canvas" tabIndex={-1} aria-label={t('viewCanvas')} {...pointerHandlers} />
          {status?.pointer && hasFrame && <AiCursor p={status.pointer} w={meta.current.deviceWidth || canvas.current?.width || 1} h={meta.current.deviceHeight || canvas.current?.height || 1} />}
        </div>
        <DesignModeOverlay
          hostId={hostId}
          sessionId={sessionId}
          picked={picked}
          onDismissPicked={() => setPicked(null)}
          tray={designTray}
          onAddToTray={(item) => setDesignTray((cur) => [...cur, item])}
          onRemoveFromTray={(id) => setDesignTray((cur) => cur.filter((x) => x.id !== id))}
          onClearTray={() => setDesignTray([])}
          onSent={() => void toggleDesignMode(false)}
        />
        {/* Outside the stage so it shows while the first frame is still coming */}
        {glow && (
          <div className="aiweb-acting" role="status">
            <span className="aiweb-acting-dot" />
            <span>{t('viewActingBanner')}</span>
            <button className="aiweb-stop" title={t('viewStopHint')} onClick={() => void stop()}>
              <Icon name="stop" size={12} /> {t('viewStop')}
            </button>
          </div>
        )}
        <textarea ref={keys} className="aiweb-keys" aria-label={t('viewKeyboard')} autoCapitalize="off" autoComplete="off" spellCheck={false} {...keyHandlers} />
        {!(hasFrame && running) && (
          <div className="wp-empty aiweb-empty">
            {!connected || !status ? (
              <div className="muted small">{t('viewConnecting')}</div>
            ) : !running ? (
              <>
                <div className="wp-empty-title">{t('viewNotStartedTitle')}</div>
                <div className="muted small">{t('viewNotStartedHint')}</div>
                <button className="btn" disabled={busy} onClick={() => void control('start')}>
                  {t('viewStart')}
                </button>
              </>
            ) : (
              <div className="muted small">{t('viewWaitingFrame')}</div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}

/** The AI's mouse drawn over the picture (screencast frames carry no cursor); a ring pulses on each click */
function AiCursor({ p, w, h }: { p: { x: number; y: number; clicks: number }; w: number; h: number }) {
  const style = { left: `${(p.x / w) * 100}%`, top: `${(p.y / h) * 100}%` };
  return (
    <div className="aiweb-cursor" style={style} aria-hidden="true">
      {p.clicks > 0 && <span key={p.clicks} className="aiweb-click" />}
      <svg width="18" height="22" viewBox="0 0 18 22">
        <path d="M1 1 L1 17 L5.5 13 L8.5 20 L11.5 18.8 L8.6 12 L14.5 12 Z" fill="#ea580c" stroke="#fff" strokeWidth="1.5" strokeLinejoin="round" />
      </svg>
    </div>
  );
}

/** Open a URL in the session's AI browser, turning the browser on (or switching to the handed-off profile) first if needed */
export async function handToAiBrowser(hostId: string, sessionId: string, url: string, profileId?: string) {
  const info = sessionInfo(hostId, sessionId);
  const pid = (profileId ?? '').trim();
  if (isLocalHostId(hostId)) {
    const resolvedPid =
      pid ||
      (info?.browserUse ? (info.browserProfileId ?? '').trim() : '') ||
      (getCachedBrowserProfiles(hostId).find((p) => p.isDefault)?.id ?? '');
    if (resolvedPid) {
      await ensureNativeToCdpCookiesSynced(hostId, true, resolvedPid);
    }
  }
  if (!info?.browserUse) {
    await rpc(hostId, 'session.browserUse', {
      sessionId,
      action: 'enable',
      ...(pid ? { profileId: pid } : {}),
      url,
    });
    return;
  }
  if (pid && (info.browserProfileId ?? '') !== pid) {
    await rpc(hostId, 'session.browserUse', {
      sessionId,
      action: 'setProfile',
      profileId: pid,
      url,
    });
    return;
  }
  await rpc(hostId, 'session.browserUse', { sessionId, action: 'open', url });
}
