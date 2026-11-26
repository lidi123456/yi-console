import { getT } from '../i18n';
import {
  autoUpdateEnabled,
  checkUpdate,
  dismissUpdate,
  installUpdate,
  isDismissed,
  setAutoUpdate,
  updatePlatform,
  updateSupported,
  useUpdate,
  type UpdateState,
} from '../update';
import { fmtSize } from '../util';
import { useEffect, useRef, useState } from 'react';
import { Icon } from './Icon';
import { StatusPopover } from './StatusPopover';

const t = getT('appUpdate');

// App self-update UI: a compact status pill in the title bar / mobile bar with an anchored popover,
// and the "Updates" part of the About card in system settings. Logic is in app/src/update.ts.

function percent(u: UpdateState): number | null {
  return u.total ? Math.min(100, Math.round(((u.got ?? 0) / u.total) * 100)) : null;
}

function fmtVer(v?: string): string {
  if (!v) return '';
  return /^v/i.test(v) ? v : `v${v}`;
}

function progressText(u: UpdateState): string {
  const p = percent(u);
  return p != null ? t('downloadingUpdate', { p }) : t('downloadingUpdate2', { v: fmtSize(u.got ?? 0) });
}

function pillProgressText(u: UpdateState, mobile?: boolean): string {
  const p = percent(u);
  if (mobile) return p != null ? `${p}%` : fmtSize(u.got ?? 0);
  return p != null ? t('pillDownloadingPct', { p }) : t('pillDownloadingSize', { v: fmtSize(u.got ?? 0) });
}

function installingText(): string {
  return updatePlatform === 'android' ? t('confirmTheInstallInThe') : t('installingTheAppWillRestart');
}

const PERMISSION_TEXT = () => t('allowYiConsoleToInstall');

function Bar({ u }: { u: UpdateState }) {
  const p = percent(u);
  return (
    <div className="upgrade-bar">
      <div className={`upgrade-fill ${p == null ? 'indeterminate' : ''}`} style={p == null ? undefined : { width: `${p}%` }} />
    </div>
  );
}

