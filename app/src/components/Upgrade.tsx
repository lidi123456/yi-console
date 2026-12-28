import { useCallback, useEffect, useRef } from 'react';
import { useBack } from '../back';
import { getT, trErr, useLang } from '../i18n';
import {
  backgroundHostUpgrade,
  cancelHostUpgrade,
  dismissHostUpgrade,
  foregroundHostUpgrade,
  triggerHostUpgrade,
  useStore,
} from '../store';
import { hasDaemonUpgradePill } from '../titleBarHelpers';
import { StatusPopover } from './StatusPopover';

export { hasDaemonUpgradePill };

const t = getT('upgrade');

/** yi-agentd upgrade modal: shown while uploading / restarting / errored unless collapsed into the title-bar pill */
export function UpgradeOverlay() {
  const upgrades = useStore((s) => s.upgrades);
  const hosts = useStore((s) => s.hosts);
  useLang();
  const name = (id: string) => hosts.find((h) => h.config.id === id)?.config.name ?? id;
  const blocking = Object.entries(upgrades).filter(([, u]) => u.phase !== 'waiting' && !u.background);

  const closeAll = useCallback(() => {
    for (const [id, u] of blocking) {
      if (u.phase === 'error') dismissHostUpgrade(id);
      else backgroundHostUpgrade(id);
    }
  }, [blocking]);

  useBack(blocking.length > 0, closeAll);

  useEffect(() => {
    if (blocking.length === 0) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        closeAll();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [blocking.length, closeAll]);

  if (blocking.length === 0) return null;

  return (
    <div className="modal-bg upgrade-bg">
      <div className="modal upgrade-modal" role="dialog" aria-modal="true" aria-label={t('upgradingYiAgentd')}>
        <div className="modal-head">
          <h3>{t('upgradingYiAgentd')}</h3>
        </div>
        {blocking.map(([id, u]) => (
          <div key={id} className="upgrade-item">
            <div className="upgrade-host">{name(id)}</div>
            <div className={u.phase === 'error' ? 'error-text small' : 'muted small'}>{trErr(u.message, u.detail)}</div>
            {u.phase !== 'error' && (
              <>
                <div className="upgrade-bar">
                  <div
                    className={`upgrade-fill ${u.progress == null ? 'indeterminate' : ''}`}
                    style={u.progress == null ? undefined : { width: `${Math.round(u.progress * 100)}%` }}
                  />
                </div>
                <div className="upgrade-actions">
                  <button type="button" className="btn small" onClick={() => cancelHostUpgrade(id)}>
                    {t('cancel')}
                  </button>
                  <button type="button" className="btn small" onClick={() => backgroundHostUpgrade(id)}>
                    {t('runInBackground')}
                  </button>
                </div>
              </>
            )}
            {u.phase === 'error' && (
              <div className="upgrade-actions">
                <button type="button" className="btn small" onClick={() => dismissHostUpgrade(id)}>
                  {t('close')}
                </button>
                <button type="button" className="btn small primary" onClick={() => triggerHostUpgrade(id)}>
                  {t('retry')}
                </button>
              </div>
            )}
          </div>
        ))}
        <div className="muted small upgrade-note">{t('temporarilyUnavailableDuringUpgradeIt')}</div>
      </div>
    </div>
  );
}

/** Title-bar / mobile-bar status pill for hosts waiting or backgrounded during yi-agentd upgrade */
export function DaemonUpgradePill({
  open,
  onToggle,
  onClose,
  mobile,
  compact,
}: {
  open: boolean;
  onToggle: () => void;
  onClose: () => void;
  mobile?: boolean;
  compact?: boolean;
}) {
  const upgrades = useStore((s) => s.upgrades);
  const hosts = useStore((s) => s.hosts);
  useLang();
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const name = (id: string) => hosts.find((h) => h.config.id === id)?.config.name ?? id;
  const items = Object.entries(upgrades).filter(([, u]) => u.phase === 'waiting' || Boolean(u.background));

  useEffect(() => {
    if (items.length === 0 && open) onClose();
  }, [items.length, open, onClose]);

  if (items.length === 0) return null;

  const now = (id: string) => {
    onClose();
    triggerHostUpgrade(id);
  };

  const showDetails = (id: string) => {
    onClose();
    foregroundHostUpgrade(id);
  };

  const errorItems = items.filter(([, u]) => u.phase === 'error');
  const activeItems = items.filter(([, u]) => u.phase === 'uploading' || u.phase === 'restarting');
  const hasError = errorItems.length > 0;
  const hasActive = activeItems.length > 0;
  const allWaiting = !hasError && !hasActive;

  const short = Boolean(mobile || compact);
  const isCompact = Boolean(compact && !mobile);

  let pillClass = 'tb-pill';
  let dotClass: 'warn' | 'err' | null = null;
  let label = '';
  let singleActivePct: number | null = null;

  if (hasError) {
    pillClass = 'tb-pill tb-pill-err';
    dotClass = 'err';
    label =
      errorItems.length === 1
        ? short
          ? t('pillErrorShort')
          : t('pillHostError', { name: name(errorItems[0][0]) })
        : short
          ? t('pillMultiErrorShort', { count: errorItems.length })
          : t('pillMultiError', { count: errorItems.length });
  } else if (hasActive) {
    pillClass = 'tb-pill';
    const singleActive = activeItems.length === 1;
    const [activeId, activeU] = activeItems[0];
    singleActivePct = singleActive && activeU.progress != null ? Math.round(activeU.progress * 100) : null;
    label = singleActive
      ? singleActivePct != null
        ? short
          ? t('pillUpgradingPctShort', { p: singleActivePct })
          : t('pillHostUpgradingPct', { name: name(activeId), p: singleActivePct })
        : short
          ? t('pillUpgradingShort')
          : t('pillHostUpgrading', { name: name(activeId) })
      : short
        ? t('pillMultiUpgradingShort', { count: activeItems.length })
        : t('pillMultiUpgrading', { count: activeItems.length });
  } else {
    pillClass = 'tb-pill tb-pill-warn';
    dotClass = 'warn';
    label =
      items.length === 1
        ? short
          ? t('pillWaitingShort')
          : t('pillHostWaiting', { name: name(items[0][0]) })
        : short
          ? t('pillMultiWaitingShort', { count: items.length })
          : t('pillMultiWaiting', { count: items.length });
  }

  const tip = items.map(([id, u]) => `${name(id)}${t('text')}${trErr(u.message, u.detail)}`).join('\n');

  return (
    <div ref={anchorRef} className="tb-pill-wrap">
      <button
        type="button"
        className={`${pillClass} ${isCompact ? 'is-compact' : ''} ${open ? 'open' : ''}`}
        role="status"
        aria-expanded={open}
        title={tip}
        onClick={onToggle}
      >
        {dotClass ? <span className={`tb-pill-dot ${dotClass}`} /> : <span className="spinner tb-pill-spin" aria-hidden="true" />}
        <span className="tb-pill-text">{label}</span>
        {!mobile && hasActive && !hasError && activeItems.length === 1 && (
          <span className="tb-pill-bar" aria-hidden="true">
            <span
              className={`tb-pill-bar-fill ${singleActivePct == null ? 'indeterminate' : ''}`}
              style={singleActivePct == null ? undefined : { width: `${singleActivePct}%` }}
            />
          </span>
        )}
      </button>

      <StatusPopover open={open} anchorRef={anchorRef} onClose={onClose} className="tb-daemon-pop">
        <div className="tb-pop-head">
          <div className="tb-pop-title">
            {dotClass ? <span className={`tb-pill-dot ${dotClass}`} /> : <span className="spinner tb-pill-spin" aria-hidden="true" />}
            <span>{allWaiting ? t('waitingPopoverTitle') : t('popoverTitle')}</span>
          </div>
          {allWaiting && <span className="tb-pop-meta">{t('waitingPopoverHint')}</span>}
        </div>
        <div className="tb-daemon-list">
          {items.map(([id, u]) => (
            <div key={id} className="tb-host-row">
              <div className="grow min0">
                <div className="tb-host-name truncate">{name(id)}</div>
                <div className={`tb-host-msg ${u.phase === 'error' ? 'error-text' : ''}`}>{trErr(u.message, u.detail)}</div>
                {(u.phase === 'uploading' || u.phase === 'restarting') && (
                  <div className="upgrade-bar tb-host-bar">
                    <div
                      className={`upgrade-fill ${u.progress == null ? 'indeterminate' : ''}`}
                      style={u.progress == null ? undefined : { width: `${Math.round(u.progress * 100)}%` }}
                    />
                  </div>
                )}
              </div>
              {u.phase === 'waiting' && (
                <button type="button" className="btn small" onClick={() => now(id)}>
                  {t('upgradeNow')}
                </button>
              )}
              {u.phase === 'error' && (
                <div className="tb-host-actions">
                  <button type="button" className="btn small" onClick={() => dismissHostUpgrade(id)}>
                    {t('close')}
                  </button>
                  <button type="button" className="btn small primary" onClick={() => now(id)}>
                    {t('retry')}
                  </button>
                </div>
              )}
              {(u.phase === 'uploading' || u.phase === 'restarting') && (
                <div className="tb-host-actions">
                  <button type="button" className="btn small" onClick={() => showDetails(id)}>
                    {t('showProgress')}
                  </button>
                  <button type="button" className="btn small" onClick={() => cancelHostUpgrade(id)}>
                    {t('cancel')}
                  </button>
                </div>
              )}
            </div>
          ))}
        </div>
      </StatusPopover>
    </div>
  );
}
