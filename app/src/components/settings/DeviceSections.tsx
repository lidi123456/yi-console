import { useEffect, useState } from 'react';
import { getAndroidBridge, hasAndroidBg } from '../../androidBridge';
import { isImeComposing, isMacPlatform } from '../../keyboard';
import { botsState, useBots } from '../../bots';
import {
  canZoom,
  CHAT_SIZES,
  EDITOR_SIZES,
  setFontPrefs,
  termFontFamily,
  useFontPrefs,
  zoomFactor,
  ZOOM_MAX,
  ZOOM_MIN,
} from '../../fontPrefs';
import { customHandoffTemplate, defaultHandoffTemplate, HANDOFF_VARS, setHandoffTemplate } from '../../handoff';
import { getLocaleResource, getT, setLangPref, trErr, useLang, type LangPref } from '../../i18n';
import {
  clearSessionCache,
  DEFAULT_BACKGROUND,
  DEFAULT_NOTIFY,
  DEFAULT_SESSION_CACHE,
  errorToast,
  getKeepAwakeMode,
  getRestoreLastView,
  getSessionCacheStats,
  historyTail,
  navigate,
  notifyPermission,
  saveClientSettings,
  SESSION_CACHE_LIMIT_OPTIONS,
  setHistoryTail,
  setKeepAwakeMode,
  setRestoreLastView,
  systemNotify,
  TAIL_OPTIONS,
  toast,
  useStore,
  type KeepAwakeMode,
} from '../../store';
import { isAppDark, setTheme, useTheme, type Theme } from '../../theme';
import { isTauri } from '../../transport';
import type { BackgroundPrefs, NotifyPrefs, SessionCacheStats } from '../../types';
import { UpdateSection } from '../AppUpdate';
import { Icon } from '../Icon';
import { askConfirm } from '../Overlay';
import { setSidePrefs, setSideSort, STALE_OPTIONS, useSidePrefs, type SideLayout, type SideSort } from '../Sidebar';
import { setTermPrefs, useTermPrefs, type TermScheme } from '../TerminalView';
import { Segmented, SettingPageHeader, SettingRow, SettingSection, Switch } from './primitives';

const tx = getT('prefsView');
const ts = getT('settingsSpace');
const th = getT('handoffCard');
const TERM_PREVIEW_DIR = 'yi-console';

/** Comma-separated font names, saved on blur or Enter so editors/terminals don't re-measure on every keystroke */
function FontInput({ value, example, onSave }: { value: string; example: string; onSave: (v: string) => void }) {
  const [v, setV] = useState(value);
  useEffect(() => setV(value), [value]);
  const save = () => {
    const next = v.trim();
    if (next !== value) onSave(next);
  };
  return (
    <input
      className="ss-inp ss-inp-md"
      value={v}
      spellCheck={false}
      placeholder={tx('fontPlaceholder', { example })}
      onChange={(e) => setV(e.target.value)}
      onBlur={save}
      onKeyDown={(e) => !isImeComposing(e) && e.key === 'Enter' && (e.currentTarget as HTMLInputElement).blur()}
    />
  );
}

function fmtCacheLimit(mb: number): string {
  return mb >= 1024 && mb % 1024 === 0 ? `${mb / 1024} GB` : `${mb} MB`;
}

