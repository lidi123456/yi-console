import { useEffect, useState } from 'react';
import { getT, useLang } from '../i18n';
import { goBack, goForward, navigate, setState, toggleSidebar, useStore } from '../store';
import { isTauri } from '../transport';
import { shouldShowTitleBarBrand } from '../titleBarHelpers';
import { Icon } from './Icon';
import { MOD } from './Palette';
import { TitleBarStatus } from './TitleBarStatus';

export { shouldShowTitleBarBrand };

const t = getT('titleBar');
const tx = getT('sidebar');
const APP_NAME = 'Yi Console';

const ua = navigator.userAgent;
const isMobileOS = /Android|iPhone|iPad/.test(ua);
const isMac = /Mac/.test(navigator.platform);
/** The desktop app drops the system title bar (macOS keeps the traffic lights) and draws its own window buttons */
export const customFrame = isTauri && !isMobileOS;

async function win() {
  return (await import('@tauri-apps/api/window')).getCurrentWindow();
}

function WindowButtons() {
  const [max, setMax] = useState(false);
  useEffect(() => {
    let off: (() => void) | undefined;
    win().then(async (w) => {
      setMax(await w.isMaximized());
      off = await w.onResized(async () => setMax(await w.isMaximized()));
    });
    return () => off?.();
  }, []);
  return (
    <div className="win-btns">
      <button type="button" title={t('minimize')} onClick={() => win().then((w) => w.minimize())}>
        <Icon name="win-min" size={14} />
      </button>
      <button
        type="button"
        title={max ? t('restore') : t('maximize')}
        onClick={() => win().then((w) => w.toggleMaximize())}
      >
        <Icon name={max ? 'win-restore' : 'win-max'} size={12} />
      </button>
      <button type="button" className="win-close" title={t('close')} onClick={() => win().then((w) => w.close())}>
        <Icon name="x" size={14} />
      </button>
    </div>
  );
}

/** Top row: symmetric 3-column desktop bar with rail-aligned brand, nav controls, centered palette search, status cluster, and window controls */
export function TitleBar() {
  useLang();
  const canBack = useStore((s) => s.canBack);
  const canForward = useStore((s) => s.canForward);
  const hidden = useStore((s) => s.sidebarHidden);
  const transport = useStore((s) => s.transport);
  const [macFullscreen, setMacFullscreen] = useState(false);

  useEffect(() => {
    if (!customFrame || !isMac) return;
    let cancelled = false;
    let off: (() => void) | undefined;
    win().then(async (w) => {
      if (cancelled) return;
      const sync = async () => {
        try {
          const fs = await w.isFullscreen();
          if (!cancelled) setMacFullscreen(fs);
        } catch {
          /* ignore */
        }
      };
      await sync();
      if (cancelled) return;
      const unlisten = await w.onResized(() => {
        void sync();
      });
      if (cancelled) {
        unlisten();
      } else {
        off = unlisten;
      }
    });
    return () => {
      cancelled = true;
      off?.();
    };
  }, []);

  const showTitleBarBrand = shouldShowTitleBarBrand(customFrame, isMac, macFullscreen);

  useEffect(() => {
    const root = document.documentElement;
    root.dataset.tbBrand = showTitleBarBrand ? '1' : '0';
    return () => {
      delete root.dataset.tbBrand;
    };
  }, [showTitleBarBrand]);

  const drag = customFrame ? { 'data-tauri-drag-region': true } : {};

  return (
    <div
      className={`titlebar ${customFrame && isMac ? 'mac' : ''} ${macFullscreen ? 'fullscreen' : ''} ${customFrame ? 'framed' : ''} ${showTitleBarBrand ? 'has-brand' : ''}`}
      {...drag}
    >
      <div className="tb-left" {...drag}>
        {showTitleBarBrand && (
          <button
            type="button"
            className="tb-brand-btn"
            aria-label={APP_NAME}
            title={transport === 'closed' ? `${APP_NAME} · ${tx('offline')}` : APP_NAME}
            onClick={() => navigate({ kind: 'home' })}
          >
            <span className="tb-brand-mark">
              <img src="/icon.svg" alt="" width={20} height={20} />
              {transport === 'closed' && <span className="rail-offline-dot" />}
            </span>
          </button>
        )}
        <div className="tb-nav">
          <button
            type="button"
            title={hidden ? t('showSidebar', { mod: MOD }) : t('hideSidebar', { mod: MOD })}
            onClick={toggleSidebar}
          >
            <Icon name="sidebar" size={16} />
          </button>
          <button
            type="button"
            title={t('backAlt', { key: isMac ? '⌘[' : 'Alt+←' })}
            disabled={!canBack}
            onClick={goBack}
          >
            <Icon name="back" size={16} />
          </button>
          <button
            type="button"
            title={t('forwardAlt', { key: isMac ? '⌘]' : 'Alt+→' })}
            disabled={!canForward}
            onClick={goForward}
          >
            <Icon name="forward" size={16} />
          </button>
        </div>
        <div className="tb-drag-spacer" {...drag} />
      </div>

      <div className="tb-center">
        <button
          type="button"
          className="tb-search-btn"
          title={t('searchPaletteTip', { mod: MOD })}
          aria-label={t('searchPaletteTip', { mod: MOD })}
          onClick={() => setState({ palette: true })}
        >
          <Icon name="search" size={13} />
          <span className="tb-search-text truncate">{t('searchPlaceholder')}</span>
          <kbd className="tb-search-kbd">{`${MOD}+K`}</kbd>
        </button>
      </div>

      <div className="tb-right" {...drag}>
        <div className="tb-drag-spacer" {...drag} />
        <TitleBarStatus />
        {customFrame && !isMac && <WindowButtons />}
      </div>
    </div>
  );
}
