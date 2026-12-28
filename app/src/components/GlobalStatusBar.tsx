import { useEffect, useState, useSyncExternalStore } from 'react';
import {
  getNotesStatusBar,
  getSessionStatusBar,
  subscribeNotesStatusBar,
  subscribeSessionStatusBar,
} from '../globalStatusBarState';
import { getT, useLang } from '../i18n';
import { getKeepAwakeMode, isSettingsView, useStore, type KeepAwakeMode } from '../store';
import { isTauri } from '../transport';
import {
  derivePinnedFlags,
  formatClientVersion,
  formatNotesPath,
  formatUsageSummary,
  resolveAuthMenuAnchor,
  resolveWorkspaceLabelSpec,
  type WorkspaceLabelSpec,
} from './globalStatusBarHelpers';
import { Icon } from './Icon';
import { StatusLine } from './StatusLine';
import { TermTools } from './TermTools';

const t = getT('statusLine');
const ts = getT('sessionView');
const tp = getT('prefsView');
const tSidebar = getT('sidebar');
const tSearch = getT('searchView');

const MOBILE_MQ = '(max-width: 760px)';

function useIsMobileViewport(): boolean {
  const [narrow, setNarrow] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia(MOBILE_MQ).matches
      : false,
  );
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia(MOBILE_MQ);
    const sync = () => setNarrow(mq.matches);
    sync();
    mq.addEventListener('change', sync);
    return () => mq.removeEventListener('change', sync);
  }, []);
  return narrow;
}

function keepAwakeLabel(mode: KeepAwakeMode): string {
  if (mode === 'on') return tp('keepAwakeModeOn');
  if (mode === 'off') return tp('keepAwakeModeOff');
  return tp('keepAwakeModeAgent');
}

function renderWorkspaceLabel(spec: WorkspaceLabelSpec | null): string {
  if (!spec) return '';
  if (spec.ns === 'statusLine') {
    if (spec.key === 'newSessionWorkspace') return t('newSessionWorkspace');
    if (spec.key === 'filesWorkspace') return t('filesWorkspace');
    return t('settingsWorkspace');
  }
  if (spec.ns === 'sidebar') {
    if (spec.key === 'sessionHistory') return tSidebar('sessionHistory');
    if (spec.key === 'usageStats') return tSidebar('usageStats');
    if (spec.key === 'portForwarding') return tSidebar('portForwarding');
    if (spec.key === 'memory') return tSidebar('memory');
    return tSidebar('botsWorkspace');
  }
  if (spec.ns === 'searchView') return tSearch('searchMessages');
  return tp('managePlugins');
}

/**
 * Full-window 32px desktop status bar pinned to the bottom of the application frame.
 * Returns null on mobile viewports (<= 760px) so mobile keeps inline StatusLine without duplicate polling.
 */
