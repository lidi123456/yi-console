import { useEffect, useRef } from 'react';
import { getT } from '../i18n';
import { hubCall } from '../transport';
import { errorToast, setState, useStore } from '../store';
import { StatusPopover } from './StatusPopover';

const t = getT('upgrade');

/** yi-agentd upgrade blocking modal: shown only while uploading / restarting / errored (the host is unreachable then) */
export function UpgradeOverlay() {
  const upgrades = useStore((s) => s.upgrades);
  const hosts = useStore((s) => s.hosts);
  const name = (id: string) => hosts.find((h) => h.config.id === id)?.config.name ?? id;
  const blocking = Object.entries(upgrades).filter(([, u]) => u.phase !== 'waiting');
  if (blocking.length === 0) return null;

  const dismiss = (id: string) =>
    setState((s) => {
      const upgrades = { ...s.upgrades };
      delete upgrades[id];
      return { upgrades };
    });
  const now = (id: string) => hubCall('hosts.upgrade', { id }).catch(errorToast);

  return (
    <div className="modal-bg upgrade-bg">
      <div className="modal upgrade-modal">
        <div className="modal-head">
          <h3>{t('upgradingYiAgentd')}</h3>
        </div>
        {blocking.map(([id, u]) => (
          <div key={id} className="upgrade-item">
            <div className="upgrade-host">{name(id)}</div>
            <div className={u.phase === 'error' ? 'error-text small' : 'muted small'}>{u.message}</div>
            {u.phase !== 'error' && (
              <div className="upgrade-bar">
                <div
                  className={`upgrade-fill ${u.progress == null ? 'indeterminate' : ''}`}
                  style={u.progress == null ? undefined : { width: `${Math.round(u.progress * 100)}%` }}
                />
              </div>
            )}
            {u.phase === 'error' && (
              <div className="upgrade-actions">
                <button className="btn small" onClick={() => dismiss(id)}>
                  {t('close')}
                </button>
                <button className="btn small primary" onClick={() => now(id)}>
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

/** Title-bar / mobile-bar status pill for hosts waiting for active turns to finish before upgrading yi-agentd */
export function DaemonUpgradePill({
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
  const upgrades = useStore((s) => s.upgrades);
  const hosts = useStore((s) => s.hosts);
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const name = (id: string) => hosts.find((h) => h.config.id === id)?.config.name ?? id;
  const waiting = Object.entries(upgrades).filter(([, u]) => u.phase === 'waiting');

  useEffect(() => {
    if (waiting.length === 0 && open) onClose();
  }, [waiting.length, open, onClose]);

  if (waiting.length === 0) return null;

  const now = (id: string) => {
    onClose();
    hubCall('hosts.upgrade', { id }).catch(errorToast);
  };

  const single = waiting.length === 1;
  const [firstId] = waiting[0];
  const label = single
    ? mobile
      ? t('pillWaitingShort')
      : t('pillHostWaiting', { name: name(firstId) })
    : mobile
      ? t('pillMultiWaitingShort', { count: waiting.length })
      : t('pillMultiWaiting', { count: waiting.length });
  const tip = waiting.map(([id, u]) => `${name(id)}${t('text')}${u.message}`).join('\n');

  return (
    <div ref={anchorRef} className="tb-pill-wrap">
      <button
        type="button"
        className={`tb-pill tb-pill-warn ${open ? 'open' : ''}`}
        role="status"
        aria-expanded={open}
        title={tip}
        onClick={onToggle}
      >
        <span className="tb-pill-dot warn" />
        <span className="tb-pill-text">{label}</span>
      </button>

      <StatusPopover open={open} anchorRef={anchorRef} onClose={onClose} className="tb-daemon-pop">
        <div className="tb-pop-head">
          <div className="tb-pop-title">
            <span className="tb-pill-dot warn" />
            <span>{t('waitingPopoverTitle')}</span>
          </div>
          <span className="tb-pop-meta">{t('waitingPopoverHint')}</span>
        </div>
        <div className="tb-daemon-list">
          {waiting.map(([id, u]) => (
            <div key={id} className="tb-host-row">
              <div className="grow min0">
                <div className="tb-host-name truncate">{name(id)}</div>
                <div className="tb-host-msg">{u.message}</div>
              </div>
              <button type="button" className="btn small" onClick={() => now(id)}>
                {t('upgradeNow')}
              </button>
            </div>
          ))}
        </div>
      </StatusPopover>
    </div>
  );
}
