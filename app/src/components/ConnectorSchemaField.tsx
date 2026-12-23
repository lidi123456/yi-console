// Shared typed JSON-Schema form controls for connectors and interactive auth steps.

import { useEffect, useState } from 'react';
import { getT, useLang } from '../i18n';
import { effectiveConnectorLocale, resolveSchemaFieldText } from '../connectorI18n';
import type { SchemaProp } from '../bots';

const t = getT('bots');

function parseNumericValue(v: unknown, integer: boolean): number | null {
  if (typeof v === 'number') {
    if (!Number.isFinite(v)) return null;
    const n = integer ? Math.trunc(v) : v;
    return n === 0 ? 0 : n;
  }
  if (typeof v === 'string') {
    const trimmed = v.trim();
    if (!trimmed) return null;
    const n = Number(trimmed);
    if (!Number.isFinite(n)) return null;
    const norm = integer ? Math.trunc(n) : n;
    return norm === 0 ? 0 : norm;
  }
  return null;
}

function formatNumericValue(v: unknown): string {
  if (typeof v === 'number' && Number.isFinite(v)) return String(v === 0 ? 0 : v);
  if (typeof v === 'string') return v;
  return '';
}

const INT_DRAFT_RE = /^-?\d*$/;
const NUM_DRAFT_RE = /^(?:-?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d*)?|-?\.?)$/;

function SchemaNumberField({
  labelText,
  description,
  placeholder,
  prop,
  value,
  required,
  onChange,
  onClear,
}: {
  labelText: string;
  description?: string;
  placeholder: string;
  prop: SchemaProp;
  value: unknown;
  required?: boolean;
  onChange: (nextVal: unknown) => void;
  onClear: () => void;
}) {
  const isInteger = prop.type === 'integer';
  const [draft, setDraft] = useState<string>(() => formatNumericValue(value));

  useEffect(() => {
    const extNum = parseNumericValue(value, isInteger);
    setDraft((cur) => {
      const curNum = parseNumericValue(cur, isInteger);
      if (extNum !== null && extNum === curNum) return cur;
      return formatNumericValue(value);
    });
  }, [value, isInteger]);

  return (
    <div className="field">
      <label className="small">
        {labelText}
        {required && <span className="conn-req">*</span>}
      </label>
      <input
        type="text"
        inputMode={isInteger ? 'numeric' : 'decimal'}
        autoComplete="off"
        value={draft}
        placeholder={placeholder}
        onChange={(e) => {
          const rawVal = e.target.value;
          const allowed = isInteger ? INT_DRAFT_RE : NUM_DRAFT_RE;
          if (!allowed.test(rawVal)) {
            return;
          }
          setDraft(rawVal);
          const trimmed = rawVal.trim();
          if (trimmed === '') {
            onClear();
            return;
          }
          if (trimmed === '-' || trimmed === '.' || trimmed === '-.' || /[eE][+-]?$/.test(trimmed)) {
            return;
          }
          const num = Number(trimmed);
          if (Number.isFinite(num)) {
            const next = isInteger ? Math.trunc(num) : num;
            onChange(next === 0 ? 0 : next);
          }
        }}
        onBlur={() => {
          setDraft(formatNumericValue(value));
        }}
      />
      {description && <span className="muted small">{description}</span>}
    </div>
  );
}

/** Shared typed JSON-Schema form control (boolean checkbox, enum select, number/integer input, text/secret input). */
export function SchemaField({
  fieldKey,
  prop,
  value,
  required,
  onChange,
  onClear,
}: {
  fieldKey: string;
  prop: SchemaProp;
  value: unknown;
  required?: boolean;
  onChange: (nextVal: unknown) => void;
  onClear: () => void;
}) {
  const [langPref, lang] = useLang();
  const locale = effectiveConnectorLocale(
    langPref,
    lang,
    typeof navigator !== 'undefined' ? navigator.language : undefined,
  );
  const resolved = resolveSchemaFieldText(prop, fieldKey, locale);
  const labelText = resolved.title;
  const description = resolved.description;
  const placeholder = resolved.placeholder ?? (prop.default !== undefined ? String(prop.default) : '');

  if (prop.type === 'boolean') {
    const checked =
      typeof value === 'boolean' ? value : typeof prop.default === 'boolean' ? prop.default : false;
    return (
      <div className="field">
        <label className="row check small">
          <input
            type="checkbox"
            checked={checked}
            onChange={(e) => onChange(e.target.checked)}
          />
          <span>
            {labelText}
            {required && <span className="conn-req">*</span>}
          </span>
        </label>
        {description && <span className="muted small">{description}</span>}
      </div>
    );
  }

  if (Array.isArray(prop.enum) && prop.enum.length > 0) {
    const rawOpts = prop.enum.map((v) => String(v));
    const strVal = value !== undefined && value !== null ? String(value) : '';
    const hasEmptyOption = rawOpts.includes('');
    const valueInOpts = rawOpts.includes(strVal);
    return (
      <div className="field">
        <label className="small">
          {labelText}
          {required && <span className="conn-req">*</span>}
        </label>
        <select
          value={valueInOpts ? strVal : ''}
          onChange={(e) => {
            const rawVal = e.target.value;
            if (rawVal === '' && !hasEmptyOption) {
              onClear();
              return;
            }
            if (prop.type === 'number' || prop.type === 'integer') {
              const num = Number(rawVal);
              if (Number.isFinite(num)) {
                onChange(prop.type === 'integer' ? Math.trunc(num) : num);
                return;
              }
            }
            onChange(rawVal);
          }}
        >
          {(!required || !valueInOpts) && !hasEmptyOption && (
            <option value="">{t('notSet')}</option>
          )}
          {rawOpts.map((opt) => (
            <option key={opt} value={opt}>
              {opt}
            </option>
          ))}
        </select>
        {description && <span className="muted small">{description}</span>}
      </div>
    );
  }

  if (prop.type === 'number' || prop.type === 'integer') {
    return (
      <SchemaNumberField
        labelText={labelText}
        description={description}
        placeholder={placeholder}
        prop={prop}
        value={value}
        required={required}
        onChange={onChange}
        onClear={onClear}
      />
    );
  }

  return (
    <div className="field">
      <label className="small">
        {labelText}
        {required && <span className="conn-req">*</span>}
      </label>
      <input
        type={prop['x-secret'] ? 'password' : 'text'}
        value={value !== undefined && value !== null ? String(value) : ''}
        placeholder={placeholder}
        onChange={(e) => onChange(e.target.value)}
      />
      {description && <span className="muted small">{description}</span>}
    </div>
  );
}