export function GlobalStatusBar() {
  useLang();
  const isMobileViewport = useIsMobileViewport();
  const view = useStore((s) => s.view);
  const hosts = useStore((s) => s.hosts);
  const sessionBridge = useSyncExternalStore(subscribeSessionStatusBar, getSessionStatusBar, getSessionStatusBar);
  const notesBridge = useSyncExternalStore(subscribeNotesStatusBar, getNotesStatusBar, getNotesStatusBar);
  const [awakeMode, setAwakeMode] = useState<KeepAwakeMode>(getKeepAwakeMode);

  useEffect(() => {
    if (typeof window === 'undefined') return;
    const onAwake = () => setAwakeMode(getKeepAwakeMode());
    window.addEventListener('yi-console:keep-awake-changed', onAwake);
    return () => window.removeEventListener('yi-console:keep-awake-changed', onAwake);
  }, []);

  if (isMobileViewport) return null;

  const totalHosts = hosts.length;
  const connectedHosts = hosts.filter((h) => h.status.status === 'connected').length;
  const hostsOnlineText = t('hostsOnline', { connected: connectedHosts, total: totalHosts });
  const hostsDotClass = connectedHosts > 0 ? 'ok' : 'off';

  // A. Active Session view matched with the currently registered SessionStatusBarBridge
  const activeSession =
    view.kind === 'session' &&
    sessionBridge &&
    sessionBridge.hostId === view.hostId &&
    sessionBridge.sessionId === view.sessionId
      ? sessionBridge
      : null;

  if (activeSession) {
    const {
      hostId,
      hostName,
      hostConnected,
      info,
      events,
      canSwitchAuth,
      activeAccountLabel,
      branch,
      cwdShort,
      isTerminalMode,
      isFilesOnly,
      isBrowserOnly,
      browserMeta,
      onOpenAuthMenu,
      onOpenWorktreeMenu,
      onOpenUsage,
      onCopyPath,
    } = activeSession;

    const hostDotClass = hostConnected ? 'ok' : 'off';
    const hostChip = (
      <span className="gsb-item gsb-host" title={hostName}>
        <span className={`gsb-dot ${hostDotClass}`} aria-hidden="true" />
        <span className="gsb-text">{hostName}</span>
      </span>
    );

    const dirElement = cwdShort ? (
      onCopyPath ? (
        <button
          type="button"
          className="gsb-btn gsb-dir"
          title={ts('copyPathTip', { path: info.cwd })}
          onClick={onCopyPath}
        >
          <Icon name="folder" size={13} />
          <span className="gsb-text">{cwdShort}</span>
        </button>
      ) : (
        <span className="gsb-item gsb-dir" title={info.cwd}>
          <Icon name="folder" size={13} />
          <span className="gsb-text">{cwdShort}</span>
        </span>
      )
    ) : null;

    // A2. Files-only session
    if (isFilesOnly) {
      return (
        <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
          <div className="gsb-left">
            {hostChip}
            {dirElement && (
              <>
                <span className="gsb-sep" aria-hidden="true" />
                {dirElement}
              </>
            )}
          </div>
          <div className="gsb-center" />
          <div className="gsb-right">
            <span className="gsb-item">
              <span className="gsb-text">{t('filesWorkspace')}</span>
            </span>
          </div>
        </footer>
      );
    }

    // A3. Browser-only session
    if (isBrowserOnly) {
      return (
        <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
          <div className="gsb-left">
            {hostChip}
            {browserMeta && (
              <>
                <span className="gsb-sep" aria-hidden="true" />
                <span className="gsb-item gsb-browser-profile" title={browserMeta.profileName}>
                  <span className={`bs-dot bs-bg-${browserMeta.color || 'blue'}`} aria-hidden="true" />
                  <span className="gsb-text">{browserMeta.profileName}</span>
                </span>
              </>
            )}
          </div>
          <div className="gsb-center" />
          <div className="gsb-right">
            {browserMeta && (
              <span className="gsb-item gsb-browser-engine" title={browserMeta.engineLabel}>
                <Icon name="globe" size={13} />
                <span className="gsb-text">{browserMeta.engineLabel}</span>
              </span>
            )}
          </div>
        </footer>
      );
    }

    // A4. Shell terminal session
    if (info.tool === 'shell') {
      const shellPinnedFlags = derivePinnedFlags(activeSession);
      return (
        <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
          <div className="gsb-left">
            {hostChip}
            {dirElement && (
              <>
                <span className="gsb-sep" aria-hidden="true" />
                {dirElement}
              </>
            )}
          </div>
          <div className="gsb-center">
            <StatusLine
              key={`${hostId}::${info.id}`}
              hostId={hostId}
              info={info}
              events={events}
              slotMode
              pinnedFlags={shellPinnedFlags}
            />
          </div>
          <div className="gsb-right">
            <TermTools />
            <span className="gsb-sep" aria-hidden="true" />
            <span className="gsb-item">
              <span className="gsb-text">{t('shellSession')}</span>
            </span>
          </div>
        </footer>
      );
    }

    // A1. AI Chat or AI Terminal session
    const pinnedFlags = derivePinnedFlags(activeSession);
    const usageSummary = formatUsageSummary(info, ts('usage'));

    return (
      <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
        <div className="gsb-left">
          {hostChip}
          {canSwitchAuth && onOpenAuthMenu && (
            <>
              <span className="gsb-sep" aria-hidden="true" />
              <button
                type="button"
                className="gsb-btn gsb-account"
                disabled={!hostConnected}
                title={ts('switchAccountTitle')}
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  onOpenAuthMenu(resolveAuthMenuAnchor({ clientX: e.clientX, clientY: e.clientY }, r));
                }}
              >
                <Icon name="key" size={13} />
                <span className="gsb-text">{activeAccountLabel || ts('defaultAccount')}</span>
              </button>
            </>
          )}
          {branch && (
            <>
              <span className="gsb-sep" aria-hidden="true" />
              {onOpenWorktreeMenu ? (
                <button
                  type="button"
                  className="gsb-btn gsb-branch"
                  title={branch}
                  onClick={(e) => onOpenWorktreeMenu(e.currentTarget)}
                >
                  <Icon name="git-branch" size={13} />
                  <span className="gsb-text">{branch}</span>
                  <Icon name="down" size={10} />
                </button>
              ) : (
                <span className="gsb-item gsb-branch" title={branch}>
                  <Icon name="git-branch" size={13} />
                  <span className="gsb-text">{branch}</span>
                </span>
              )}
            </>
          )}
          {dirElement && (
            <>
              <span className="gsb-sep" aria-hidden="true" />
              {dirElement}
            </>
          )}
        </div>
        <div className="gsb-center">
          <StatusLine
            key={`${hostId}::${info.id}`}
            hostId={hostId}
            info={info}
            events={events}
            slotMode
            pinnedFlags={pinnedFlags}
          />
        </div>
        <div className="gsb-right">
          {isTerminalMode && <TermTools />}
          {info.model && (
            <>
              {isTerminalMode && <span className="gsb-sep" aria-hidden="true" />}
              <span className="gsb-item gsb-model" title={info.model}>
                <span className="gsb-text">{info.model}</span>
              </span>
            </>
          )}
          {onOpenUsage && (
            <>
              {(isTerminalMode || info.model) && <span className="gsb-sep" aria-hidden="true" />}
              <button
                type="button"
                className="gsb-btn gsb-usage"
                title={ts('viewSessionUsageAndAccount')}
                onClick={onOpenUsage}
              >
                <Icon name="chart" size={13} />
                <span className="gsb-text">{usageSummary}</span>
              </button>
            </>
          )}
        </div>
      </footer>
    );
  }

  // Transient fallback while SessionView is mounting before publishing its bridge
  if (view.kind === 'session') {
    const fallbackHost = hosts.find((h) => h.config.id === view.hostId);
    return (
      <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
        <div className="gsb-left">
          {fallbackHost ? (
            <span className="gsb-item gsb-host" title={fallbackHost.config.name}>
              <span
                className={`gsb-dot ${fallbackHost.status.status === 'connected' ? 'ok' : 'off'}`}
                aria-hidden="true"
              />
              <span className="gsb-text">{fallbackHost.config.name}</span>
            </span>
          ) : (
            <span className="gsb-item gsb-hosts-summary">
              <span className={`gsb-dot ${hostsDotClass}`} aria-hidden="true" />
              <span className="gsb-text">{hostsOnlineText}</span>
            </span>
          )}
        </div>
        <div className="gsb-center" />
        <div className="gsb-right" />
      </footer>
    );
  }

  // B. Notes view
  if (view.kind === 'notes') {
    const notesPath = formatNotesPath(notesBridge, t('notesWorkspace'));
    return (
      <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
        <div className="gsb-left">
          <span className="gsb-item gsb-notes-path" title={notesPath}>
            <Icon name="note" size={13} />
            <span className="gsb-text">{notesPath}</span>
          </span>
        </div>
        <div className="gsb-center" />
        <div className="gsb-right">
          {notesBridge?.metaText && (
            <>
              <span className="gsb-item gsb-notes-meta" title={notesBridge.metaText}>
                <span className="gsb-text">{notesBridge.metaText}</span>
              </span>
              <span className="gsb-sep" aria-hidden="true" />
            </>
          )}
          <span className="gsb-item gsb-hosts-summary">
            <span className={`gsb-dot ${hostsDotClass}`} aria-hidden="true" />
            <span className="gsb-text">{hostsOnlineText}</span>
          </span>
        </div>
      </footer>
    );
  }

  // C. Overview / Home view
  if (view.kind === 'home') {
    const showKeepAwake = isTauri && awakeMode !== 'off';
    const localHost = hosts.find((h) => h.config.kind === 'local');
    const clientVersion =
      localHost?.status.clientVersion ?? hosts.find((h) => h.status.clientVersion)?.status.clientVersion ?? '';
    const formattedVersion = formatClientVersion(clientVersion);
    return (
      <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
        <div className="gsb-left">
          <span className="gsb-item gsb-hosts-summary">
            <span className={`gsb-dot ${hostsDotClass}`} aria-hidden="true" />
            <span className="gsb-text">{hostsOnlineText}</span>
          </span>
        </div>
        <div className="gsb-center" />
        <div className="gsb-right">
          {showKeepAwake && (
            <span className="gsb-item gsb-keep-awake">
              <Icon name="coffee" size={13} />
              <span className="gsb-text">{t('keepAwakeMode', { mode: keepAwakeLabel(awakeMode) })}</span>
            </span>
          )}
          {formattedVersion && (
            <>
              {showKeepAwake && <span className="gsb-sep" aria-hidden="true" />}
              <span className="gsb-item gsb-version" title={clientVersion}>
                <span className="gsb-text">{formattedVersion}</span>
              </span>
            </>
          )}
        </div>
      </footer>
    );
  }

  // D. New Session, Settings, and dedicated workspace views (history, stats, ports, memory, search, bots, connectors, files)
  const workspaceSpec: WorkspaceLabelSpec | null = isSettingsView(view)
    ? { ns: 'statusLine', key: 'settingsWorkspace' }
    : resolveWorkspaceLabelSpec(view.kind);
  const workspaceLabel = renderWorkspaceLabel(workspaceSpec);

  return (
    <footer className="global-statusbar" role="contentinfo" aria-label={t('globalBarAria')}>
      <div className="gsb-left">
        <span className="gsb-item gsb-hosts-summary">
          <span className={`gsb-dot ${hostsDotClass}`} aria-hidden="true" />
          <span className="gsb-text">{hostsOnlineText}</span>
        </span>
      </div>
      <div className="gsb-center" />
      <div className="gsb-right">
        {workspaceLabel && (
          <span className="gsb-item">
            <span className="gsb-text">{workspaceLabel}</span>
          </span>
        )}
      </div>
    </footer>
  );
}
