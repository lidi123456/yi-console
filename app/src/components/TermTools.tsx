import { useEffect, useState } from 'react';
import { getT } from '../i18n';
import { isAppDark, useTheme } from '../theme';
import { lsGet, lsSet } from '../util';

const t = getT('terminalView');

export type TermScheme = 'auto' | 'dark' | 'light';
export interface TermPrefs {
  scheme: TermScheme;
  fontSize: number;
  macOptionIsMeta: boolean;
}

const PREFS_EVENT = 'ah:term-prefs';
const mobile = () => window.matchMedia('(max-width: 760px)').matches;

export function termPrefs(): TermPrefs {
  return {
    scheme: 'auto',
    fontSize: mobile() ? 12 : 13,
    macOptionIsMeta: true,
    ...lsGet<Partial<TermPrefs>>('term-prefs', {}),
  };
}

export function setTermPrefs(p: Partial<TermPrefs>) {
  lsSet('term-prefs', { ...termPrefs(), ...p });
  window.dispatchEvent(new Event(PREFS_EVENT));
}

export function useTermPrefs() {
  const [p, setP] = useState(termPrefs);
  useEffect(() => {
    const f = () => setP(termPrefs());
    window.addEventListener(PREFS_EVENT, f);
    return () => window.removeEventListener(PREFS_EVENT, f);
  }, []);
  return p;
}

/** auto follows the UI theme (which may in turn follow the system) */
export function isTermDark(scheme: TermScheme) {
  return scheme === 'dark' || (scheme === 'auto' && isAppDark());
}

/** Terminal color scheme and font size buttons, on the right of the status bar under the terminal */
export function TermTools() {
  const prefs = useTermPrefs();
  useTheme();
  const dark = isTermDark(prefs.scheme);
  return (
    <div className="term-tools">
      <button title={dark ? t('switchToLightTheme') : t('switchToDarkTheme')} onClick={() => setTermPrefs({ scheme: dark ? 'light' : 'dark' })}>
        {dark ? t('light') : t('dark')}
      </button>
      <button title={t('decreaseFontSize')} onClick={() => setTermPrefs({ fontSize: Math.max(10, prefs.fontSize - 1) })}>
        A−
      </button>
      <button title={t('increaseFontSize')} onClick={() => setTermPrefs({ fontSize: Math.min(24, prefs.fontSize + 1) })}>
        A+
      </button>
    </div>
  );
}
