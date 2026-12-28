import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../../back';
import { getT, useLang } from '../../i18n';
import { isImeComposing } from '../../keyboard';
import {
  isSettingsView,
  leaveSettings,
  openSettings,
  resolveSettingsView,
  useStore,
  type HostEntry,
  type SettingsSection,
} from '../../store';
import { useUpdate } from '../../update';
import { Icon, type IconName } from '../Icon';
import { StatusPill } from './primitives';

const ts = getT('settingsSpace');

interface NavDef {
  id: SettingsSection;
  group: 'device' | 'host';
  icon: IconName;
  labelKey:
    | 'navAppearance'
    | 'navNotify'
    | 'navAbout'
    | 'navConnect'
    | 'navTools'
    | 'navSessions'
    | 'navAi'
    | 'navSnippets';
  kwKey:
    | 'searchKwAppearance'
    | 'searchKwNotify'
    | 'searchKwAbout'
    | 'searchKwConnect'
    | 'searchKwTools'
    | 'searchKwSessions'
    | 'searchKwAi'
    | 'searchKwSnippets';
}

export const SETTINGS_NAV: NavDef[] = [
  { id: 'appearance', group: 'device', icon: 'eye', labelKey: 'navAppearance', kwKey: 'searchKwAppearance' },
  { id: 'notify', group: 'device', icon: 'bell', labelKey: 'navNotify', kwKey: 'searchKwNotify' },
  { id: 'about', group: 'device', icon: 'shield', labelKey: 'navAbout', kwKey: 'searchKwAbout' },
  { id: 'connect', group: 'host', icon: 'link', labelKey: 'navConnect', kwKey: 'searchKwConnect' },
  { id: 'tools', group: 'host', icon: 'cpu', labelKey: 'navTools', kwKey: 'searchKwTools' },
  { id: 'sessions', group: 'host', icon: 'terminal', labelKey: 'navSessions', kwKey: 'searchKwSessions' },
  { id: 'ai', group: 'host', icon: 'layers', labelKey: 'navAi', kwKey: 'searchKwAi' },
  { id: 'snippets', group: 'host', icon: 'list', labelKey: 'navSnippets', kwKey: 'searchKwSnippets' },
];

function hostIcon(kind?: string): IconName {
  return kind === 'local' ? 'laptop' : kind === 'relay' || kind === 'proxy' ? 'cloud' : 'server';
}

function hostKindTag(h: HostEntry): string {
  if (h.config.kind === 'local') return h.status.hello?.os ?? ts('hostKindLocal');
  if (h.config.kind === 'ssh') return ts('hostKindSsh');
  if (h.config.kind === 'relay') return ts('hostKindRelay');
  return ts('hostKindProxy');
}

function hostDotClass(h?: HostEntry): string {
  const s = h?.status.status;
  if (s === 'connected') return 'ss-dot-ok';
  if (s === 'error') return 'ss-dot-err';
  if (s === 'connecting') return 'ss-dot-warn';
  return '';
}

function hostSubText(h: HostEntry): string {
  if (h.status.status === 'error' && h.status.code?.startsWith('HOSTKEY')) return ts('hostSubNeedsKey');
  if (h.status.versionMismatch) return ts('hostSubNeedsUpgrade');
  if (h.config.kind === 'ssh') return `${h.config.ssh?.user ?? ''}@${h.config.ssh?.host ?? ''}`;
  if (h.config.kind === 'local') return h.status.hello ? `${h.status.hello.os}/${h.status.hello.arch}` : ts('hostKindLocal');
  return hostKindTag(h);
}

