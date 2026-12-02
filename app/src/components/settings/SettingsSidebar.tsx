import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../../back';
import { getT, useLang } from '../../i18n';
import { countAttentionSessions } from '../../overview';
import {
  leaveSettings,
  openSettings,
  resolveSettingsView,
  setState,
  useStore,
  type HostEntry,
  type SettingsSection,
} from '../../store';
import { useUpdate } from '../../update';
import { lsGet, lsSet } from '../../util';
import { Icon } from '../Icon';
import { StatusPill } from './primitives';

const ts = getT('settingsSpace');
const tSide = getT('sidebar');
const APP_BRAND = 'Yi Console';

const SIDE_MIN = 244;
const SIDE_MAX = 420;
const clampSide = (w: number) => Math.min(SIDE_MAX, Math.max(SIDE_MIN, w));

interface NavDef {
  id: SettingsSection;
  group: 'device' | 'host';
  icon: string;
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
  { id: 'tools', group: 'host', icon: 'sparkles', labelKey: 'navTools', kwKey: 'searchKwTools' },
  { id: 'sessions', group: 'host', icon: 'terminal', labelKey: 'navSessions', kwKey: 'searchKwSessions' },
  { id: 'ai', group: 'host', icon: 'layers', labelKey: 'navAi', kwKey: 'searchKwAi' },
  { id: 'snippets', group: 'host', icon: 'list', labelKey: 'navSnippets', kwKey: 'searchKwSnippets' },
];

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

