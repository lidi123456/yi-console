import { getT } from '../i18n';
import { resolveBotAvatar } from '../botAvatars';
import { Icon } from './Icon';

const t = getT('bots');

/** Circular built-in Bot avatar badge; supports optional click-to-edit affordance for headers and detail views. */
export function BotAvatar({
  avatar,
  botId,
  name,
  size = 20,
  editable = false,
  onClick,
  className = '',
  title,
}: {
  avatar?: string | null;
  botId?: string | null;
  name?: string | null;
  size?: number;
  editable?: boolean;
  onClick?: () => void;
  className?: string;
  title?: string;
}) {
  const preset = resolveBotAvatar(avatar, botId);
  const label = title ?? (editable ? t('changeAvatar') : name?.trim() || t(preset.labelKey));
  const style = { width: size, height: size };

  if (onClick) {
    return (
      <button
        type="button"
        className={`bot-avatar is-clickable ${editable ? 'is-editable' : ''} ${className}`.trim()}
        style={style}
        title={label}
        aria-label={label}
        onClick={(e) => {
          e.stopPropagation();
          onClick();
        }}
      >
        <img src={preset.src} alt="" width={size} height={size} draggable={false} decoding="async" />
        {editable && (
          <span className="bot-avatar-edit-badge" aria-hidden="true">
            <Icon name="edit" size={Math.max(8, Math.round(size * 0.3))} />
          </span>
        )}
      </button>
    );
  }

  return (
    <span
      className={`bot-avatar ${className}`.trim()}
      style={style}
      title={title}
      aria-hidden={title ? undefined : true}
    >
      <img src={preset.src} alt="" width={size} height={size} draggable={false} decoding="async" />
    </span>
  );
}