/** Settings navigation pane rendered inside the persistent Sidebar stack */
export function SettingsSidebarPane({ active, attn }: { active: boolean; attn: number }) {
  const [, lang] = useLang();
  // Return null outside Settings so normal session switches don't re-render the hidden pane
  const settingsView = useStore((s) => (isSettingsView(s.view) ? s.view : null));
  const hosts = useStore((s) => s.hosts);
  const update = useUpdate();

  // Keep the last active resolved section/host while sliding out so the highlight doesn't snap back to Appearance
  const lastResolvedRef = useRef<ReturnType<typeof resolveSettingsView> | null>(null);
  const resolved = useMemo(() => {
    if (active && settingsView) {
      const next = resolveSettingsView(settingsView, hosts);
      lastResolvedRef.current = next;
      return next;
    }
    return lastResolvedRef.current ?? resolveSettingsView({ kind: 'settings' }, hosts);
  }, [active, settingsView, hosts]);
  const activeHost = hosts.find((h) => h.config.id === resolved.hostId) ?? hosts[0];
  const hostConnected = activeHost?.status.status === 'connected';

  const [query, setQuery] = useState('');
  const [popOpen, setPopOpen] = useState(false);
  const [popRect, setPopRect] = useState<{ left: number; top: number } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);

  useBack(active && popOpen, () => setPopOpen(false));

  // Close the portalled popover immediately on exit, and defer clearing the search query
  // until after the 180ms slide-out completes so filtered results don't flash back mid-transition.
  const prevActiveRef = useRef(active);
  useEffect(() => {
    const prev = prevActiveRef.current;
    prevActiveRef.current = active;
    if (active) {
      if (!prev) setQuery('');
      return;
    }
    setPopOpen(false);
    const delay = window.matchMedia?.('(prefers-reduced-motion: reduce)').matches ? 0 : 200;
    const timer = window.setTimeout(() => setQuery(''), delay);
    return () => window.clearTimeout(timer);
  }, [active]);

  // Global keyboard shortcuts inside Settings Space: "/" focuses search, Escape closes popover or leaves settings
  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      const target = e.target as HTMLElement | null;
      const inField = !!target?.closest('input, textarea, select, [contenteditable="true"]');
      const hasModal = !!document.querySelector('.modal-bg, .ctx-menu, .menu, .palette-scrim, .lightbox, [data-agent-picker]');
      if (e.key === '/' && !inField && !hasModal && !e.ctrlKey && !e.metaKey && !e.altKey) {
        e.preventDefault();
        searchRef.current?.focus();
      } else if (e.key === 'Escape' && !hasModal) {
        if (popOpen) {
          e.preventDefault();
          setPopOpen(false);
        } else if (!inField) {
          e.preventDefault();
          leaveSettings();
        }
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [active, popOpen]);

  // Close host switcher popover on outside click
  useEffect(() => {
    if (!active || !popOpen) return;
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (popRef.current?.contains(target) || triggerRef.current?.contains(target)) return;
      setPopOpen(false);
    };
    window.addEventListener('mousedown', onDown);
    return () => window.removeEventListener('mousedown', onDown);
  }, [active, popOpen]);

  const togglePop = () => {
    if (popOpen) {
      setPopOpen(false);
      return;
    }
    const r = triggerRef.current?.getBoundingClientRect();
    if (r) {
      setPopRect({ left: Math.max(8, r.left), top: Math.min(window.innerHeight - 280, r.bottom + 6) });
    }
    setPopOpen(true);
  };

  const searchHits = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return [];
    const tokens = q.split(/\s+/).filter(Boolean);
    return SETTINGS_NAV.filter((item) => {
      const hay = `${ts(item.labelKey)} ${ts(item.kwKey)}`.toLowerCase();
      return tokens.every((tok) => hay.includes(tok));
    });
    // Include lang so translated keywords recompute on language switch
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [query, lang]);

  const goSection = (section: SettingsSection) => {
    openSettings({ section, hostId: activeHost?.config.id });
    setQuery('');
  };

  const pickHost = (hostId: string) => {
    setPopOpen(false);
    const nextHost = hosts.find((h) => h.config.id === hostId);
    const curSec = resolved.section;
    const nextSec: SettingsSection =
      curSec === 'appearance' || curSec === 'notify' || curSec === 'about'
        ? nextHost?.status.status === 'connected'
          ? 'sessions'
          : 'connect'
        : nextHost?.status.status !== 'connected'
          ? 'connect'
          : curSec;
    openSettings({ section: nextSec, hostId });
  };

  const anyHostAlert = hosts.some((h) => h.status.status === 'error' || h.status.versionMismatch);

  return (
    <>
      <div className="side-top">
        <button type="button" className="nav-item ss-back-btn" onClick={leaveSettings}>
          <Icon name="back" size={15} />
          <span className="nav-label">{ts('backToSessions')}</span>
          {attn > 0 && <span className="pill pill-attn nav-count">{attn}</span>}
        </button>
      </div>

      <div className="side-search ss-side-search">
        <Icon name="search" size={14} />
        <input
          ref={searchRef}
          value={query}
          placeholder={ts('searchPlaceholder')}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (isImeComposing(e)) return;
            if (e.key === 'Escape') {
              setQuery('');
              (e.currentTarget as HTMLInputElement).blur();
            } else if (e.key === 'Enter' && searchHits.length > 0) {
              goSection(searchHits[0].id);
            }
          }}
        />
        {query ? (
          <button type="button" className="icon-btn" onClick={() => setQuery('')}>
            <Icon name="x" size={13} />
          </button>
        ) : (
          <span className="kbd-btn hide-mobile" aria-hidden="true">
            /
          </span>
        )}
      </div>

      <div className="hosts-scroll ss-side-scroll">
        {query.trim() ? (
          <div className="ss-search-hits">
            {searchHits.length === 0 ? (
              <div className="ss-search-empty">{ts('searchEmpty')}</div>
            ) : (
              searchHits.map((item) => (
                <button key={item.id} type="button" className="ss-search-hit" onClick={() => goSection(item.id)}>
                  <span>{ts(item.labelKey)}</span>
                  <small>{item.group === 'device' ? ts('groupDevice') : activeHost?.config.name ?? ts('groupHost')}</small>
                </button>
              ))
            )}
          </div>
        ) : (
          <>
            <div className="ss-side-group first">{ts('groupDevice')}</div>
            {SETTINGS_NAV.filter((x) => x.group === 'device').map((item) => (
              <button
                key={item.id}
                type="button"
                className={`nav-item ss-nav-btn ${resolved.section === item.id ? 'active' : ''}`}
                onClick={() => goSection(item.id)}
              >
                <Icon name={item.icon} size={15} />
                <span className="nav-label">{ts(item.labelKey)}</span>
                {item.id === 'about' && (update.phase === 'available' || update.phase === 'ready') && (
                  <span className="ss-nav-end">
                    <StatusPill tone="ok">{ts('updateBadge')}</StatusPill>
                  </span>
                )}
              </button>
            ))}

            <div className="host-block ss-host-block">
              <div className={`host-head ss-host-head ${hostConnected ? '' : 'off'}`}>
                <button
                  ref={triggerRef}
                  type="button"
                  className={`host-name ss-host-trigger ${popOpen ? 'open' : ''}`}
                  aria-expanded={popOpen}
                  aria-label={ts('switchHostAria')}
                  onClick={togglePop}
                >
                  <span className="host-icon">
                    <Icon name={hostIcon(activeHost?.config.kind)} size={13} />
                    <span className={`dot dot-${activeHost?.status.status ?? 'disconnected'}`} />
                  </span>
                  <span className="truncate">{activeHost?.config.name ?? ts('noHosts')}</span>
                  {activeHost && <span className="ss-host-tag">{hostKindTag(activeHost)}</span>}
                  <span className="ss-host-down">
                    <Icon name="down" size={12} />
                  </span>
                </button>
                <button
                  type="button"
                  className="host-act"
                  title={ts('addHostTooltip')}
                  aria-label={ts('addHostTooltip')}
                  onClick={() => openSettings({ section: 'connect', hostId: activeHost?.config.id, addKind: 'ssh' })}
                >
                  <Icon name="plus" size={13} />
                </button>
              </div>

              {SETTINGS_NAV.filter((x) => x.group === 'host').map((item) => {
                const needsConn = item.id !== 'connect' && !hostConnected;
                return (
                  <button
                    key={item.id}
                    type="button"
                    className={`nav-item ss-nav-btn ${resolved.section === item.id ? 'active' : ''} ${needsConn ? 'dimmed' : ''}`}
                    onClick={() => goSection(item.id)}
                  >
                    <Icon name={item.icon} size={15} />
                    <span className="nav-label">{ts(item.labelKey)}</span>
                    {item.id === 'connect' && anyHostAlert && (
                      <span className="ss-nav-end">
                        <span className="ss-dot ss-dot-err" />
                      </span>
                    )}
                  </button>
                );
              })}
            </div>
          </>
        )}
      </div>

      {active &&
        popOpen &&
        popRect &&
        createPortal(
          <div ref={popRef} className="ss-host-pop" style={{ left: popRect.left, top: popRect.top }}>
            {hosts.map((h) => {
              const on = h.config.id === activeHost?.config.id;
              return (
                <button key={h.config.id} type="button" className={`ss-host-opt ${on ? 'active' : ''}`} onClick={() => pickHost(h.config.id)}>
                  <span className={`ss-dot ${hostDotClass(h)}`} />
                  <div className="grow min0">
                    <div className="truncate">{h.config.name}</div>
                    <div className="ss-host-opt-sub truncate">{hostSubText(h)}</div>
                  </div>
                  {h.status.status === 'error' ? (
                    <span className="ss-dot ss-dot-err" />
                  ) : h.status.versionMismatch ? (
                    <span className="ss-dot ss-dot-warn" />
                  ) : on ? (
                    <Icon name="check" size={14} />
                  ) : null}
                </button>
              );
            })}
            {hosts.length > 0 && <div className="ss-host-sep" />}
            <button
              type="button"
              className="ss-host-opt"
              onClick={() => {
                setPopOpen(false);
                openSettings({ section: 'connect', hostId: activeHost?.config.id, addKind: 'ssh' });
              }}
            >
              <Icon name="plus" size={14} />
              <span>{ts('addSshAction')}</span>
            </button>
            <button
              type="button"
              className="ss-host-opt"
              onClick={() => {
                setPopOpen(false);
                openSettings({ section: 'connect', hostId: activeHost?.config.id, addKind: 'relay' });
              }}
            >
              <Icon name="cloud" size={14} />
              <span>{ts('pairDeviceAction')}</span>
            </button>
          </div>,
          document.body,
        )}
    </>
  );
}