function fmtCacheBytes(bytes: number): string {
  if (bytes <= 0) return '0 MB';
  if (bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  const mb = bytes / (1024 * 1024);
  if (mb >= 1024) return `${(mb / 1024).toFixed(2)} GB`;
  return `${mb.toFixed(mb >= 10 ? 1 : 2)} MB`;
}

export function AppearanceSection() {
  useLang();
  const [theme] = useTheme();
  const [lang] = useLang();
  const fp = useFontPrefs();
  const [tail, setTail] = useState(historyTail);
  const [restoreLast, setRestoreLast] = useState(getRestoreLastView);
  const [awakeMode, setAwakeMode] = useState<KeepAwakeMode>(getKeepAwakeMode);
  const client = useStore((s) => s.client);
  const cacheMaxMb = client?.sessionCache?.maxMb ?? DEFAULT_SESSION_CACHE.maxMb;
  const [cacheStats, setCacheStats] = useState<SessionCacheStats | null>(null);
  const [cacheBusy, setCacheBusy] = useState(false);
  const side = useSidePrefs();
  const term = useTermPrefs();
  const mod = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl';

  useEffect(() => {
    let alive = true;
    getSessionCacheStats()
      .then((st) => {
        if (alive) setCacheStats(st);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [cacheMaxMb]);

  const cacheLimitOptions = SESSION_CACHE_LIMIT_OPTIONS.includes(cacheMaxMb)
    ? SESSION_CACHE_LIMIT_OPTIONS
    : [...SESSION_CACHE_LIMIT_OPTIONS, cacheMaxMb].sort((a, b) => a - b);

  const saveCacheLimit = async (maxMb: number) => {
    setCacheBusy(true);
    try {
      await saveClientSettings({ sessionCache: { maxMb } });
      const st = await getSessionCacheStats();
      setCacheStats(st);
    } catch (e) {
      errorToast(e);
    } finally {
      setCacheBusy(false);
    }
  };

  const clearCache = async () => {
    if (!cacheStats || (cacheStats.sessionCount === 0 && cacheStats.totalBytes === 0)) return;
    const ok = await askConfirm({
      title: tx('clearSessionCacheConfirmTitle'),
      message: tx('clearSessionCacheConfirmMsg', {
        count: cacheStats.sessionCount,
        used: fmtCacheBytes(cacheStats.totalBytes),
      }),
      okText: tx('clearSessionCache'),
      danger: true,
    });
    if (!ok) return;
    setCacheBusy(true);
    try {
      const next = await clearSessionCache();
      setCacheStats(next);
      toast(tx('sessionCacheCleared'));
    } catch (e) {
      errorToast(e);
    } finally {
      setCacheBusy(false);
    }
  };

  const sizeOptions = (list: number[], def: string) => [
    <option key={0} value={0}>
      {tx('defaultSize', { size: def })}
    </option>,
    ...list.map((n) => (
      <option key={n} value={n}>
        {`${n}px`}
      </option>
    )),
  ];

  const termDark = term.scheme === 'dark' || (term.scheme === 'auto' && isAppDark());

  return (
    <div className="ss-page">
      <SettingPageHeader title={ts('navAppearance')} subtitle={ts('appearanceSubtitle')} />

      <SettingSection title={ts('sectionTheme')} first>
        <div className="ss-themes" role="radiogroup" aria-label={tx('theme')}>
          {(
            [
              ['auto', tx('system'), 'linear-gradient(#e6e6b6,#4a4616)', 'linear-gradient(90deg,#ffffff 50%,#131720 50%)', '#64748b', '#cbd5e1'],
              ['light', tx('light'), 'linear-gradient(#e6e6b6,#c4d0da)', '#ffffff', '#64748b', '#e2e8f0'],
              ['dark', tx('dark'), 'linear-gradient(#4a4616,#0a1423)', '#131720', '#60a5fa', '#252d3d'],
            ] as const
          ).map(([id, label, sideBg, cardBg, l1, l2]) => {
            const active = theme === id;
            return (
              <button
                key={id}
                type="button"
                role="radio"
                aria-checked={active}
                className={`ss-theme-opt ${active ? 'active' : ''}`}
                onClick={() => setTheme(id as Theme)}
              >
                <span className="ss-theme-pv">
                  <span className="ss-theme-s" style={{ background: sideBg }}>
                    <i style={{ width: '72%' }} />
                    <i style={{ width: '54%' }} />
                    <i style={{ width: '80%' }} />
                  </span>
                  <span className="ss-theme-c" style={{ background: cardBg }}>
                    <i style={{ width: '48%', background: l1 }} />
                    <i style={{ width: '88%', background: l2 }} />
                    <i style={{ width: '64%', background: l2 }} />
                  </span>
                  {active && (
                    <span className="ss-theme-chk">
                      <Icon name="check" size={11} />
                    </span>
                  )}
                </span>
                <span>{label}</span>
              </button>
            );
          })}
        </div>
        <SettingRow title={tx('language')} desc={tx('chooseTheDisplayLanguageFor')}>
          <Segmented<LangPref>
            value={lang}
            options={[
              ['auto', tx('system')],
              ['zh', getLocaleResource('zh', 'util', 'langNameZh')],
              ['en', 'English'],
            ]}
            onChange={setLangPref}
          />
        </SettingRow>
        {canZoom && (
          <SettingRow title={tx('uiZoom')} desc={tx('uiZoomDesc', { mod })}>
            <div className="ss-seg">
              <button type="button" disabled={fp.zoom <= ZOOM_MIN} onClick={() => setFontPrefs({ zoom: fp.zoom - 1 })} title={`${mod} -`}>
                {'−'}
              </button>
              <button type="button" className="active" onClick={() => setFontPrefs({ zoom: 0 })} title={`${mod} 0`}>
                {`${Math.round(zoomFactor(fp.zoom) * 100)}%`}
              </button>
              <button type="button" disabled={fp.zoom >= ZOOM_MAX} onClick={() => setFontPrefs({ zoom: fp.zoom + 1 })} title={`${mod} =`}>
                {'+'}
              </button>
            </div>
          </SettingRow>
        )}
      </SettingSection>

      <SettingSection title={ts('sectionTypography')}>
        <SettingRow title={tx('chatFont')} desc={tx('chatFontSizeDesc')}>
          <FontInput value={fp.chatFont} example="LXGW WenKai" onSave={(chatFont) => setFontPrefs({ chatFont })} />
          <select value={fp.chat} aria-label={tx('chatFontSize')} onChange={(e) => setFontPrefs({ chat: Number(e.target.value) })}>
            {sizeOptions(CHAT_SIZES, '14px')}
          </select>
        </SettingRow>
        <SettingRow title={tx('editorFont')} desc={tx('editorFontSizeDesc')}>
          <FontInput value={fp.editorFont} example="JetBrains Mono" onSave={(editorFont) => setFontPrefs({ editorFont })} />
          <select value={fp.editor} aria-label={tx('editorFontSize')} onChange={(e) => setFontPrefs({ editor: Number(e.target.value) })}>
            {sizeOptions(EDITOR_SIZES, '12px')}
          </select>
        </SettingRow>
      </SettingSection>

      <SettingSection title={ts('sectionChatDisplay')}>
        <SettingRow title={tx('restoreLastSession')} desc={tx('restoreLastSessionDesc')}>
          <Switch
            checked={restoreLast}
            onChange={(v) => {
              setRestoreLastView(v);
              setRestoreLast(v);
            }}
          />
        </SettingRow>
        {isTauri && (
          <SettingRow title={tx('keepAwake')} desc={tx('keepAwakeDesc')}>
            <Segmented<KeepAwakeMode>
              value={awakeMode}
              options={[
                ['agent', tx('keepAwakeModeAgent')],
                ['on', tx('keepAwakeModeOn')],
                ['off', tx('keepAwakeModeOff')],
              ]}
              onChange={(m) => {
                setKeepAwakeMode(m);
                setAwakeMode(m);
              }}
            />
          </SettingRow>
        )}
        <SettingRow title={tx('messagesLoadedWhenOpeningA')} desc={tx('loadThisManyRecentRecords')}>
          <select
            value={tail}
            onChange={(e) => {
              const n = Number(e.target.value);
              setHistoryTail(n);
              setTail(n);
            }}
          >
            {TAIL_OPTIONS.map((n) => (
              <option key={n} value={n}>
                {tx('text', { n })}
              </option>
            ))}
          </select>
        </SettingRow>
        <SettingRow title={tx('remoteSessionCache')} desc={tx('remoteSessionCacheDesc')}>
          <select
            value={cacheMaxMb}
            disabled={cacheBusy}
            aria-label={tx('remoteSessionCache')}
            onChange={(e) => void saveCacheLimit(Number(e.target.value))}
          >
            {cacheLimitOptions.map((mb) => (
              <option key={mb} value={mb}>
                {mb === 0 ? tx('sessionCacheOff') : fmtCacheLimit(mb)}
              </option>
            ))}
          </select>
          <button
            type="button"
            className="btn small"
            disabled={cacheBusy || !cacheStats || (cacheStats.sessionCount === 0 && cacheStats.totalBytes === 0)}
            onClick={() => void clearCache()}
          >
            {tx('clearSessionCache')}
          </button>
        </SettingRow>
        {cacheStats && (
          <div className="ss-card-foot">
            <span>
              {cacheMaxMb === 0
                ? tx('sessionCacheDisabledStatus')
                : cacheStats.sessionCount === 0
                  ? tx('sessionCacheEmptyStatus', { limit: fmtCacheLimit(cacheMaxMb) })
                  : tx('sessionCacheUsageStatus', {
                      count: cacheStats.sessionCount,
                      used: fmtCacheBytes(cacheStats.totalBytes),
                      limit: fmtCacheLimit(cacheMaxMb),
                    })}
            </span>
          </div>
        )}
      </SettingSection>

      <SettingSection title={ts('sectionTerminalDisplay')}>
        <div
          className={`ss-term-pv ${termDark ? 'dark' : 'light'}`}
          style={{ fontFamily: termFontFamily(), fontSize: `${term.fontSize}px` }}
        >
          <div>
            <span style={{ color: termDark ? '#7ee787' : '#1a7f37' }}>{'➜'}</span>{' '}
            <span style={{ color: termDark ? '#79c0ff' : '#0969da' }}>{TERM_PREVIEW_DIR}</span>{' '}
            <span>{ts('termPreviewCmd')}</span>
          </div>
          <div style={{ color: termDark ? '#7ee787' : '#1a7f37' }}>{ts('termPreviewOut')}</div>
        </div>
        <SettingRow title={tx('colorScheme')} desc={tx('colorSchemeAndFontSize')}>
          <Segmented<TermScheme>
            value={term.scheme}
            options={[
              ['auto', tx('followUi')],
              ['dark', tx('dark')],
              ['light', tx('light')],
            ]}
            onChange={(scheme) => setTermPrefs({ scheme })}
          />
        </SettingRow>
        <SettingRow title={tx('terminalFont')} desc={tx('terminalFontDesc')}>
          <FontInput value={fp.termFont} example="Sarasa Term SC" onSave={(termFont) => setFontPrefs({ termFont })} />
          <select value={term.fontSize} aria-label={tx('fontSize')} onChange={(e) => setTermPrefs({ fontSize: Number(e.target.value) })}>
            {[11, 12, 13, 14, 15, 16, 18, 20].map((n) => (
              <option key={n} value={n}>
                {`${n}px`}
              </option>
            ))}
          </select>
        </SettingRow>
        {isMacPlatform() && (
          <SettingRow title={tx('macOptionAsMeta')} desc={tx('macOptionAsMetaDesc')}>
            <Switch
              checked={term.macOptionIsMeta}
              onChange={(macOptionIsMeta) => setTermPrefs({ macOptionIsMeta })}
              ariaLabel={tx('macOptionAsMeta')}
            />
          </SettingRow>
        )}
      </SettingSection>

      <SettingSection title={ts('sectionSidebar')}>
        <SettingRow
          title={tx('layout')}
          desc={side.layout === 'project' ? tx('groupedByWorkingDirectoryMost') : tx('oneListSortedByRecent')}
        >
          <Segmented<SideLayout>
            value={side.layout}
            options={[
              ['project', tx('byDirectory')],
              ['time', tx('byTime')],
            ]}
            onChange={(layout) => setSidePrefs({ layout })}
          />
        </SettingRow>
        <SettingRow
          title={tx('sortOrder')}
          desc={side.sort === 'custom' ? tx('sortByFixedDesc') : tx('sortByRecentDesc')}
        >
          <Segmented<SideSort>
            value={side.sort}
            options={[
              ['recent', tx('sortByRecent')],
              ['custom', tx('sortByFixed')],
            ]}
            onChange={(sort) => setSideSort(sort)}
          />
        </SettingRow>
        <SettingRow title={tx('foldIdleSessions')} desc={tx('endedSessionsIdleThisLong')}>
          <select value={side.staleDays} onChange={(e) => setSidePrefs({ staleDays: Number(e.target.value) })}>
            {STALE_OPTIONS.map((n) => (
              <option key={n} value={n}>
                {n === 0 ? tx('never') : tx('dayCount', { count: n })}
              </option>
            ))}
          </select>
        </SettingRow>
      </SettingSection>
    </div>
  );
}

function manufacturerGuide(mfr: string): string {
  const m = mfr.toLowerCase();
  if (m.includes('xiaomi') || m.includes('redmi') || m.includes('poco')) return tx('bgGuideXiaomi');
  if (m.includes('huawei') || m.includes('honor')) return tx('bgGuideHuawei');
  if (m.includes('oppo') || m.includes('oneplus') || m.includes('realme')) return tx('bgGuideOppo');
  if (m.includes('vivo') || m.includes('iqoo')) return tx('bgGuideVivo');
  if (m.includes('samsung')) return tx('bgGuideSamsung');
  return tx('bgGuideGeneric');
}

function BackgroundSection() {
  const bridge = getAndroidBridge();
  const client = useStore((s) => s.client);
  const bg = client?.background ?? DEFAULT_BACKGROUND;
  const [ignoringBattery, setIgnoringBattery] = useState<boolean>(() => bridge?.isIgnoringBatteryOptimizations?.() ?? false);

  useEffect(() => {
    const refresh = () => {
      try {
        setIgnoringBattery(bridge?.isIgnoringBatteryOptimizations?.() ?? false);
      } catch {
        /* ignore bridge errors */
      }
    };
    window.addEventListener('focus', refresh);
    document.addEventListener('visibilitychange', refresh);
    return () => {
      window.removeEventListener('focus', refresh);
      document.removeEventListener('visibilitychange', refresh);
    };
  }, [bridge]);

  if (!bridge?.hasBackgroundService?.()) return null;

  const setBg = async (p: Partial<BackgroundPrefs>) => {
    try {
      await saveClientSettings({ background: { ...bg, ...p } });
    } catch (e) {
      errorToast(e);
    }
  };

  const off = !bg.enabled;
  const mfr = bridge.getDeviceManufacturer?.() ?? '';
  return (
    <SettingSection title={tx('backgroundRunning')} icon="shield">
      <SettingRow title={tx('enableBackgroundService')} desc={tx('enableBackgroundServiceDesc')}>
        <Switch checked={bg.enabled} onChange={(v) => setBg({ enabled: v })} />
      </SettingRow>
      <SettingRow title={tx('backKeyToBackground')} desc={tx('backKeyToBackgroundDesc')} sub disabled={off}>
        <Switch checked={bg.backToBackground} disabled={off} onChange={(v) => setBg({ backToBackground: v })} />
      </SettingRow>
      <SettingRow title={tx('excludeFromRecents')} desc={tx('excludeFromRecentsDesc')} sub disabled={off}>
        <Switch checked={bg.excludeFromRecents} disabled={off} onChange={(v) => setBg({ excludeFromRecents: v })} />
      </SettingRow>
      <SettingRow
        title={tx('batteryOptimization')}
        desc={ignoringBattery ? tx('batteryOptIgnored') : tx('batteryOptRestricted')}
      >
        {!ignoringBattery && (
          <button type="button" className="btn small" onClick={() => bridge.requestIgnoreBatteryOptimizations?.()}>
            {tx('allowUnrestrictedBattery')}
          </button>
        )}
      </SettingRow>
      <div className="ss-card-foot">
        <button type="button" className="btn small" onClick={() => bridge.openAppNotificationSettings?.()}>
          {tx('openNotificationSettings')}
        </button>
        <button type="button" className="btn small" onClick={() => bridge.openAppDetailsSettings?.()}>
          {tx('openAppSettings')}
        </button>
        <span className="grow" />
        <span className="muted small">{manufacturerGuide(mfr)}</span>
      </div>
    </SettingSection>
  );
}

function HandoffSection() {
  useLang();
  const [open, setOpen] = useState(false);
  const [custom, setCustom] = useState(() => customHandoffTemplate());
  const [text, setText] = useState<string | null>(null);
  const value = text ?? custom ?? defaultHandoffTemplate();
  const dirty = text !== null && text !== (custom ?? defaultHandoffTemplate());

  const save = () => {
    setHandoffTemplate(value);
    setCustom(customHandoffTemplate());
    setText(null);
    toast(th('saved'));
  };
  const reset = () => {
    setHandoffTemplate(null);
    setCustom(null);
    setText(null);
    toast(th('restoredDefaultTemplate'));
  };

  return (
    <SettingSection title={ts('sectionHandoff')}>
      <SettingRow
        title={th('continueInAnotherTool')}
        desc={custom ? ts('handoffSummaryCustom') : ts('handoffSummaryDefault')}
      >
        <button type="button" className="btn small" onClick={() => setOpen((o) => !o)}>
          {open ? ts('handoffCollapse') : ts('handoffExpand')}
        </button>
      </SettingRow>
      {open && (
        <div className="ss-row stack">
          <div className="ss-row-desc">{th('whenYouUseContinueIn')}</div>
          <textarea className="ss-ta mono" rows={12} value={value} onChange={(e) => setText(e.target.value)} spellCheck={false} />
          <div className="muted small">
            {th('availablePlaceholdersReplacedWithActual')}
            <ul style={{ margin: '4px 0 0', paddingLeft: 18 }}>
              {HANDOFF_VARS.map(([k, d]) => (
                <li key={k}>
                  <code>{k}</code> {'—'} {d()}
                </li>
              ))}
            </ul>
            {th('leaveEmptyOrIdenticalTo')}
          </div>
          <div className="row end">
            <button type="button" className="btn small" disabled={!custom && !dirty} onClick={reset}>
              {th('restoreDefault')}
            </button>
            <button type="button" className="btn primary small" disabled={!dirty} onClick={save}>
              {th('save')}
            </button>
          </div>
        </div>
      )}
    </SettingSection>
  );
}

export function NotifyNetworkSection() {
  useLang();
  const client = useStore((s) => s.client);
  const hosts = useStore((s) => s.hosts);
  const settingsHostId = useStore((s) => (s.view.kind === 'settings' ? s.view.hostId ?? null : null));
  const detected = useStore((s) => s.detectedProxy);
  const detectedDetail = useStore((s) => s.detectedProxyDetail);
  const botsAvailable = useBots((b) => Object.values(b.byHost).some((x) => x.list !== null));
  const pickConnectorsHost = () => {
    const cur = botsState().byHost;
    if (settingsHostId && cur[settingsHostId]?.list != null) return settingsHostId;
    if (cur['local']?.list != null) return 'local';
    const connected = hosts.find((h) => h.status.status === 'connected' && cur[h.config.id]?.list != null);
    if (connected) return connected.config.id;
    const anyEnabled = Object.values(cur).find((x) => x.list !== null);
    return anyEnabled?.hostId ?? 'local';
  };
  const n = client?.notify ?? DEFAULT_NOTIFY;
  const [perm, setPerm] = useState('');
  const [mode, setMode] = useState('auto');
  const [url, setUrl] = useState('');

  useEffect(() => {
    notifyPermission(false).then(setPerm);
  }, []);

  useEffect(() => {
    if (!client) return;
    setMode(client.proxy.mode || 'auto');
    setUrl(client.proxy.url ?? '');
  }, [client]);

  const setNotify = async (p: Partial<NotifyPrefs>) => {
    try {
      const next = { ...n, ...p };
      if (next.enabled && (p.enabled || p.onTurnEnd || p.onPermission)) setPerm(await notifyPermission(true));
      await saveClientSettings({ notify: next });
    } catch (e) {
      errorToast(e);
    }
  };

  const testNotify = async () => {
    const r = await notifyPermission(true);
    setPerm(r);
    if (r !== 'granted') return errorToast(tx('notificationsAreNotAllowedFor'));
    await systemNotify(tx('claudeCodeReplyFinishedTest'), tx('thisIsATestNotification'));
    toast(tx('testNotificationSent'));
  };

  const saveProxy = async (m: string) => {
    try {
      await saveClientSettings({ proxy: { mode: m, url } });
      toast(tx('proxySettingsSavedAppliesTo'));
    } catch (e) {
      errorToast(e);
    }
  };

  const off = !n.enabled;

  return (
    <div className="ss-page">
      <SettingPageHeader title={ts('navNotify')} subtitle={ts('notifySubtitle')} />

      <SettingSection title={ts('sectionNotify')} icon="bell" first>
        <SettingRow title={tx('systemNotifications')} desc={tx('showSystemNotificationsWhenAi')}>
          <button type="button" className="btn small" onClick={testNotify}>
            {tx('sendTestNotification')}
          </button>
          <Switch checked={n.enabled} onChange={(v) => setNotify({ enabled: v })} />
        </SettingRow>
        <SettingRow title={tx('onTurnCompleted')} desc={tx('includeTheBeginningOfThe')} sub disabled={off}>
          <Switch checked={n.onTurnEnd} disabled={off} onChange={(v) => setNotify({ onTurnEnd: v })} />
        </SettingRow>
        <SettingRow title={tx('onApprovalNeeded')} desc={tx('whenAToolNeedsYour')} sub disabled={off}>
          <Switch checked={n.onPermission} disabled={off} onChange={(v) => setNotify({ onPermission: v })} />
        </SettingRow>
        <SettingRow title={tx('showNotificationPreview')} desc={tx('showNotificationPreviewDesc')} sub disabled={off}>
          <Switch checked={n.showPreview ?? true} disabled={off} onChange={(v) => setNotify({ showPreview: v })} />
        </SettingRow>
        <SettingRow title={tx('whenToNotify')} sub disabled={off}>
          <Segmented<'away' | 'always'>
            value={n.when}
            disabled={off}
            options={[
              ['away', tx('whenAwayFromSession')],
              ['always', tx('always')],
            ]}
            onChange={(when) => setNotify({ when })}
          />
        </SettingRow>
        <div className="ss-card-foot">
          <span>
            {perm === 'granted'
              ? tx('systemNotificationsGranted')
              : perm === 'denied'
                ? tx('notificationsDeniedEnableYiConsole')
                : perm === 'unsupported'
                  ? tx('systemNotificationsAreNotSupported')
                  : tx('systemWillPromptForPermission')}
          </span>
          <span className="muted">
            {hasAndroidBg() ? tx('notificationSoundFollowsOsSettingsAndroid') : tx('notificationSoundFollowsOsSettings')}
            {!isTauri && tx('webVersionRequiresTheTab')}
          </span>
        </div>
      </SettingSection>

      {hasAndroidBg() && <BackgroundSection />}

      <SettingSection title={ts('sectionProxy')} icon="globe">
        <SettingRow title={tx('networkProxy')} desc={tx('usedWhenConnectingToSsh')}>
          <Segmented<string>
            value={mode}
            options={[
              ['auto', tx('auto')],
              ['manual', tx('manual')],
              ['off', tx('off')],
            ]}
            onChange={(v) => (v === 'manual' ? setMode(v) : saveProxy(v))}
          />
        </SettingRow>
        {mode === 'manual' && (
          <SettingRow title={tx('manual')} sub>
            <input
              className="ss-inp ss-inp-md"
              value={url}
              onChange={(e) => setUrl(e.target.value)}
              placeholder="http://127.0.0.1:7897"
            />
            <button type="button" className="btn primary small" disabled={!url} onClick={() => saveProxy('manual')}>
              {tx('save')}
            </button>
          </SettingRow>
        )}
        <div className="ss-card-foot">
          <span>
            {tx('current')}
            {detected || detectedDetail
              ? tx('viaProxy', { detected: trErr(detected ?? '', detectedDetail) })
              : tx('directConnection')}
          </span>
        </div>
      </SettingSection>

      <HandoffSection />

      {botsAvailable && (
        <SettingSection title={ts('sectionBots')} icon="bot">
          <SettingRow title={tx('bots')} desc={ts('botsDesc')}>
            <button type="button" className="btn small" onClick={() => navigate({ kind: 'connectors', src: pickConnectorsHost() })}>
              <Icon name="plug" size={13} /> {tx('managePlugins')}
            </button>
          </SettingRow>
        </SettingSection>
      )}
    </div>
  );
}

export function AboutSection() {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const local = hosts.find((h) => h.config.kind === 'local');
  return (
    <div className="ss-page">
      <SettingPageHeader title={ts('navAbout')} subtitle={ts('aboutSubtitle')} />
      <SettingSection title={tx('about')} first>
        <SettingRow
          title={`Yi Console ${local?.status.clientVersion ?? ''}`.trim()}
          desc={local?.status.hello ? `${tx('local')} yi-agentd ${local.status.hello.daemonVersion}` : undefined}
        />
        <div style={{ padding: '0 16px 14px' }}>
          <UpdateSection Switch={Switch} />
        </div>
      </SettingSection>
    </div>
  );
}
