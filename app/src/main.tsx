import { createRoot } from 'react-dom/client';
import { App } from './App';
import { consumePendingAndroidNav, errorToast, loadClientSettings, refreshHosts, startEventLoop } from './store';
import { initTransport } from './transport';
import { prewarmDropListener } from './dropFiles';
// Inter (variable, latin subsets via unicode-range) is bundled; CJK falls back to the system fonts in --font
import '@fontsource-variable/inter';
import './styles.css';
import './back';
import './scrollbars';
import { initTheme } from './theme';
import { initFontPrefs } from './fontPrefs';
import { initLang } from './i18n';
import { isMobileApp, openUrl, openUrlExternal } from './components/PortsView';
import { isTouchContextMenu, openMenu } from './components/Overlay';
import { writeClipboard } from './clipboard';
import { getT } from './i18n';
import { startUpdateChecks } from './update';

const t = getT('main');

// Only app-generated blob:/data: download links may bypass guardLink; never allow http(s): or relative links with `download` to navigate the main WebView.
function isAllowedDownloadHref(rawHref: string, resolvedHref: string): boolean {
  return /^(blob|data):/i.test(rawHref.trim()) && /^(blob|data):/i.test(resolvedHref.trim());
}

// Links in the page (AI replies, Markdown preview, etc.) never navigate inside the app window: external URLs open in the system browser,
// anything else (relative paths, file:, etc.) is blocked, otherwise the whole app would be replaced by that page.
// Clicks components already handled (preventDefault, e.g. relative links in the Markdown preview) are left alone;
// only blob:/data: download links are exempted from preventDefault.
function guardLink(e: MouseEvent) {
  if (e.defaultPrevented || (e.type === 'auxclick' && e.button !== 1)) return;
  const a = (e.target as Element | null)?.closest?.('a[href]') as HTMLAnchorElement | null;
  if (!a) return;
  const href = a.getAttribute('href') ?? '';
  if (e.type === 'click' && a.hasAttribute('download') && isAllowedDownloadHref(href, a.href)) return;
  if (href.startsWith('#')) return;
  e.preventDefault();
  // Test the href as written: a.href is resolved against the page, so /path/file.md would become http://tauri.localhost/path/file.md
  if (/^(https?|mailto):/i.test(href.trim())) openUrl(a.href);
}
document.addEventListener('click', guardLink);
document.addEventListener('auxclick', guardLink);

// Prevent unhandled OS file drops outside explicit drop zones (Settings, Sidebar, TitleBar, modals)
// from triggering default WKWebView / WebView2 navigation to `file:///...`, which replaces the app UI.
function guardFileDrop(e: DragEvent) {
  if (e.defaultPrevented || !e.dataTransfer?.types?.includes('Files')) return;
  e.preventDefault();
  if (e.type === 'dragover') e.dataTransfer.dropEffect = 'none';
}
window.addEventListener('dragover', guardFileDrop);
window.addEventListener('drop', guardFileDrop);

// Right-click on a link (long press on mobile): open, open in another browser, copy link. Handled before the global edit menu
function linkMenu(e: MouseEvent) {
  if (e.defaultPrevented) return;
  const target = e.target instanceof Element ? e.target : (e.target as Node | null)?.parentElement ?? null;
  const a = target?.closest?.('a[href]') as HTMLAnchorElement | null;
  if (!a || a.hasAttribute('download') || !/^https?:/i.test((a.getAttribute('href') ?? '').trim())) return;
  const url = a.href;
  const sel = window.getSelection()?.toString() ?? '';
  // On touch screens, if the user already dragged a multi-word text selection across prose, keep the OS selection callout
  if (isTouchContextMenu(e) && sel.trim() && sel.trim() !== (a.textContent ?? '').trim()) return;
  openMenu(e, [
    { label: isMobileApp ? t('openInApp') : t('openInBrowser'), icon: 'globe', run: () => openUrl(url) },
    ...(isMobileApp ? [{ label: t('openInAnotherBrowser'), icon: 'external', run: () => openUrlExternal(url) }] : []),
    { label: t('copyLink'), icon: 'copy', run: () => writeClipboard(url) },
    ...(sel.trim() ? ['-' as const, { label: t('copy'), icon: 'copy', run: () => writeClipboard(sel) }] : []),
  ]);
}
document.addEventListener('contextmenu', linkMenu, true);

initTheme();
initFontPrefs();
initLang();
startEventLoop();
startUpdateChecks();
prewarmDropListener();
createRoot(document.getElementById('root')!).render(<App />);

initTransport()
  .then(() => {
    loadClientSettings();
    return refreshHosts();
  })
  .catch(errorToast)
  .finally(() => consumePendingAndroidNav());
