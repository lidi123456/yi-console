import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { canUseNativeBrowser } from '../browserEngine';
import {
  drainNativeSync,
  resetNativeSyncState,
  scheduleNativeToCdpDeltaSync,
  syncNativeCookieDeleteToCdp,
} from '../browserProfiles';
import { writeClipboard } from '../clipboard';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { rpc } from '../transport';
import type { BrowserCookie, BrowserProfileView, BrowserSessionMeta } from '../types';
import { isImeComposing } from '../keyboard';
import { downloadText, safeFileName } from '../util';
import { BROWSER_COLORS, BROWSER_PROFILES_UPDATED, fmtBytes, notifyBrowserProfilesUpdated, type BrowserColor } from './BrowserProfileModal';
import { Icon } from './Icon';
import {
  NATIVE_WEB,
  nativeClearData,
  nativeClearProfileData,
  nativeCookiesDelete,
  nativeCookiesImport,
  nativeCookiesList,
  nativeCookiesSet,
  nativeProfileCookiesImport,
  nativeProfileCookiesList,
  nativeProfileSize,
  nativeProfileStorageId,
} from './NativeWeb';
import { askConfirm } from './Overlay';

const t = getT('browserSession');

function safeHost(u: string) {
  try {
    return new URL(u).hostname;
  } catch {
    return '';
  }
}

function fmtExpires(exp?: number | null): string {
  if (!exp || exp <= 0) return t('sessionExpiry');
  try {
    return new Date(exp * 1000).toLocaleDateString();
  } catch {
    return t('sessionExpiry');
  }
}

function cookieKey(c: BrowserCookie) {
  const pk = c.partitionKey !== undefined && c.partitionKey !== null ? JSON.stringify(c.partitionKey) : '';
  return `${c.domain}|${c.path}|${c.name}|${pk}`;
}