/** Title-bar / mobile-bar self-update status pill with direct-action variant on available updates and an anchored details popover */
export function AppUpdatePill({
  open,
  onToggle,
  onClose,
  mobile,
}: {
  open: boolean;
  onToggle: () => void;
  onClose: () => void;
  mobile?: boolean;
}) {
  const u = useUpdate();
  const anchorRef = useRef<HTMLDivElement | null>(null);
  // "Close" hides the pill for the phase it was closed in (Android installer / permission, or install error)
  const [closedIn, setClosedIn] = useState<string | null>(null);

  useEffect(() => {
    if (closedIn && closedIn !== u.phase) setClosedIn(null);
  }, [closedIn, u.phase]);

  const show =
    updateSupported &&
    closedIn !== u.phase &&
    ((u.phase === 'available' && !isDismissed(u.version)) ||
      ['downloading', 'installing', 'permission', 'error'].includes(u.phase));

  useEffect(() => {
    if (!show && open) onClose();
  }, [show, open, onClose]);

  if (!show) return null;

  const ver = fmtVer(u.version);
  const p = percent(u);
  const installLabel = u.installable === false ? t('download') : t('updateNow');
  const sizeSummary =
    u.phase === 'downloading'
      ? u.total
        ? `${fmtSize(u.got ?? 0)} / ${fmtSize(u.total)}`
        : fmtSize(u.got ?? 0)
      : '';

  const handleInstall = () => {
    onClose();
    installUpdate();
  };

  const handleDismiss = () => {
    onClose();
    dismissUpdate();
  };

  const handleClosePhase = () => {
    onClose();
    setClosedIn(u.phase);
  };

  return (
    <div ref={anchorRef} className="tb-pill-wrap">
      {u.phase === 'available' && (
        <div
          className={`tb-pill tb-pill-ok tb-pill-split ${open ? 'open' : ''}`}
          role="status"
          title={t('yiConsoleIsAvailable', { version: u.version ?? '' })}
        >
          <button
            type="button"
            className="tb-pill-main"
            aria-expanded={open}
            onClick={onToggle}
          >
            <span className="tb-pill-dot ok" />
            <span className="tb-pill-ver">{ver}</span>
          </button>
          <button type="button" className="tb-pill-cta" onClick={handleInstall}>
            {installLabel}
          </button>
          <button type="button" className="tb-pill-x" title={t('later')} aria-label={t('later')} onClick={handleDismiss}>
            <Icon name="x" size={11} />
          </button>
        </div>
      )}

      {u.phase === 'downloading' && (
        <button
          type="button"
          className={`tb-pill tb-pill-dl ${open ? 'open' : ''}`}
          role="status"
          aria-expanded={open}
          title={progressText(u)}
          onClick={onToggle}
        >
          <span className="tb-pill-ico ok">
            <Icon name="arrow-down" size={12} />
          </span>
          <span className="tb-pill-text">{pillProgressText(u, mobile)}</span>
          {!mobile && (
            <span className="tb-pill-bar">
              <span
                className={`tb-pill-bar-fill ${p == null ? 'indeterminate' : ''}`}
                style={p == null ? undefined : { width: `${p}%` }}
              />
            </span>
          )}
        </button>
      )}

      {u.phase === 'installing' && (
        <button
          type="button"
          className={`tb-pill ${open ? 'open' : ''}`}
          role="status"
          aria-expanded={open}
          title={installingText()}
          onClick={onToggle}
        >
          <span className="spinner tb-pill-spin" />
          <span className="tb-pill-text">{t('pillInstalling')}</span>
        </button>
      )}

      {u.phase === 'permission' && (
        <button
          type="button"
          className={`tb-pill tb-pill-warn ${open ? 'open' : ''}`}
          role="status"
          aria-expanded={open}
          title={PERMISSION_TEXT()}
          onClick={onToggle}
        >
          <span className="tb-pill-dot warn" />
          <span className="tb-pill-text">{t('pillPermission')}</span>
        </button>
      )}

      {u.phase === 'error' && (
        <button
          type="button"
          className={`tb-pill tb-pill-err ${open ? 'open' : ''}`}
          role="status"
          aria-expanded={open}
          title={u.error || t('pillError')}
          onClick={onToggle}
        >
          <span className="tb-pill-dot err" />
          <span className="tb-pill-text">{t('pillError')}</span>
        </button>
      )}

      <StatusPopover open={open} anchorRef={anchorRef} onClose={onClose} className="tb-app-pop">
        {u.phase === 'available' && (
          <>
            <div className="tb-pop-head">
              <div className="tb-pop-title">
                <span>{t('popoverTitleAvailable')}</span>
                {ver && <span className="tb-pop-ver">{ver}</span>}
              </div>
              {u.current && <span className="tb-pop-meta">{t('currentVersion', { current: u.current })}</span>}
            </div>
            {u.notes && <div className="app-update-notes small">{u.notes}</div>}
            <div className="tb-pop-foot">
              <button type="button" className="btn small" onClick={handleDismiss}>
                {t('later')}
              </button>
              <button type="button" className="btn primary small" onClick={handleInstall}>
                {installLabel}
              </button>
            </div>
          </>
        )}

        {u.phase === 'downloading' && (
          <>
            <div className="tb-pop-head">
              <div className="tb-pop-title">
                <span>{t('popoverTitleDownloading')}</span>
                {ver && <span className="tb-pop-ver">{ver}</span>}
              </div>
              {sizeSummary && <span className="tb-pop-meta">{sizeSummary}</span>}
            </div>
            <Bar u={u} />
            {u.notes && <div className="app-update-notes small">{u.notes}</div>}
            <div className="tb-pop-hint muted small">
              {updatePlatform === 'android' ? t('openInstallerAfterDownload') : t('autoRestartAfterDownload')}
            </div>
          </>
        )}

        {u.phase === 'installing' && (
          <>
            <div className="tb-pop-head">
              <div className="tb-pop-title">
                <span className="spinner tb-pill-spin" />
                <span>{t('popoverTitleInstalling')}</span>
                {ver && <span className="tb-pop-ver">{ver}</span>}
              </div>
            </div>
            <div className="small muted tb-pop-msg">{installingText()}</div>
            {updatePlatform === 'android' && (
              <div className="tb-pop-foot">
                <button type="button" className="btn small" onClick={handleClosePhase}>
                  {t('close')}
                </button>
                <button type="button" className="btn primary small" onClick={handleInstall}>
                  {t('installAgain')}
                </button>
              </div>
            )}
          </>
        )}

        {u.phase === 'permission' && (
          <>
            <div className="tb-pop-head">
              <div className="tb-pop-title">
                <span className="tb-pill-dot warn" />
                <span>{t('popoverTitlePermission')}</span>
              </div>
            </div>
            <div className="small muted tb-pop-msg">{PERMISSION_TEXT()}</div>
            <div className="tb-pop-foot">
              <button type="button" className="btn small" onClick={handleClosePhase}>
                {t('close')}
              </button>
            </div>
          </>
        )}

        {u.phase === 'error' && (
          <>
            <div className="tb-pop-head">
              <div className="tb-pop-title">
                <span className="tb-pill-dot err" />
                <span>{t('popoverTitleError')}</span>
              </div>
            </div>
            {u.error && <div className="error-text small tb-pop-msg">{u.error}</div>}
            <div className="tb-pop-foot">
              <button type="button" className="btn small" onClick={handleClosePhase}>
                {t('close')}
              </button>
              <button type="button" className="btn primary small" onClick={handleInstall}>
                {t('retry')}
              </button>
            </div>
          </>
        )}
      </StatusPopover>
    </div>
  );
}

