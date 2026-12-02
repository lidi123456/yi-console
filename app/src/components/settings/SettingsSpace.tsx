import { useMemo } from 'react';
import { getT, useLang } from '../../i18n';
import { openSettings, replaceView, resolveSettingsView, useStore } from '../../store';
import { Icon } from '../Icon';
import { AboutSection, AppearanceSection, NotifyNetworkSection } from './DeviceSections';
import { HostConnectSection } from './HostConnectSection';
import { HostAiSection, HostSessionsSection, HostSnippetsStatusSection } from './HostDaemonSections';
import { HostToolsSection } from './HostToolsSection';
import { SETTINGS_NAV } from './SettingsSidebar';
import { HostSettingsProvider, useHostSettingsState } from './useHostSettings';

const ts = getT('settingsSpace');

export function SettingsSpace() {
  useLang();
  const view = useStore((s) => s.view);
  const hosts = useStore((s) => s.hosts);
  const resolved = useMemo(() => resolveSettingsView(view, hosts), [view, hosts]);
  const activeHost = hosts.find((h) => h.config.id === resolved.hostId) ?? hosts[0];
  const hostId = activeHost?.config.id ?? '';
  const connected = activeHost?.status.status === 'connected';
  const hostSettings = useHostSettingsState(hostId, connected);

  const clearAdd = () => {
    if (resolved.addKind) {
      replaceView({ kind: 'settings', section: 'connect', hostId: hostId || undefined });
    }
  };

  return (
    <HostSettingsProvider value={hostSettings}>
      <div className="ss-space">
        <div className="ss-mobile-nav" role="navigation" aria-label={ts('openSectionsMenu')}>
          {SETTINGS_NAV.map((item) => (
            <button
              key={item.id}
              type="button"
              className={`ss-host-pill ${resolved.section === item.id ? 'active' : ''}`}
              onClick={() => openSettings({ section: item.id, hostId: hostId || undefined })}
            >
              <Icon name={item.icon} size={13} />
              <span>{ts(item.labelKey)}</span>
            </button>
          ))}
        </div>

        {resolved.section === 'appearance' && <AppearanceSection />}
        {resolved.section === 'notify' && <NotifyNetworkSection />}
        {resolved.section === 'about' && <AboutSection />}
        {resolved.section === 'connect' && (
          <HostConnectSection host={activeHost} addKind={resolved.addKind} onClearAdd={clearAdd} />
        )}
        {resolved.section === 'tools' && <HostToolsSection host={activeHost} />}
        {resolved.section === 'sessions' && <HostSessionsSection host={activeHost} />}
        {resolved.section === 'ai' && <HostAiSection host={activeHost} />}
        {resolved.section === 'snippets' && <HostSnippetsStatusSection host={activeHost} />}
      </div>
    </HostSettingsProvider>
  );
}
