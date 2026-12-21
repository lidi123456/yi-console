import { useCallback, useEffect, useState } from 'react';
import { useBack } from '../back';
import { canUseNativeBrowser, isLocalBrowserHost } from '../browserEngine';
import { BROWSER_PROFILES_UPDATED, drainNativeSync, resetNativeSyncState } from '../browserProfiles';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import { errorToast, toast, useStore } from '../store';
import { rpc } from '../transport';
import type { BrowserProfileView } from '../types';
import { Icon } from './Icon';
import { closeWebTabsMatching, NATIVE_WEB, nativeProfileClone, nativeProfileDelete, nativeProfileSize, nativeProfileStorageId } from './NativeWeb';
import { askConfirm } from './Overlay';

const t = getT('browserSession');

export const BROWSER_COLORS = ['blue', 'green', 'orange', 'purple', 'rose', 'teal'] as const;
export type BrowserColor = (typeof BROWSER_COLORS)[number];

export { BROWSER_PROFILES_UPDATED };
const OPEN_BP_MODAL = 'yi-console:open-browser-profiles';

export function notifyBrowserProfilesUpdated(hostId: string) {
  window.dispatchEvent(new CustomEvent(BROWSER_PROFILES_UPDATED, { detail: { hostId } }));
}

export function openBrowserProfileModal(hostId: string) {
  window.dispatchEvent(new CustomEvent(OPEN_BP_MODAL, { detail: { hostId } }));
}

export function BrowserProfileModalHost() {
  const [hostId, setHostId] = useState<string | null>(null);
  useEffect(() => {
    const onOpen = (e: Event) => {
      const hid = (e as CustomEvent<{ hostId?: string }>).detail?.hostId;
      if (hid) setHostId(hid);
    };
    window.addEventListener(OPEN_BP_MODAL, onOpen);
    return () => window.removeEventListener(OPEN_BP_MODAL, onOpen);
  }, []);
  if (!hostId) return null;
  return <BrowserProfileModal hostId={hostId} onClose={() => setHostId(null)} />;
}

