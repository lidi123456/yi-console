import { useCallback, useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { ensureNativeToCdpCookiesSynced, useBrowserProfiles } from '../browserProfiles';
import { getT, trErr } from '../i18n';
import { errorToast, useStore } from '../store';
import { rpc } from '../transport';
import type { SessionInfo } from '../types';
import { AI_PREFIX } from './AiBrowser';
import { openBrowserProfileModal } from './BrowserProfileModal';
import { Icon } from './Icon';
import { openMenu } from './Overlay';
import { openFileInPanel } from './SessionActions';

const t = getT('browserUse');
const tbs = getT('browserSession');

interface BrowserState {
  /** browserMissing / disabled / ready / paused */
  status: string;
  enabled: boolean;
  paused: boolean;
  browserPath?: string | null;
  running: boolean;
  version?: string | null;
  tabs?: { id: string; url: string; title: string; current: boolean }[] | null;
  dialog?: { kind: string; message: string } | null;
  profileId?: string | null;
  profileName?: string | null;
  profileColor?: string | null;
  defaultProfileId?: string | null;
  defaultProfileName?: string | null;
}

/** Composer switch for the AI browser (`yi_browser`): like ComputerUsePanel, only on / off */
export function BrowserUsePanel({ hostId, info, connected, revision }: { hostId: string; info: SessionInfo; connected: boolean; revision: number }) {
  const isLocal = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.config.kind === 'local');
  const { profiles, defaultProfile } = useBrowserProfiles(hostId, connected);
  const [open, setOpen] = useState(false);
  const [state, setState] = useState<BrowserState>();
  const [selectedProfile, setSelectedProfile] = useState<string>('ephemeral');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const dialog = useRef<HTMLElement>(null);
  useBack(open, () => setOpen(false));
  useEffect(() => {
    if (!open) return;
    const previous = document.activeElement as HTMLElement | null;
    dialog.current?.focus();
    return () => {
      if (previous?.isConnected) previous.focus();
    };
  }, [open]);
  const refresh = useCallback(async () => {
    if (!connected) return;
    try {
      setState(await rpc(hostId, 'browserUse.status', { sessionId: info.id }));
    } catch {
      setState(undefined);
    }
  }, [hostId, info.id, connected]);
  useEffect(() => {
    void refresh();
  }, [refresh, info.browserUse, info.browserProfileId, info.status, revision]);

  const enabled = !!state?.enabled || !!info.browserUse;
  const activeProfileId = state?.profileId !== undefined ? (state.profileId ?? '') : (info.browserProfileId ?? '');
  const activeProfileObj = activeProfileId ? profiles.find((p) => p.id === activeProfileId) : undefined;
  const activeProfileName = activeProfileObj?.name || state?.profileName || activeProfileId;

  useEffect(() => {
    if (enabled) {
      setSelectedProfile(activeProfileId || 'ephemeral');
    } else {
      setSelectedProfile(defaultProfile?.id || state?.defaultProfileId || 'ephemeral');
    }
  }, [enabled, activeProfileId, defaultProfile?.id, state?.defaultProfileId, open]);

  const change = async (action: string, extra?: Record<string, unknown>, closeOnDone = true) => {
    setBusy(true);
    setError('');
    try {
      const explicitPid = typeof extra?.profileId === 'string' ? extra.profileId : '';
      const targetPid =
        explicitPid ||
        (action === 'enable' ? defaultProfile?.id || state?.defaultProfileId || '' : '');
      if (isLocal && targetPid && targetPid !== 'ephemeral') {
        await ensureNativeToCdpCookiesSynced(hostId, true, targetPid);
      }
      setState(await rpc(hostId, 'session.browserUse', { sessionId: info.id, action, ...extra }));
      if (closeOnDone) setOpen(false);
    } catch (e) {
      setError(trErr(e));
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };
  const current = state?.tabs?.find((x) => x.current);
  const statusLabel = state?.paused ? t('paused') : state?.running ? t('browserRunning') : t('ready');
  const turn = info.status === 'running' || info.status === 'waiting-permission';
  const openLive = () => openFileInPanel(hostId, info.id, `${AI_PREFIX}${info.id}`);
  const longPressTimerRef = useRef<number | null>(null);
  const longPressOriginRef = useRef<{ x: number; y: number } | null>(null);
  const longPressFiredRef = useRef(false);
  const clearLongPress = () => {
    longPressOriginRef.current = null;
    if (longPressTimerRef.current !== null) {
      window.clearTimeout(longPressTimerRef.current);
      longPressTimerRef.current = null;
    }
  };
  useEffect(() => () => clearLongPress(), []);
  const openEnabledMenu = (pos: { clientX: number; clientY: number }) => {
    openMenu(pos, [
      { label: t('openLiveView'), icon: 'eye', run: openLive },
      {
        label: t('browserStatusSettings'),
        icon: 'settings',
        run: () => {
          setOpen(true);
          void refresh();
        },
      },
      '-',
      {
        label: t('ephemeralProfileOption'),
        icon: 'globe',
        active: !activeProfileId,
        disabled: busy || !connected,
        run: () => void change('setProfile', { profileId: 'ephemeral' }, false),
      },
      ...profiles.map((p) => ({
        label: p.isDefault ? tbs('profileOptionDefault', { name: p.name }) : p.name,
        icon: 'layers',
        active: activeProfileId === p.id,
        disabled: busy || !connected,
        run: () => void change('setProfile', { profileId: p.id }, false),
      })),
      {
        label: tbs('manageContainersMenu'),
        icon: 'layers',
        run: () => openBrowserProfileModal(hostId),
      },
      '-',
      {
        label: t('disable'),
        icon: 'power',
        danger: true,
        disabled: busy || !connected,
        run: () => void change('stop'),
      },
    ]);
  };
  return (
    <>
      <div className="computer-use-bar">
        <button
          className={`tool-chip computer-use-btn ${enabled ? 'active' : ''}`}
          aria-pressed={enabled}
          disabled={!connected}
          aria-label={t('title')}
          title={
            enabled
              ? [
                  activeProfileName,
                  current?.url ? t('activeTitle', { url: current.url, status: statusLabel }) : statusLabel,
                  t('clickToOpenLiveHint'),
                ]
                  .filter(Boolean)
                  .join(' · ')
              : t('title')
          }
          onPointerDown={(e) => {
            if (!enabled || e.pointerType !== 'touch') return;
            longPressFiredRef.current = false;
            clearLongPress();
            const coords = { clientX: e.clientX, clientY: e.clientY };
            longPressOriginRef.current = { x: e.clientX, y: e.clientY };
            longPressTimerRef.current = window.setTimeout(() => {
              longPressTimerRef.current = null;
              longPressOriginRef.current = null;
              longPressFiredRef.current = true;
              openEnabledMenu(coords);
            }, 450);
          }}
          onPointerUp={clearLongPress}
          onPointerCancel={clearLongPress}
          onPointerMove={(e) => {
            const origin = longPressOriginRef.current;
            if (!origin) return;
            if (Math.hypot(e.clientX - origin.x, e.clientY - origin.y) > 8) clearLongPress();
          }}
          onClick={() => {
            if (longPressFiredRef.current) {
              longPressFiredRef.current = false;
              return;
            }
            if (enabled) {
              openLive();
              return;
            }
            setOpen(true);
            void refresh();
          }}
          onContextMenu={(e) => {
            if (!enabled) return;
            e.preventDefault();
            openEnabledMenu({ clientX: e.clientX, clientY: e.clientY });
          }}
        >
          <Icon name="globe" size={15} />
        </button>
      </div>
      {open &&
        createPortal(
          <div className="modal-bg" onMouseDown={() => setOpen(false)}>
            <section
              ref={dialog}
              tabIndex={-1}
              className="modal computer-use-setup"
              role="dialog"
              aria-modal="true"
              aria-label={t('title')}
              onMouseDown={(e) => e.stopPropagation()}
              onKeyDown={(e) => {
                if (e.key === 'Escape') setOpen(false);
              }}
            >
              <div className="computer-use-heading">
                <strong>{t('title')}</strong>
                <button className="icon-btn" aria-label={t('close')} onClick={() => setOpen(false)}>
                  <Icon name="x" />
                </button>
              </div>
              <p className="muted">{t('description')}</p>
              {!state ? (
                <p role="status">{t('unavailable')}</p>
              ) : state.status === 'browserMissing' ? (
                <p role="status">{t('browserMissing')}</p>
              ) : (
                <>
                  <p className="muted small">{t('scope')}</p>
                  <div className="form" style={{ marginTop: 8, marginBottom: 8 }}>
                    <label>
                      <span className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                        <span>{t('profileLabel')}</span>
                        <button
                          type="button"
                          className="btn small"
                          onClick={() => openBrowserProfileModal(hostId)}
                        >
                          <Icon name="layers" size={12} /> {tbs('manageContainersTitle')}
                        </button>
                      </span>
                      <select
                        value={selectedProfile}
                        disabled={busy || !connected}
                        onChange={(e) => {
                          const nextVal = e.target.value;
                          setSelectedProfile(nextVal);
                          if (state.enabled) {
                            void change('setProfile', { profileId: nextVal }, false);
                          }
                        }}
                      >
                        <option value="ephemeral">{t('ephemeralProfileOption')}</option>
                        {profiles.map((p) => (
                          <option key={p.id} value={p.id}>
                            {p.isDefault ? tbs('profileOptionDefault', { name: p.name }) : p.name}
                          </option>
                        ))}
                      </select>
                    </label>
                    <p className="muted small">
                      {selectedProfile === 'ephemeral' ? t('ephemeralProfileHint') : t('namedProfileHint')}
                    </p>
                  </div>
                  {state.browserPath && <p className="muted small truncate" title={state.browserPath}>{t('browserPath', { path: state.browserPath })}</p>}
                  {state.enabled && state.running && (
                    <p className="small">{t('runningTabs', { version: state.version ?? '', count: state.tabs?.length ?? 0 })}</p>
                  )}
                  {state.enabled && current && <p className="muted small truncate" title={current.url}>{t('currentPage', { url: current.url })}</p>}
                  {state.enabled && state.dialog && <p className="small">{t('dialogWaiting', { kind: state.dialog.kind, message: state.dialog.message })}</p>}
                  {error && (
                    <p className="error-text" role="alert">
                      {error}
                    </p>
                  )}
                  <div className="dlg-actions">
                    <button className="btn" onClick={() => setOpen(false)}>
                      {state.enabled ? t('close') : t('cancel')}
                    </button>
                    {state.enabled ? (
                      <>
                        <button className="btn danger" disabled={busy || !connected} onClick={() => void change('stop')}>
                          {t('disable')}
                        </button>
                        <button
                          className="btn primary"
                          onClick={() => {
                            setOpen(false);
                            openLive();
                          }}
                        >
                          {t('openLiveView')}
                        </button>
                      </>
                    ) : (
                      <button
                        className="btn primary"
                        disabled={busy || turn}
                        onClick={() => void change('enable', { profileId: selectedProfile })}
                      >
                        {t('enable')}
                      </button>
                    )}
                  </div>
                  {!state.enabled && turn && <p className="muted small">{t('waitForTurn')}</p>}
                </>
              )}
            </section>
          </div>,
          document.body,
        )}
    </>
  );
}
