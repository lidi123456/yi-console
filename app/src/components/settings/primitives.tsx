import type { ReactNode } from 'react';
import { getT } from '../../i18n';
import { Icon, type IconName } from '../Icon';

const ts = getT('settingsSpace');

export function Switch({
  checked,
  onChange,
  disabled,
  ariaLabel,
}: {
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  ariaLabel?: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      className={`ss-switch ${checked ? 'on' : ''}`}
      onClick={() => !disabled && onChange(!checked)}
    >
      <i />
    </button>
  );
}

export function StatusPill({
  tone = 'muted',
  dot,
  icon,
  children,
}: {
  tone?: 'ok' | 'warn' | 'err' | 'info' | 'muted';
  dot?: boolean;
  icon?: IconName;
  children: ReactNode;
}) {
  return (
    <span className={`ss-pill ss-pill-${tone}`}>
      {dot && <span className={`ss-dot ss-dot-${tone}`} />}
      {icon && <Icon name={icon} size={11} />}
      {children}
    </span>
  );
}

export function Segmented<T extends string>({
  value,
  options,
  onChange,
  disabled,
  fullWidth,
}: {
  value: T;
  options: readonly (readonly [T, string] | readonly [T, string, boolean])[];
  onChange: (v: T) => void;
  disabled?: boolean;
  fullWidth?: boolean;
}) {
  return (
    <div className={`ss-seg ${fullWidth ? 'full' : ''} ${disabled ? 'disabled' : ''}`}>
      {options.map(([v, label, optDisabled]) => (
        <button
          key={v}
          type="button"
          disabled={disabled || optDisabled}
          className={value === v ? 'active' : ''}
          onClick={() => onChange(v)}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

export function SettingPageHeader({
  title,
  subtitle,
  right,
}: {
  title: ReactNode;
  subtitle?: ReactNode;
  right?: ReactNode;
}) {
  return (
    <header className="ss-hd">
      <div className="grow min0">
        <h1>{title}</h1>
        {subtitle && <div className="ss-hd-sub">{subtitle}</div>}
      </div>
      {right && <div className="ss-hd-right">{right}</div>}
    </header>
  );
}

export function SettingSection({
  title,
  icon,
  right,
  first,
  children,
}: {
  title: ReactNode;
  icon?: IconName;
  right?: ReactNode;
  first?: boolean;
  children: ReactNode;
}) {
  return (
    <section className={`ss-section ${first ? 'first' : ''}`}>
      <div className="ss-sec-head">
        {icon && <Icon name={icon} size={13} />}
        <span>{title}</span>
        {right && <div className="ss-sec-right">{right}</div>}
      </div>
      <div className="ss-card">{children}</div>
    </section>
  );
}

export function SettingRow({
  title,
  desc,
  sub,
  disabled,
  stack,
  children,
}: {
  title: ReactNode;
  desc?: ReactNode;
  sub?: boolean;
  disabled?: boolean;
  stack?: boolean;
  children?: ReactNode;
}) {
  return (
    <div className={`ss-row ${sub ? 'sub' : ''} ${disabled ? 'disabled' : ''} ${stack ? 'stack' : ''}`}>
      <div className="ss-row-lbl">
        <div className="ss-row-title">{title}</div>
        {desc && <div className="ss-row-desc">{desc}</div>}
      </div>
      {children && <div className="ss-row-ctrl">{children}</div>}
    </div>
  );
}

export function DirtySaveBar({
  label,
  busy,
  saveLabel,
  onDiscard,
  onSave,
}: {
  label?: string;
  busy?: boolean;
  saveLabel?: string;
  onDiscard: () => void;
  onSave: () => void;
}) {
  return (
    <div className="ss-savebar" role="region" aria-live="polite">
      <Icon name="edit" size={14} />
      <span className="ss-savebar-lbl">{label ?? ts('unsavedChanges')}</span>
      <button type="button" className="ss-sb-btn" disabled={busy} onClick={onDiscard}>
        {ts('discard')}
      </button>
      <button type="button" className="ss-sb-btn primary" disabled={busy} onClick={onSave}>
        {busy ? ts('saving') : saveLabel ?? ts('saveAndRedetect')}
      </button>
    </div>
  );
}
