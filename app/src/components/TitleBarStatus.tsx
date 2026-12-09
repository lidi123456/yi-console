import { useCallback, useState } from 'react';
import { AppUpdatePill } from './AppUpdate';
import { DaemonUpgradePill } from './Upgrade';

type OpenKind = 'daemon' | 'app' | null;

/** Compact status pills mounted in the desktop title bar and mobile top bar */
export function TitleBarStatus({ mobile }: { mobile?: boolean }) {
  const [openKind, setOpenKind] = useState<OpenKind>(null);
  const close = useCallback(() => setOpenKind(null), []);
  const openApp = useCallback(() => setOpenKind('app'), []);
  const toggleDaemon = useCallback(() => setOpenKind((k) => (k === 'daemon' ? null : 'daemon')), []);
  const toggleApp = useCallback(() => setOpenKind((k) => (k === 'app' ? null : 'app')), []);

  return (
    <div className={`tb-status ${mobile ? 'tb-status-mobile' : ''}`}>
      <DaemonUpgradePill open={openKind === 'daemon'} onToggle={toggleDaemon} onClose={close} mobile={mobile} />
      <AppUpdatePill open={openKind === 'app'} onOpen={openApp} onToggle={toggleApp} onClose={close} mobile={mobile} />
    </div>
  );
}