export function SettingsSidebar() {
  const [, lang] = useLang();
  const view = useStore((s) => s.view);
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const transport = useStore((s) => s.transport);
  const open = useStore((s) => s.sidebarOpen);
  const update = useUpdate();

  const resolved = useMemo(() => resolveSettingsView(view, hosts), [view, hosts]);
  const activeHost = hosts.find((h) => h.config.id === resolved.hostId) ?? hosts[0];
  const hostConnected = activeHost?.status.status === 'connected';
  const attn = useMemo(() => countAttentionSessions(sessions), [sessions]);

  const [query, setQuery] = useState('');
  const [popOpen, setPopOpen] = useState(false);
  const [popRect, setPopRect] = useState<{ left: number; top: number } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  const [sideW, setSideW] = useState(() => clampSide(lsGet<number>('side-w', SIDE_MIN)));

  useBack(open, () => setState({ sidebarOpen: false }));
  useBack(popOpen, () => setPopOpen(false));

  // Global keyboard shortcuts inside Settings Space: "/" focuses search, Escape leaves settings (when no input/modal is active)
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      const target = e.target as HTMLElement | null;
      const inField = !!target?.closest('input, textarea, select, [contenteditable="true"]');
      const hasModal = !!document.querySelector('.modal-bg, .ctx-menu, .menu, .palette-scrim, .lightbox');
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
  }, [popOpen]);

  // Close host switcher popover on outside click
  useEffect(() => {
    if (!popOpen) return;
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (popRef.current?.contains(target) || triggerRef.current?.contains(target)) return;
      setPopOpen(false);
    };
    window.addEventListener('mousedown', onDown);
    return () => window.removeEventListener('mousedown', onDown);
  }, [popOpen]);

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

  const dragSide = (e: React.PointerEvent) => {
    e.preventDefault();
    const x0 = e.clientX;
    const w0 = sideW;
    let w = w0;
    const move = (ev: PointerEvent) => {
      w = clampSide(w0 + ev.clientX - x0);
      setSideW(w);
    };
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
      document.body.classList.remove('resizing');
      lsSet('side-w', w);
    };
    document.body.classList.add('resizing');
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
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

  const localHost = hosts.find((h) => h.config.kind === 'local');
  const anyHostAlert = hosts.some((h) => h.status.status === 'error' || h.status.versionMismatch);

  return (
    <>
      <div className={`scrim ${open ? 'show' : ''}`} onClick={() => setState({ sidebarOpen: false })} />
      <aside className={`sidebar ss-sidebar ${open ? 'open' : ''}`} style={{ '--side-w': `${sideW}px` } as React.CSSProperties}>
        <div
          className="side-resizer hide-mobile"
          title={tSide('dragToResizeDoubleClick')}
          onPointerDown={dragSide}
          onDoubleClick={() => (setSideW(SIDE_MIN), lsSet('side-w', SIDE_MIN))}
        />

        <button type="button" className="ss-back-btn" onClick={leaveSettings}>
          <Icon name="back" size={14} />
          <span>{ts('backToSessions')}</span>
          {attn > 0 && (
            <span className="ss-back-attn">
              <span className="ss-dot ss-dot-warn" />
              {attn}
            </span>
          )}
        </button>

        <div className="ss-side-search">
          <Icon name="search" size={14} />
          <input
            ref={searchRef}
            value={query}
            placeholder={ts('searchPlaceholder')}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                setQuery('');
                (e.currentTarget as HTMLInputElement).blur();
              } else if (e.key === 'Enter' && searchHits.length > 0) {
                goSection(searchHits[0].id);
              }
            }}
          />
          {query && (
            <button type="button" className="icon-btn" onClick={() => setQuery('')}>
              <Icon name="x" size={12} />
            </button>
          )}
        </div>

        <div className="ss-side-scroll">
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
                  className={`ss-nav-btn ${resolved.section === item.id ? 'active' : ''}`}
                  onClick={() => goSection(item.id)}
                >
                  <Icon name={item.icon} size={15} />
                  <span className="grow truncate">{ts(item.labelKey)}</span>
                  {item.id === 'about' && update.phase === 'available' && (
                    <span className="ss-nav-end">
                      <StatusPill tone="ok">{ts('updateBadge')}</StatusPill>
                    </span>
                  )}
                </button>
              ))}

              <div className="ss-side-group">
                <span>{ts('groupHost')}</span>
                <button
                  type="button"
                  className="ss-add-btn"
                  title={ts('addHostTooltip')}
                  onClick={() => openSettings({ section: 'connect', hostId: activeHost?.config.id, addKind: 'ssh' })}
                >
                  <Icon name="plus" size={13} />
                </button>
              </div>

              <div className="ss-host-wrap">
                <button
                  ref={triggerRef}
                  type="button"
                  className="ss-host-trigger"
                  aria-expanded={popOpen}
                  aria-label={ts('switchHostAria')}
                  onClick={togglePop}
                >
                  <span className={`ss-dot ${hostDotClass(activeHost)}`} />
                  <span className="grow truncate">{activeHost?.config.name ?? ts('noHosts')}</span>
                  {activeHost && <span className="ss-host-tag">{hostKindTag(activeHost)}</span>}
                  <Icon name="down" size={13} />
                </button>
              </div>

              {SETTINGS_NAV.filter((x) => x.group === 'host').map((item) => {
                const needsConn = item.id !== 'connect' && !hostConnected;
                return (
                  <button
                    key={item.id}
                    type="button"
                    className={`ss-nav-btn ${resolved.section === item.id ? 'active' : ''} ${needsConn ? 'dimmed' : ''}`}
                    onClick={() => goSection(item.id)}
                  >
                    <Icon name={item.icon} size={15} />
                    <span className="grow truncate">{ts(item.labelKey)}</span>
                    {item.id === 'connect' && anyHostAlert && (
                      <span className="ss-nav-end">
                        <span className="ss-dot ss-dot-err" />
                      </span>
                    )}
                  </button>
                );
              })}
            </>
          )}
        </div>

        <div className="sidebar-foot">
          <div className="brand">
            <img src="/icon.svg" alt="" width={20} height={20} />
            <span className="truncate">{APP_BRAND}</span>
            {transport === 'closed' && <span className="pill pill-err">{tSide('offline')}</span>}
          </div>
          {localHost?.status.clientVersion && (
            <span className="small" style={{ color: 'var(--shell-muted)' }}>
              {localHost.status.clientVersion}
            </span>
          )}
        </div>
      </aside>

      {popOpen && popRect && (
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
        </div>
      )}
    </>
  );
}
