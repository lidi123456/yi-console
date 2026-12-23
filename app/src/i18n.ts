import { useEffect, useState } from 'react';
import i18next from 'i18next';
import { lsGet, lsSet } from './util';
import { resources } from './locales';
import { isErrorDetail, RPC_ERR, rpcErrorCode, rpcErrorDetail, rpcErrorMessage, type ErrorDetail } from './rpcError';
import { registerLocalHostLabelResolver, registerToolLabelResolver } from './types';

// UI language: follow system / Chinese / English, stored in local localStorage.

export type LangPref = 'auto' | 'zh' | 'en';
export type Lang = 'zh' | 'en';

const KEY = 'ui-lang';
const EVENT = 'ah:lang';

export function getLangPref(): LangPref {
  return lsGet<LangPref>(KEY, 'auto');
}

export function getLang(): Lang {
  const p = getLangPref();
  if (p === 'zh' || p === 'en') return p;
  const sys = typeof navigator !== 'undefined' ? navigator.language || '' : 'en';
  return /^zh/i.test(sys) ? 'zh' : 'en';
}

export function isEn(): boolean {
  return getLang() === 'en';
}

// Resources are bundled, so init and changeLanguage complete synchronously
i18next.init({
  resources,
  lng: getLang(),
  fallbackLng: 'en',
  ns: Object.keys(resources.en),
  defaultNS: false,
  initAsync: false,
  interpolation: { escapeValue: false }, // React escapes already
});

registerToolLabelResolver((tool) => {
  if (tool === 'shell') return String(i18next.t('toolShell', { ns: 'util' }));
  if (tool === 'files') return String(i18next.t('toolFiles', { ns: 'util' }));
  if (tool === 'browser') return String(i18next.t('toolBrowser', { ns: 'util' }));
  return undefined;
});

registerLocalHostLabelResolver(() => String(i18next.t('localHost', { ns: 'util' })));

/** Translator for one namespace (one JSON file per language), usable outside components:
 *    const t = getT('palette');  t('host.files', { name })
 *  Keys and {{placeholders}} are type-checked against the English file (see locales/i18next.d.ts). The language is
 *  resolved on every call, so a module-level t follows language changes. */
export function getT<N extends keyof typeof resources.en>(ns: N) {
  return i18next.getFixedT(null, ns);
}

function apply() {
  if (i18next.language !== getLang()) i18next.changeLanguage(getLang());
  if (typeof document === 'undefined') return;
  document.documentElement.lang = isEn() ? 'en' : 'zh-CN';
}

export function setLangPref(p: LangPref) {
  lsSet(KEY, p);
  apply();
  window.dispatchEvent(new Event(EVENT));
}

export function initLang() {
  apply();
  if (typeof window !== 'undefined') {
    window.addEventListener('languagechange', () => {
      apply();
      window.dispatchEvent(new Event(EVENT));
    });
  }
}

/** Re-render when the language setting changes; returns [setting, effective language] */
export function useLang(): [LangPref, Lang] {
  const [, bump] = useState(0);
  useEffect(() => {
    const f = () => bump((n) => n + 1);
    window.addEventListener(EVENT, f);
    return () => window.removeEventListener(EVENT, f);
  }, []);
  return [getLangPref(), getLang()];
}

export function onLangChange(f: () => void): () => void {
  window.addEventListener(EVENT, f);
  return () => window.removeEventListener(EVENT, f);
}

const RPC_CODE_KEYS: Record<number, string> = {
  [RPC_ERR.INTERNAL]: 'rpc.internal',
  [RPC_ERR.METHOD_NOT_FOUND]: 'rpc.methodNotFound',
  [RPC_ERR.INVALID_PARAMS]: 'rpc.invalidParams',
  [RPC_ERR.CONFLICT]: 'rpc.conflict',
  [RPC_ERR.ALREADY_EXISTS]: 'rpc.alreadyExists',
  [RPC_ERR.NOT_FOUND]: 'rpc.notFound',
  [RPC_ERR.PAIRING_INVALID]: 'rpc.pairingInvalid',
  [RPC_ERR.BRANCH_NOT_MERGED]: 'rpc.branchNotMerged',
  [RPC_ERR.BUSY]: 'rpc.busy',
  [RPC_ERR.UNSUPPORTED]: 'rpc.unsupported',
  [RPC_ERR.UNAUTHORIZED]: 'rpc.unauthorized',
  [RPC_ERR.FORBIDDEN]: 'rpc.forbidden',
  [RPC_ERR.TIMEOUT]: 'rpc.timeout',
  [RPC_ERR.DISCONNECTED]: 'rpc.disconnected',
};

function resolveParams(params: Record<string, unknown> | undefined, depth: number): Record<string, unknown> {
  if (!params || depth > 4) return {};
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(params)) {
    if (isErrorDetail(v)) {
      out[k] = formatErrorDetail(v, '', depth + 1);
    } else {
      out[k] = v;
    }
  }
  return out;
}

/** Localize a structured `ErrorDetail` (`{ key, params }`) using the `errors` i18n namespace. */
export function formatErrorDetail(detail: ErrorDetail | null | undefined, fallback = '', depth = 0): string {
  if (!detail || !detail.key) return fallback;
  if (i18next.exists(detail.key, { ns: 'errors' })) {
    const translate = i18next.t as unknown as (key: string, opts: Record<string, unknown>) => string;
    return String(translate(detail.key, { ns: 'errors', ...resolveParams(detail.params, depth) }));
  }
  return fallback || detail.key;
}

/** Read a raw string resource from a specific language bundle (e.g. native language names or cross-language hint tokens). */
export function getLocaleResource(lang: Lang, ns: string, key: string): string {
  const val = i18next.getResource(lang, ns, key);
  return typeof val === 'string' ? val : '';
}

/** Localize an error key (with optional params) or a structured error object / fallback message. */
export function trKey(key: string | null | undefined, fallback = '', params?: Record<string, unknown>): string {
  if (!key) return fallback;
  return formatErrorDetail({ key, params }, fallback);
}

/**
 * Localize an error or message from the backend/runtime using its structured `ErrorDetail` (`key` + `params`),
 * falling back to its numeric JSON-RPC error code when no detail is present, or the raw English message.
 */
export function trErr(input: unknown, explicitDetail?: ErrorDetail | null): string {
  if (explicitDetail && isErrorDetail(explicitDetail)) {
    const fallback = typeof input === 'string' ? input : input ? rpcErrorMessage(input) : '';
    return formatErrorDetail(explicitDetail, fallback);
  }
  if (input == null) return '';
  if (typeof input === 'string') return input;
  const detail = rpcErrorDetail(input);
  const fallback = rpcErrorMessage(input);
  if (detail) return formatErrorDetail(detail, fallback);
  const code = rpcErrorCode(input);
  if (code !== undefined && !fallback) {
    const key = RPC_CODE_KEYS[code];
    if (key) return formatErrorDetail({ key }, fallback);
  }
  return fallback;
}
