// Pure i18n resolution helpers for YCP connector manifests and JSON-Schema config fields.
// Kept free of React/DOM/i18next imports so Node unit tests can import it directly.

export interface SchemaFieldLocaleText {
  title?: string;
  description?: string;
  placeholder?: string;
}

export interface ConnectorSetupI18n {
  modeLabel?: string;
  summary?: string;
  steps?: string[];
}

export interface ConnectorManifestI18n {
  name?: string;
  groupName?: string;
  description?: string;
  setup?: ConnectorSetupI18n;
}

export interface LocalizableSchemaProp {
  title?: string;
  description?: string;
  'x-placeholder'?: string;
  'x-i18n'?: Record<string, SchemaFieldLocaleText>;
}

export interface LocalizableManifest {
  name?: string;
  groupName?: string;
  description?: string;
  setup?: {
    modeLabel?: string;
    summary?: string;
    steps?: string[];
  };
  i18n?: Record<string, ConnectorManifestI18n>;
}

export interface ResolvedSchemaFieldText {
  title: string;
  description?: string;
  placeholder?: string;
}

const FORBIDDEN_KEYS = new Set(['__proto__', 'constructor', 'prototype']);
const TRAD_ZH_SUBTAGS = new Set(['hant', 'tw', 'hk', 'mo']);
const TRAD_ZH_PREF = ['zh-tw', 'zh-hant', 'zh-hant-tw', 'zh-hk', 'zh-hant-hk', 'zh-mo', 'zh-hant-mo'];
const SIMP_ZH_PREF = ['zh-cn', 'zh-hans', 'zh-hans-cn'];
const EN_PREF = ['en-us', 'en-gb'];

function isPlainRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function nonEmptyString(v: unknown): string | undefined {
  if (typeof v !== 'string') return undefined;
  const trimmed = v.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

function nonEmptyStringArray(v: unknown): string[] | undefined {
  if (!Array.isArray(v)) return undefined;
  const cleaned = v
    .map((item) => nonEmptyString(item))
    .filter((item): item is string => item !== undefined);
  return cleaned.length > 0 ? cleaned : undefined;
}

function normalizeLocaleTag(raw: string): string {
  return raw.trim().replace(/_/g, '-').toLowerCase();
}

function getSetupRecord(entry: ConnectorManifestI18n): ConnectorSetupI18n | undefined {
  return isPlainRecord(entry.setup) ? (entry.setup as ConnectorSetupI18n) : undefined;
}

function firstString<T>(entries: T[], pick: (entry: T) => unknown): string | undefined {
  for (const entry of entries) {
    const val = nonEmptyString(pick(entry));
    if (val !== undefined) return val;
  }
  return undefined;
}

function firstStringArray<T>(entries: T[], pick: (entry: T) => unknown): string[] | undefined {
  for (const entry of entries) {
    const val = nonEmptyStringArray(pick(entry));
    if (val !== undefined) return val;
  }
  return undefined;
}

/**
 * Determine the effective BCP 47 locale tag for connector manifest resolution.
 * When the UI preference is `'auto'` and the system locale shares the same primary
 * language subtag as the resolved UI language (e.g. `zh-TW` with UI `zh`), preserve
 * the regional tag so third-party manifests can specialize regional variants while
 * cleanly falling back to the primary language (`zh` / `en`).
 */
export function effectiveConnectorLocale(
  pref: 'auto' | 'zh' | 'en',
  uiLang: 'zh' | 'en',
  systemLang?: string,
): string {
  if (pref === 'auto' && typeof systemLang === 'string') {
    const normSys = normalizeLocaleTag(systemLang);
    if (normSys === uiLang || normSys.startsWith(`${uiLang}-`)) {
      return normSys;
    }
  }
  return uiLang;
}

/**
 * Return all matching locale entries in BCP 47 priority order so partial regional
 * overrides (e.g. `zh-TW` overriding only `title`) inherit omitted fields from
 * parent/sibling locales (e.g. `zh`) before falling back to base strings.
 *
 * Priority order:
 *   1. Exact normalized match (e.g. `zh-hant-tw` -> `zh-Hant-TW` / `zh_Hant_TW`)
 *   2. Script-elided region match for 3+ subtags (e.g. `zh-hant-tw` -> `zh-tw`)
 *   3. Progressive parent subtag prefixes (e.g. `zh-hant` -> `zh`)
 *      For Traditional Chinese tags (`hant`/`tw`/`hk`/`mo`), Traditional sibling tags
 *      are tried before bare `zh` and Simplified Chinese tags.
 *   4. Same-primary regional fallbacks (e.g. `zh` -> `zh-cn`/`zh-hans`, `en` -> `en-us`/`en-gb`)
 */
export function pickLocaleEntries<T>(
  map: Record<string, T> | null | undefined,
  locale: string,
): T[] {
  if (!isPlainRecord(map)) return [];
  const norm = normalizeLocaleTag(locale);
  if (!norm) return [];

  const entries: { normKey: string; value: T }[] = [];
  for (const key of Object.keys(map)) {
    if (FORBIDDEN_KEYS.has(key)) continue;
    const normKey = normalizeLocaleTag(key);
    if (!normKey) continue;
    const value = map[key];
    if (!isPlainRecord(value)) continue;
    entries.push({ normKey, value: value as T });
  }
  if (entries.length === 0) return [];

  const parts = norm.split('-').filter(Boolean);
  const primary = parts[0];
  if (!primary) return [];

  const isTraditionalZh =
    primary === 'zh' && parts.slice(1).some((sub) => TRAD_ZH_SUBTAGS.has(sub));

  const candidateOrder: string[] = [];
  const addCandidate = (tag: string) => {
    if (tag && !candidateOrder.includes(tag)) candidateOrder.push(tag);
  };

  // 1. Exact tag.
  addCandidate(parts.join('-'));

  // 2. Script-elided region tag (e.g. zh-hant-tw -> zh-tw, zh-hans-cn -> zh-cn).
  if (parts.length >= 3 && parts[1].length === 4) {
    addCandidate(`${parts[0]}-${parts[2]}`);
  }

  if (isTraditionalZh) {
    // 3a. Parent prefixes keeping at least 2 subtags (e.g. zh-hant), then Traditional siblings,
    //     then bare zh, then Simplified fallbacks.
    for (let len = parts.length - 1; len >= 2; len--) {
      addCandidate(parts.slice(0, len).join('-'));
    }
    for (const tag of TRAD_ZH_PREF) addCandidate(tag);
    addCandidate('zh');
    for (const tag of SIMP_ZH_PREF) addCandidate(tag);
  } else {
    // 3b. Progressive parent prefixes down to bare primary language.
    for (let len = parts.length - 1; len >= 1; len--) {
      addCandidate(parts.slice(0, len).join('-'));
    }
    if (primary === 'zh') {
      for (const tag of SIMP_ZH_PREF) addCandidate(tag);
    } else if (primary === 'en') {
      for (const tag of EN_PREF) addCandidate(tag);
    }
  }

  // 4. Deterministic alphabetical tail for any remaining same-primary regional keys.
  const regional = entries
    .filter((e) => e.normKey.startsWith(`${primary}-`))
    .sort((a, b) => a.normKey.localeCompare(b.normKey));
  for (const r of regional) addCandidate(r.normKey);

  const result: T[] = [];
  const seenKeys = new Set<string>();
  for (const tag of candidateOrder) {
    if (seenKeys.has(tag)) continue;
    const hit = entries.find((e) => e.normKey === tag);
    if (hit) {
      seenKeys.add(tag);
      result.push(hit.value);
    }
  }
  return result;
}

/** Pick the single highest-priority locale entry from a BCP 47 keyed map. */
export function pickLocaleEntry<T>(
  map: Record<string, T> | null | undefined,
  locale: string,
): T | undefined {
  return pickLocaleEntries(map, locale)[0];
}

/** Resolve localized UI text (`title`, `description`, `placeholder`) for a JSON Schema property. */
export function resolveSchemaFieldText(
  prop: LocalizableSchemaProp | null | undefined,
  fieldKey: string,
  locale: string,
): ResolvedSchemaFieldText {
  const entries = pickLocaleEntries<SchemaFieldLocaleText>(prop?.['x-i18n'], locale);
  const title = firstString(entries, (e) => e.title) ?? nonEmptyString(prop?.title) ?? fieldKey;
  const description = firstString(entries, (e) => e.description) ?? nonEmptyString(prop?.description);
  const placeholder = firstString(entries, (e) => e.placeholder) ?? nonEmptyString(prop?.['x-placeholder']);
  return {
    title,
    ...(description !== undefined ? { description } : {}),
    ...(placeholder !== undefined ? { placeholder } : {}),
  };
}

/** Map raw configSchema field keys (e.g. from backend validation errors) to localized titles. */
export function formatMissingSchemaFields(
  missingKeys: string[],
  properties: Record<string, LocalizableSchemaProp> | null | undefined,
  locale: string,
): string[] {
  return missingKeys.map((raw) => {
    const key = raw.trim();
    if (!key) return raw;
    const prop =
      properties && !FORBIDDEN_KEYS.has(key) && Object.prototype.hasOwnProperty.call(properties, key)
        ? properties[key]
        : undefined;
    return prop ? resolveSchemaFieldText(prop, key, locale).title : key;
  });
}

/** Resolve localized display name for an app group from `manifest.i18n` (returns undefined when absent). */
export function resolveManifestGroupName(
  manifest: LocalizableManifest | null | undefined,
  locale: string,
): string | undefined {
  const entries = pickLocaleEntries<ConnectorManifestI18n>(manifest?.i18n, locale);
  return firstString(entries, (e) => e.groupName) ?? firstString(entries, (e) => e.name);
}

/** Resolve localized manifest name from `manifest.i18n` (returns undefined when absent). */
export function resolveManifestName(
  manifest: LocalizableManifest | null | undefined,
  locale: string,
): string | undefined {
  const entries = pickLocaleEntries<ConnectorManifestI18n>(manifest?.i18n, locale);
  return firstString(entries, (e) => e.name) ?? firstString(entries, (e) => e.groupName);
}

/** Resolve localized app value summary/description from `manifest.i18n` (returns undefined when absent). */
export function resolveManifestSummary(
  manifest: LocalizableManifest | null | undefined,
  locale: string,
): string | undefined {
  const entries = pickLocaleEntries<ConnectorManifestI18n>(manifest?.i18n, locale);
  return (
    firstString(entries, (e) => getSetupRecord(e)?.summary) ??
    firstString(entries, (e) => e.description)
  );
}

/** Resolve localized variant mode label strictly from `manifest.i18n.<lang>.setup.modeLabel`. */
export function resolveManifestModeLabel(
  manifest: LocalizableManifest | null | undefined,
  locale: string,
): string | undefined {
  const entries = pickLocaleEntries<ConnectorManifestI18n>(manifest?.i18n, locale);
  return firstString(entries, (e) => getSetupRecord(e)?.modeLabel);
}

/** Resolve localized guided setup steps from `manifest.i18n` (returns undefined when absent). */
export function resolveManifestSteps(
  manifest: LocalizableManifest | null | undefined,
  locale: string,
): string[] | undefined {
  const entries = pickLocaleEntries<ConnectorManifestI18n>(manifest?.i18n, locale);
  return firstStringArray(entries, (e) => getSetupRecord(e)?.steps);
}