export function BrowserCookieDrawer({
  hostId,
  sessionId,
  meta,
  effectiveEngine,
  cdpReady = true,
  isLocalHost,
  activeUrl,
  activeNativeLabel,
  switching = false,
  onSwitchEngine,
  onOpenProfiles,
  onDataCleared,
}: {
  hostId: string;
  sessionId?: string;
  meta?: BrowserSessionMeta;
  effectiveEngine: 'native' | 'cdp';
  cdpReady?: boolean;
  isLocalHost: boolean;
  activeUrl: string;
  activeNativeLabel: string;
  switching?: boolean;
  onSwitchEngine?: (to: 'native' | 'cdp') => Promise<void>;
  onOpenProfiles?: () => void;
  onDataCleared?: (scope: 'cache' | 'cookies' | 'all') => void;
}) {
  useLang();
  const profileId = meta?.profileId ?? '';
  const profileName = meta?.profileName ?? '';
  const profileColor = meta?.color ?? 'blue';
  const canUseNative = canUseNativeBrowser(NATIVE_WEB, isLocalHost);
  const nativeStorageId = canUseNative && profileId ? nativeProfileStorageId(hostId, true, profileId) : '';
  const [cookies, setCookies] = useState<BrowserCookie[]>([]);
  const [loading, setLoading] = useState(false);
  const [scope, setScope] = useState<'all' | 'site'>('all');
  const [query, setQuery] = useState('');
  const [revealed, setRevealed] = useState<Set<string>>(() => new Set());

  // Container size & inline edit
  const [cdpBytes, setCdpBytes] = useState(0);
  const [nativeBytes, setNativeBytes] = useState(0);
  const [editingMeta, setEditingMeta] = useState(false);
  const [editName, setEditName] = useState(profileName);
  const [editColor, setEditColor] = useState<BrowserColor>((BROWSER_COLORS.includes(profileColor as BrowserColor) ? profileColor : 'blue') as BrowserColor);

  // Add Cookie form
  const [addOpen, setAddOpen] = useState(false);
  const [newName, setNewName] = useState('');
  const [newValue, setNewValue] = useState('');
  const [newDomain, setNewDomain] = useState('');
  const [newPath, setNewPath] = useState('/');
  const [newHttpOnly, setNewHttpOnly] = useState(false);
  const [newSecure, setNewSecure] = useState(false);
  const [newSameSite, setNewSameSite] = useState<'' | 'Lax' | 'Strict' | 'None'>('');
  const [busy, setBusy] = useState(false);
  const importInput = useRef<HTMLInputElement>(null);

  useEffect(() => {
    setEditName(profileName);
    setEditColor((BROWSER_COLORS.includes(profileColor as BrowserColor) ? profileColor : 'blue') as BrowserColor);
  }, [profileName, profileColor]);

  const loadSizes = useCallback(async () => {
    if (!profileId) return;
    try {
      const list = await rpc<BrowserProfileView[]>(hostId, 'browser.profiles.list');
      const cur = list.find((p) => p.id === profileId);
      setCdpBytes(cur?.cdpSizeBytes ?? 0);
    } catch {
      // Best effort
    }
    if (canUseNative && nativeStorageId) {
      nativeProfileSize(nativeStorageId).then(setNativeBytes).catch(() => setNativeBytes(0));
    } else {
      setNativeBytes(0);
    }
  }, [hostId, profileId, canUseNative, nativeStorageId]);

  useEffect(() => {
    void loadSizes();
    const onUpdated = (e: Event) => {
      const hid = (e as CustomEvent<{ hostId?: string }>).detail?.hostId;
      if (!hid || hid === hostId) void loadSizes();
    };
    window.addEventListener(BROWSER_PROFILES_UPDATED, onUpdated);
    return () => window.removeEventListener(BROWSER_PROFILES_UPDATED, onUpdated);
  }, [hostId, loadSizes]);

  const refresh = useCallback(async () => {
    if (effectiveEngine === 'native') {
      if (!activeNativeLabel) {
        if (nativeStorageId) {
          setLoading(true);
          try {
            const allList = await nativeProfileCookiesList(nativeStorageId);
            const siteHost = scope === 'site' && /^https?:/i.test(activeUrl) ? safeHost(activeUrl).toLowerCase() : '';
            const list = siteHost
              ? allList.filter((c) => {
                  const d = c.domain.replace(/^\./, '').toLowerCase();
                  return siteHost === d || siteHost.endsWith(`.${d}`);
                })
              : allList;
            setCookies(list);
          } catch (e) {
            errorToast(e);
          } finally {
            setLoading(false);
          }
          return;
        }
        setCookies([]);
        return;
      }
      setLoading(true);
      try {
        const siteUrl = scope === 'site' && /^https?:/i.test(activeUrl) ? activeUrl : undefined;
        const list = await nativeCookiesList(activeNativeLabel, scope === 'all' || !siteUrl, siteUrl);
        setCookies(list);
      } catch (e) {
        errorToast(e);
      } finally {
        setLoading(false);
      }
      return;
    }

    if (!sessionId || (effectiveEngine === 'cdp' && !cdpReady)) return;
    setLoading(true);
    try {
      const r = await rpc<{ cookies: BrowserCookie[] }>(hostId, 'browser.session.cookies', {
        sessionId,
        action: 'list',
        all: scope === 'all' || !activeUrl,
        ...(scope === 'site' && activeUrl ? { url: activeUrl } : {}),
      });
      setCookies(r.cookies ?? []);
    } catch (e) {
      errorToast(e);
    } finally {
      setLoading(false);
    }
  }, [hostId, sessionId, effectiveEngine, activeNativeLabel, cdpReady, scope, activeUrl]);

  const activeHost = safeHost(activeUrl);
  useEffect(() => {
    void refresh();
  }, [refresh, activeHost]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return cookies;
    return cookies.filter(
      (c) =>
        c.name.toLowerCase().includes(q) ||
        c.domain.toLowerCase().includes(q) ||
        c.value.toLowerCase().includes(q) ||
        c.path.toLowerCase().includes(q),
    );
  }, [cookies, query]);

  const saveMeta = async () => {
    const clean = editName.trim();
    if (!meta || !clean || busy) return;
    setBusy(true);
    try {
      await rpc(hostId, 'browser.profiles.update', { id: meta.profileId, name: clean, color: editColor });
      setEditingMeta(false);
      notifyBrowserProfilesUpdated(hostId);
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const addCookie = async () => {
    if (!newName.trim() || busy) return;
    const cookie: BrowserCookie = {
      name: newName.trim(),
      value: newValue,
      domain: newDomain.trim(),
      path: newPath.trim() || '/',
      httpOnly: newHttpOnly,
      secure: newSecure || newSameSite === 'None',
      sameSite: newSameSite || null,
    };
    setBusy(true);
    try {
      if (effectiveEngine === 'native') {
        if (!activeNativeLabel) throw new Error(t('nativeNoTabForCookies'));
        await nativeCookiesSet(activeNativeLabel, cookie, activeUrl || undefined);
        if (canUseNative && profileId) {
          scheduleNativeToCdpDeltaSync(hostId, true, profileId, activeNativeLabel, 0);
        }
      } else if (sessionId) {
        await rpc(hostId, 'browser.session.cookies', {
          sessionId,
          action: 'set',
          cookie,
          ...(activeUrl ? { url: activeUrl } : {}),
        });
      }
      setNewName('');
      setNewValue('');
      setAddOpen(false);
      await refresh();
      await loadSizes();
      toast(t('cookieSaved'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const deleteCookie = async (c: BrowserCookie) => {
    if (busy) return;
    setBusy(true);
    try {
      if (effectiveEngine === 'native') {
        if (!activeNativeLabel) return;
        await nativeCookiesDelete(activeNativeLabel, c.name, c.domain, c.path || '/');
        if (canUseNative && profileId) {
          await syncNativeCookieDeleteToCdp(hostId, true, profileId, c, activeNativeLabel);
        }
      } else if (sessionId) {
        await rpc(hostId, 'browser.session.cookies', {
          sessionId,
          action: 'delete',
          name: c.name,
          domain: c.domain,
          path: c.path || '/',
          ...(c.partitionKey !== undefined ? { partitionKey: c.partitionKey } : {}),
          ...(activeUrl ? { url: activeUrl } : {}),
        });
      }
      await refresh();
      await loadSizes();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const exportCookies = async () => {
    try {
      const saved = await downloadText(
        `${safeFileName(profileName || safeHost(activeUrl) || 'browser')}-cookies.json`,
        JSON.stringify(cookies, null, 2),
        'application/json',
      );
      if (saved) toast(t('cookiesExported', { count: cookies.length }));
    } catch (e) {
      errorToast(e);
    }
  };

  const importCookiesFile = async (file: File) => {
    setBusy(true);
    try {
      const raw = JSON.parse(await file.text());
      const arr = Array.isArray(raw) ? raw : Array.isArray(raw?.cookies) ? raw.cookies : null;
      if (!arr) throw new Error(t('invalidCookiesJson'));
      const list: BrowserCookie[] = arr
        .filter((x: any) => x && typeof x.name === 'string' && x.name.trim())
        .map((x: any) => ({
          name: String(x.name),
          value: String(x.value ?? ''),
          domain: String(x.domain ?? ''),
          path: String(x.path || '/'),
          expires: typeof x.expires === 'number' ? x.expires : typeof x.expirationDate === 'number' ? x.expirationDate : null,
          httpOnly: Boolean(x.httpOnly),
          secure: Boolean(x.secure),
          sameSite: typeof x.sameSite === 'string' ? x.sameSite : null,
          ...(x.partitionKey !== undefined ? { partitionKey: x.partitionKey } : {}),
        }));
      let res: { imported: number; skipped: number } = { imported: 0, skipped: 0 };
      if (effectiveEngine === 'native') {
        if (activeNativeLabel) {
          res = await nativeCookiesImport(activeNativeLabel, list);
        } else if (nativeStorageId) {
          res = await nativeProfileCookiesImport(nativeStorageId, list);
        } else {
          throw new Error(t('nativeNoTabForCookies'));
        }
        if (canUseNative && profileId) {
          scheduleNativeToCdpDeltaSync(hostId, true, profileId, activeNativeLabel || undefined, 0);
        }
      } else if (sessionId) {
        res = await rpc<{ imported: number; skipped: number }>(hostId, 'browser.session.cookies', {
          sessionId,
          action: 'import',
          cookies: list,
        });
      }
      await refresh();
      await loadSizes();
      toast(t('cookiesImported', { imported: res.imported, skipped: res.skipped }));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const clearData = async (target: 'cache' | 'cookies' | 'all') => {
    const title = target === 'cache' ? t('clearCacheConfirmTitle') : target === 'cookies' ? t('clearCookiesConfirmTitle') : t('clearAllConfirmTitle');
    const message =
      target === 'cache'
        ? t('clearCacheConfirmMsg')
        : target === 'cookies'
          ? t('clearCookiesConfirmMsg')
          : meta
            ? t('clearAllConfirmMsg')
            : t('clearAllWebTabConfirmMsg');
    const ok = await askConfirm({ title, message, okText: t('confirmClear'), danger: target !== 'cache' });
    if (!ok) return;
    setBusy(true);
    try {
      if (profileId && (target === 'cookies' || target === 'all')) {
        resetNativeSyncState(hostId, profileId);
        await drainNativeSync(hostId, profileId);
      }
      if (meta && sessionId) {
        await rpc(hostId, 'browser.session.clearData', {
          sessionId,
          cookies: target === 'cookies' || target === 'all',
          cache: target === 'cache' || target === 'all',
        });
        if (canUseNative && nativeStorageId) {
          await nativeClearProfileData(nativeStorageId, target);
        }
      } else if (NATIVE_WEB && effectiveEngine === 'native' && activeNativeLabel) {
        await nativeClearData(activeNativeLabel, target);
      }
      await refresh();
      await loadSizes();
      onDataCleared?.(target);
      toast(t('dataCleared'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const toggleReveal = (k: string) => {
    setRevealed((cur) => {
      const next = new Set(cur);
      if (next.has(k)) next.delete(k);
      else next.add(k);
      return next;
    });
  };

  const canInspectNative = effectiveEngine !== 'native' || !!activeNativeLabel;

  return (
    <div className="bs-cookie-drawer">
      {meta && (
        <div className="bs-cookie-card">
          {editingMeta ? (
            <div className="bp-edit">
              <div className="bp-edit-top">
                <input
                  value={editName}
                  autoFocus
                  onChange={(e) => setEditName(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !isImeComposing(e)) void saveMeta();
                  }}
                />
                <button type="button" className="btn primary small" disabled={busy || !editName.trim()} onClick={() => void saveMeta()}>
                  {t('save')}
                </button>
                <button type="button" className="btn small" onClick={() => setEditingMeta(false)}>
                  {t('cancel')}
                </button>
              </div>
              <div className="ns-color-dots">
                {BROWSER_COLORS.map((c) => (
                  <button
                    key={c}
                    type="button"
                    className={`ns-color-dot bs-bg-${c} ${editColor === c ? 'active' : ''}`}
                    onClick={() => setEditColor(c)}
                  />
                ))}
              </div>
            </div>
          ) : (
            <>
              <div className="bs-cookie-card-head">
                <span className={`bs-dot bs-bg-${meta.color || 'blue'}`} />
                <span className="bs-cookie-cname truncate">{meta.profileName}</span>
                <span className="muted small">{fmtBytes(cdpBytes + nativeBytes)}</span>
                <button type="button" className="icon-btn" title={t('rename')} onClick={() => setEditingMeta(true)}>
                  <Icon name="edit" size={13} />
                </button>
                {onOpenProfiles && (
                  <button type="button" className="icon-btn" title={t('manageContainersTitle')} onClick={onOpenProfiles}>
                    <Icon name="layers" size={13} />
                  </button>
                )}
              </div>
              <div className="bs-cookie-engine-row">
                <span className="bs-engine-badge">
                  {effectiveEngine === 'native' ? t('engineNativeLabel') : t('engineCdpLabel')}
                </span>
                {canUseNative && onSwitchEngine ? (
                  <button
                    type="button"
                    className="btn small"
                    disabled={switching}
                    onClick={() => void onSwitchEngine(effectiveEngine === 'native' ? 'cdp' : 'native')}
                  >
                    <Icon name="swap" size={12} />
                    <span>{switching ? t('switchingEngine') : effectiveEngine === 'native' ? t('switchToCdp') : t('switchToNative')}</span>
                  </button>
                ) : (
                  <span className="muted small">{isLocalHost ? t('remoteCdpOnlyHint') : t('remoteHostCdpOnlyHint')}</span>
                )}
              </div>
            </>
          )}
        </div>
      )}

      <div className="bs-cookie-toolbar">
        <div className="bs-search-wrap">
          <Icon name="search" size={13} />
          <input
            value={query}
            placeholder={t('searchCookiesPlaceholder')}
            onChange={(e) => setQuery(e.target.value)}
          />
          {query && (
            <button type="button" className="icon-btn" onClick={() => setQuery('')}>
              <Icon name="x" size={12} />
            </button>
          )}
        </div>
        <div className="bs-scope-seg" role="tablist">
          <button
            type="button"
            className={scope === 'site' ? 'active' : ''}
            onClick={() => setScope('site')}
          >
            {t('scopeCurrentSite')}
          </button>
          <button
            type="button"
            className={scope === 'all' ? 'active' : ''}
            onClick={() => setScope('all')}
          >
            {t('scopeAllSites')}
          </button>
        </div>
        <button type="button" className="icon-btn" title={t('refresh')} disabled={loading || !canInspectNative} onClick={() => void refresh()}>
          <Icon name="refresh" size={13} />
        </button>
      </div>

      <div className="bs-cookie-count-row muted small">
        <span>{t('cookiesCountLine', { shown: filtered.length, total: cookies.length })}</span>
        {scope === 'site' && activeHost && <span className="truncate">{activeHost}</span>}
      </div>

      <div className="bs-cookie-list">
        {!canInspectNative ? (
          <div className="bs-cookie-empty">
            <Icon name="cookie" size={22} />
            <div className="muted small">{t('nativeOpenPageFirstHint')}</div>
            {canUseNative && meta && onSwitchEngine && (
              <button type="button" className="btn small" disabled={switching} onClick={() => void onSwitchEngine('cdp')}>
                <Icon name="swap" size={12} />
                <span>{t('switchToCdp')}</span>
              </button>
            )}
          </div>
        ) : (loading || (effectiveEngine === 'cdp' && !cdpReady)) && cookies.length === 0 ? (
          <div className="bs-cookie-empty muted small">
            <span className="spinner mini" /> {t('loading')}
          </div>
        ) : filtered.length === 0 ? (
          <div className="bs-cookie-empty muted small">{t('noCookiesFound')}</div>
        ) : (
          filtered.map((c) => {
            const k = cookieKey(c);
            const isOpen = revealed.has(k);
            return (
              <div key={k} className="bs-cookie-row">
                <div className="bs-cookie-top">
                  <span className="bs-cookie-name mono truncate" title={c.name}>
                    {c.name}
                  </span>
                  <span className="bs-cookie-domain muted small truncate" title={`${c.domain}${c.path}`}>
                    {c.domain}
                    {c.path}
                  </span>
                  <div className="bs-cookie-row-acts">
                    <button
                      type="button"
                      className="icon-btn"
                      title={isOpen ? t('hideValue') : t('showValue')}
                      onClick={() => toggleReveal(k)}
                    >
                      <Icon name="eye" size={12} />
                    </button>
                    <button
                      type="button"
                      className="icon-btn"
                      title={t('copyValue')}
                      onClick={() => void writeClipboard(c.value).then(() => toast(t('copiedValue')))}
                    >
                      <Icon name="copy" size={12} />
                    </button>
                    <button
                      type="button"
                      className="icon-btn danger"
                      title={t('deleteCookie')}
                      disabled={busy}
                      onClick={() => void deleteCookie(c)}
                    >
                      <Icon name="trash" size={12} />
                    </button>
                  </div>
                </div>
                <div className="bs-cookie-val mono truncate" title={isOpen ? c.value : ''}>
                  {isOpen ? c.value || '""' : '••••••••••••'}
                </div>
                <div className="bs-cookie-badges">
                  {c.httpOnly && <span className="bs-flag ok">{t('attrHttpOnly')}</span>}
                  {c.secure && <span className="bs-flag">{t('attrSecure')}</span>}
                  {c.sameSite && <span className="bs-flag">{t('attrSameSiteVal', { v: c.sameSite })}</span>}
                  {c.partitionKey != null && <span className="bs-flag">{t('attrPartitioned')}</span>}
                  <span className="bs-flag muted">{fmtExpires(c.expires)}</span>
                </div>
              </div>
            );
          })
        )}
      </div>

      {addOpen && (
        <div className="bs-cookie-form">
          <div className="bs-cookie-form-grid">
            <input value={newName} placeholder={t('cookieNamePlaceholder')} onChange={(e) => setNewName(e.target.value)} />
            <input value={newValue} placeholder={t('cookieValuePlaceholder')} onChange={(e) => setNewValue(e.target.value)} />
            <input value={newDomain} placeholder={t('cookieDomainPlaceholder')} onChange={(e) => setNewDomain(e.target.value)} />
            <input value={newPath} placeholder="/" onChange={(e) => setNewPath(e.target.value)} />
          </div>
          <div className="bs-cookie-form-opts">
            <label>
              <input type="checkbox" checked={newHttpOnly} onChange={(e) => setNewHttpOnly(e.target.checked)} />
              {t('attrHttpOnly')}
            </label>
            <label>
              <input type="checkbox" checked={newSecure} onChange={(e) => setNewSecure(e.target.checked)} />
              {t('attrSecure')}
            </label>
            <select value={newSameSite} onChange={(e) => setNewSameSite(e.target.value as '' | 'Lax' | 'Strict' | 'None')}>
              <option value="">{t('attrSameSite')}</option>
              <option value="Lax">{t('attrLax')}</option>
              <option value="Strict">{t('attrStrict')}</option>
              <option value="None">{t('attrNone')}</option>
            </select>
          </div>
          <div className="row end">
            <button type="button" className="btn small" onClick={() => setAddOpen(false)}>
              {t('cancel')}
            </button>
            <button type="button" className="btn primary small" disabled={busy || !newName.trim() || !canInspectNative} onClick={() => void addCookie()}>
              {t('save')}
            </button>
          </div>
        </div>
      )}

      <div className="bs-cookie-actions">
        <div className="bs-cookie-act-row">
          <button
            type="button"
            className="btn small"
            disabled={!canInspectNative || busy}
            onClick={() => {
              if (!addOpen && !newDomain && activeHost) setNewDomain(activeHost);
              setAddOpen((v) => !v);
            }}
          >
            <Icon name="plus" size={12} />
            <span>{t('addCookie')}</span>
          </button>
          <button type="button" className="btn small" disabled={cookies.length === 0} onClick={exportCookies}>
            <Icon name="download" size={12} />
            <span>{t('exportJson')}</span>
          </button>
          <button type="button" className="btn small" disabled={!canInspectNative || busy} onClick={() => importInput.current?.click()}>
            <Icon name="upload" size={12} />
            <span>{t('importJson')}</span>
          </button>
          <input
            ref={importInput}
            type="file"
            accept=".json,application/json"
            hidden
            onChange={(e) => {
              const f = e.target.files?.[0];
              e.target.value = '';
              if (f) void importCookiesFile(f);
            }}
          />
        </div>
        <div className="bs-cookie-act-row">
          <button type="button" className="btn small" disabled={busy} onClick={() => void clearData('cache')}>
            {t('clearCache')}
          </button>
          <button type="button" className="btn small" disabled={busy} onClick={() => void clearData('cookies')}>
            {t('clearCookies')}
          </button>
          <button type="button" className="btn small danger" disabled={busy} onClick={() => void clearData('all')}>
            {t('clearAllData')}
          </button>
        </div>
      </div>
    </div>
  );
}
