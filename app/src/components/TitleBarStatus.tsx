import { useCallback, useEffect, useMemo, useState } from 'react';
import { useBots } from '../bots';
import { needsYouCount } from '../botPending';
import { getT, useLang } from '../i18n';
import { countAttentionSessions, useNow } from '../overview';
import { navigate, useStore } from '../store';
import { isDismissed, updateSupported, useUpdate } from '../update';
import { lsSet } from '../util';
import {
  hasDaemonUpgradePill,
  isAppUpdatePillVisible,
  resolveAttnOverviewMode,
  resolveTitleBarCompaction,
  type TitleBarCompaction,
  type TitleBarCompactionInput,
} from '../titleBarHelpers';
import { AppUpdatePill } from './AppUpdate';
import { DaemonUpgradePill } from './Upgrade';

export { resolveTitleBarCompaction, type TitleBarCompaction, type TitleBarCompactionInput };

const t = getT('titleBar');

type OpenKind = 'daemon' | 'app' | null;

function useTitleBarViewportWidth(disabled?: boolean): number | undefined {
  const [bucketWidth, setBucketWidth] = useState<number | undefined>(() =>
    disabled || typeof window === 'undefined' ? undefined : window.innerWidth,
  );

  useEffect(() => {
    if (disabled || typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq1360 = window.matchMedia('(max-width: 1359px)');
    const mq960 = window.matchMedia('(max-width: 959px)');
    const sync = () => {
      if (mq960.matches) setBucketWidth(900);
      else if (mq1360.matches) setBucketWidth(1280);
      else setBucketWidth(1440);
    };
    sync();
    mq1360.addEventListener('change', sync);
    mq960.addEventListener('change', sync);
    return () => {
      mq1360.removeEventListener('change', sync);
      mq960.removeEventListener('change', sync);
    };
  }, [disabled]);

  return disabled ? undefined : bucketWidth;
}

/** Compact status cluster mounted in the desktop title bar and mobile top bar */
export function TitleBarStatus({ mobile }: { mobile?: boolean }) {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const upgrades = useStore((s) => s.upgrades);
  const view = useStore((s) => s.view);
  const botsByHost = useBots((s) => s.byHost);
  const update = useUpdate();
  const now = useNow(600_000, !mobile);
  const viewportWidth = useTitleBarViewportWidth(mobile);

  const [openKind, setOpenKind] = useState<OpenKind>(null);
  const [appClosedIn, setAppClosedIn] = useState<string | null>(null);
  const close = useCallback(() => setOpenKind(null), []);
  const openApp = useCallback(() => setOpenKind('app'), []);
  const toggleDaemon = useCallback(() => setOpenKind((k) => (k === 'daemon' ? null : 'daemon')), []);
  const toggleApp = useCallback(() => setOpenKind((k) => (k === 'app' ? null : 'app')), []);

  useEffect(() => {
    if (appClosedIn && appClosedIn !== update.phase) setAppClosedIn(null);
  }, [appClosedIn, update.phase]);

  const hostAttn = useMemo(() => {
    if (mobile) return 0;
    return countAttentionSessions(
      sessions,
      hosts.map((h) => h.config.id),
      now,
    );
  }, [mobile, sessions, hosts, now]);

  const botAttn = useMemo(() => {
    if (mobile) return 0;
    let n = 0;
    for (const bh of Object.values(botsByHost)) {
      for (const b of bh?.list ?? []) {
        if (needsYouCount(b) > 0 || b.state === 'error') n++;
      }
    }
    return n;
  }, [mobile, botsByHost]);

  const attnCount = hostAttn + botAttn;
  const showAttn = !mobile && attnCount > 0 && view.kind !== 'home';
  const hasDaemonPill = hasDaemonUpgradePill(upgrades);
  const hasAppPill = isAppUpdatePillVisible(update, {
    supported: updateSupported,
    dismissed: isDismissed(update.version),
    closedIn: appClosedIn,
  });

  const { compactAttn, compactPills } = resolveTitleBarCompaction({
    mobile,
    hasDaemonPill,
    hasAppPill,
    hasAttn: showAttn,
    viewportWidth,
  });

  return (
    <div className={`tb-status ${mobile ? 'tb-status-mobile' : ''}`}>
      {showAttn && (
        <button
          type="button"
          className={`tb-attn-btn ${compactAttn ? 'compact' : ''}`}
          title={t('pendingApprovalsTip', { count: attnCount })}
          aria-label={t('pendingApprovalsTip', { count: attnCount })}
          onClick={() => {
            const ovBotMode = resolveAttnOverviewMode(hostAttn, botAttn);
            if (ovBotMode !== null) {
              lsSet('yi-console-ov-bots', ovBotMode);
              window.dispatchEvent(new CustomEvent('yi-console:ov-mode', { detail: { byBot: ovBotMode } }));
            }
            navigate({ kind: 'home' });
          }}
        >
          <span className="tb-attn-dot" aria-hidden="true" />
          <span className="tb-attn-label">
            {compactAttn ? (attnCount > 99 ? '99+' : attnCount) : t('pendingApprovals', { count: attnCount })}
          </span>
        </button>
      )}
      <DaemonUpgradePill
        open={openKind === 'daemon'}
        onToggle={toggleDaemon}
        onClose={close}
        mobile={mobile}
        compact={compactPills}
      />
      <AppUpdatePill
        open={openKind === 'app'}
        onOpen={openApp}
        onToggle={toggleApp}
        onClose={close}
        mobile={mobile}
        compact={compactPills}
        closedIn={appClosedIn}
        onClosedInChange={setAppClosedIn}
      />
    </div>
  );
}