/** "Updates" section of the About card */
export function UpdateSection({ Switch }: { Switch: (p: { checked: boolean; onChange: (v: boolean) => void }) => React.ReactElement }) {
  const u = useUpdate();
  const [auto, setAuto] = useState(autoUpdateEnabled);
  if (!updateSupported) return null;
  const busy = ['checking', 'downloading', 'installing'].includes(u.phase);
  let status = '';
  if (u.phase === 'checking') status = t('checkingForUpdates');
  else if (u.phase === 'latest') status = t('youAreUpToDate', { current: u.current });
  else if (u.phase === 'available') status = t('newVersionAvailable', { version: u.version ?? '' });
  else if (u.phase === 'downloading') status = progressText(u);
  else if (u.phase === 'installing') status = installingText();
  else if (u.phase === 'permission') status = PERMISSION_TEXT();
  else if (u.current) status = t('currentVersion', { current: u.current });
  return (
    <div className="app-update-section">
      <div className="pref-row">
        <div className="grow min0">
          <div>{t('checkForUpdatesAutomatically')}</div>
          <div className="muted small">{t('atStartupAndEvery6')}</div>
        </div>
        <Switch
          checked={auto}
          onChange={(v) => {
            setAuto(v);
            setAutoUpdate(v);
          }}
        />
      </div>
      <div className="row app-update-row">
        <div className="grow min0 small">
          {status && <div className={u.phase === 'available' ? '' : 'muted'}>{status}</div>}
          {u.phase === 'error' && <div className="error-text">{u.error}</div>}
        </div>
        {u.phase === 'available' || (u.phase === 'installing' && updatePlatform === 'android') ? (
          <button className="btn primary small" onClick={() => installUpdate()}>
            {u.phase !== 'available' ? t('installAgain') : u.installable === false ? t('download') : t('updateNow')}
          </button>
        ) : (
          <button className="btn small" disabled={busy} onClick={() => checkUpdate()}>
            {t('checkForUpdates')}
          </button>
        )}
      </div>
      {u.phase === 'downloading' && <Bar u={u} />}
      {u.notes && ['available', 'downloading', 'installing'].includes(u.phase) && <div className="app-update-notes small">{u.notes}</div>}
    </div>
  );
}