export function fmtBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function BrowserProfileModal({ hostId, onClose }: { hostId: string; onClose: () => void }) {
  useLang();
  useBack(true, onClose);
  const host = useStore((s) => s.hosts.find((h) => h.config.id === hostId));
  const isLocalHost = isLocalBrowserHost(host, hostId);
  const canUseNative = canUseNativeBrowser(NATIVE_WEB, isLocalHost);
  const [profiles, setProfiles] = useState<BrowserProfileView[]>([]);
  const [nativeSizes, setNativeSizes] = useState<Record<string, number>>({});
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);

  // New container creation state
  const [newName, setNewName] = useState('');
  const [newColor, setNewColor] = useState<BrowserColor>('blue');
  const [cloneFrom, setCloneFrom] = useState('');

  // Inline edit state
  const [editingId, setEditingId] = useState<string | null>(null);
  const [editName, setEditName] = useState('');
  const [editColor, setEditColor] = useState<BrowserColor>('blue');

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || isImeComposing(e)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      if (editingId) setEditingId(null);
      else onClose();
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [editingId, onClose]);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const list = await rpc<BrowserProfileView[]>(hostId, 'browser.profiles.list');
      setProfiles(list);
      if (canUseNative) {
        const entries = await Promise.all(
          list.map(async (p) => [p.id, await nativeProfileSize(nativeProfileStorageId(hostId, true, p.id)).catch(() => 0)] as const),
        );
        setNativeSizes(Object.fromEntries(entries));
      } else {
        setNativeSizes({});
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setLoading(false);
    }
  }, [hostId, canUseNative]);

  useEffect(() => {
    void load();
  }, [load]);

  const createProfile = async () => {
    if (busy) return;
    setBusy(true);
    try {
      const created = await rpc<BrowserProfileView>(hostId, 'browser.profiles.create', {
        ...(newName.trim() ? { name: newName.trim() } : {}),
        color: newColor,
        ...(cloneFrom ? { cloneFrom } : {}),
      });
      if (cloneFrom && canUseNative) {
        await nativeProfileClone(
          nativeProfileStorageId(hostId, true, cloneFrom),
          nativeProfileStorageId(hostId, true, created.id),
        ).catch(errorToast);
      }
      setNewName('');
      setCloneFrom('');
      notifyBrowserProfilesUpdated(hostId);
      await load();
      toast(cloneFrom ? t('profileCloned', { name: created.name }) : t('profileCreated', { name: created.name }));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const saveEdit = async (id: string) => {
    const clean = editName.trim();
    if (!clean || busy) return;
    setBusy(true);
    try {
      await rpc(hostId, 'browser.profiles.update', { id, name: clean, color: editColor });
      setEditingId(null);
      notifyBrowserProfilesUpdated(hostId);
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const toggleDefault = async (p: BrowserProfileView) => {
    if (busy) return;
    setBusy(true);
    try {
      const nextDefault = !p.isDefault;
      await rpc(hostId, 'browser.profiles.update', { id: p.id, isDefault: nextDefault });
      notifyBrowserProfilesUpdated(hostId);
      await load();
      toast(nextDefault ? t('defaultProfileSet', { name: p.name }) : t('defaultProfileCleared'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const removeProfile = async (p: BrowserProfileView) => {
    if (busy || p.sessionCount > 0) return;
    const ok = await askConfirm({
      title: t('deleteProfileTitle', { name: p.name }),
      message: t('deleteProfileMsg'),
      okText: t('delete'),
      danger: true,
    });
    if (!ok) return;
    setBusy(true);
    try {
      closeWebTabsMatching((k) => k.startsWith(`bs:${hostId}:`) && k.includes(`:${p.id}:`));
      resetNativeSyncState(hostId, p.id);
      await drainNativeSync(hostId, p.id);
      await rpc(hostId, 'browser.profiles.delete', { id: p.id });
      if (NATIVE_WEB) {
        // Also clean up any legacy local WebView2 directory for deleted remote containers
        await nativeProfileDelete(nativeProfileStorageId(hostId, isLocalHost, p.id)).catch(isLocalHost ? errorToast : () => {});
      }
      notifyBrowserProfilesUpdated(hostId);
      await load();
      toast(t('profileDeleted'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="modal-bg" onMouseDown={onClose}>
      <div className="modal bp-modal" role="dialog" onMouseDown={(e) => e.stopPropagation()}>
        <div className="modal-head">
          <h3>
            <Icon name="layers" size={16} />
            <span>{t('manageContainersTitle')}</span>
          </h3>
          <button type="button" className="icon-btn" onClick={onClose} aria-label={t('close')}>
            <Icon name="x" />
          </button>
        </div>

        <div className="bp-create">
          <div className="bp-create-row">
            <input
              value={newName}
              placeholder={t('newContainerNamePlaceholder')}
              disabled={busy}
              onChange={(e) => setNewName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !isImeComposing(e)) void createProfile();
              }}
            />
            {profiles.length > 0 && (
              <select
                value={cloneFrom}
                disabled={busy}
                aria-label={t('cloneSourceLabel')}
                onChange={(e) => setCloneFrom(e.target.value)}
              >
                <option value="">{t('createEmptyOption')}</option>
                {profiles.map((p) => (
                  <option key={p.id} value={p.id}>
                    {t('cloneFromOption', { name: p.name })}
                  </option>
                ))}
              </select>
            )}
            <button type="button" className="btn primary small" disabled={busy} onClick={() => void createProfile()}>
              <Icon name="plus" size={13} />
              <span>{cloneFrom ? t('clone') : t('create')}</span>
            </button>
          </div>
          <div className="ns-color-dots" role="radiogroup" aria-label={t('containerColor')}>
            {BROWSER_COLORS.map((c) => (
              <button
                key={c}
                type="button"
                className={`ns-color-dot bs-bg-${c} ${newColor === c ? 'active' : ''}`}
                title={c}
                aria-checked={newColor === c}
                onClick={() => setNewColor(c)}
              />
            ))}
          </div>
        </div>

        <div className="bp-list">
          {loading && profiles.length === 0 ? (
            <div className="muted small bp-empty">
              <span className="spinner mini" /> {t('loading')}
            </div>
          ) : profiles.length === 0 ? (
            <div className="muted small bp-empty">{t('noContainersYet')}</div>
          ) : (
            profiles.map((p) => {
              const totalSize = p.cdpSizeBytes + (nativeSizes[p.id] ?? 0);
              const isEditing = editingId === p.id;
              return (
                <div key={p.id} className="bp-row">
                  {isEditing ? (
                    <div className="bp-edit">
                      <div className="bp-edit-top">
                        <input
                          value={editName}
                          autoFocus
                          onChange={(e) => setEditName(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' && !isImeComposing(e)) void saveEdit(p.id);
                          }}
                        />
                        <button type="button" className="btn primary small" disabled={busy || !editName.trim()} onClick={() => void saveEdit(p.id)}>
                          {t('save')}
                        </button>
                        <button type="button" className="btn small" onClick={() => setEditingId(null)}>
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
                      <span className={`bs-dot bs-bg-${p.color || 'blue'}`} />
                      <div className="bp-meta">
                        <div className="bp-name truncate" style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                          <span className="truncate">{p.name}</span>
                          {p.isDefault && <span className="acc-badge acc-badge-accent">{t('defaultBadge')}</span>}
                        </div>
                        <div className="bp-sub muted small">
                          {t('containerMetaLine', { count: p.sessionCount, size: fmtBytes(totalSize) })}
                        </div>
                      </div>
                      <div className="bp-acts">
                        <button
                          type="button"
                          className={`icon-btn ${p.isDefault ? 'active' : ''}`}
                          title={p.isDefault ? t('unsetDefault') : t('setAsDefault')}
                          aria-pressed={!!p.isDefault}
                          disabled={busy}
                          onClick={() => void toggleDefault(p)}
                        >
                          <Icon name="star" size={14} />
                        </button>
                        <button
                          type="button"
                          className="icon-btn"
                          title={t('rename')}
                          disabled={busy}
                          onClick={() => {
                            setEditingId(p.id);
                            setEditName(p.name);
                            setEditColor((BROWSER_COLORS.includes(p.color as BrowserColor) ? p.color : 'blue') as BrowserColor);
                          }}
                        >
                          <Icon name="edit" size={14} />
                        </button>
                        <button
                          type="button"
                          className="icon-btn danger"
                          title={p.sessionCount > 0 ? t('containerInUseDeleteDisabled', { count: p.sessionCount }) : t('deleteContainer')}
                          disabled={busy || p.sessionCount > 0}
                          onClick={() => void removeProfile(p)}
                        >
                          <Icon name="trash" size={14} />
                        </button>
                      </div>
                    </>
                  )}
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
