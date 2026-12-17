// Pure, asset-free built-in Bot avatar catalog and deterministic selection helpers.
// Kept free of Vite static asset imports so pure Node unit tests can import it directly.

export const BOT_AVATAR_META = [
  { id: 'panda', labelKey: 'avatarPanda' },
  { id: 'red-panda', labelKey: 'avatarRedPanda' },
  { id: 'capybara', labelKey: 'avatarCapybara' },
  { id: 'penguin', labelKey: 'avatarPenguin' },
  { id: 'raccoon', labelKey: 'avatarRaccoon' },
  { id: 'rabbit', labelKey: 'avatarRabbit' },
  { id: 'koala', labelKey: 'avatarKoala' },
  { id: 'frog', labelKey: 'avatarFrog' },
  { id: 'hedgehog', labelKey: 'avatarHedgehog' },
  { id: 'otter', labelKey: 'avatarOtter' },
  { id: 'corgi', labelKey: 'avatarCorgi' },
  { id: 'tiger', labelKey: 'avatarTiger' },
] as const;

export type BotAvatarMeta = (typeof BOT_AVATAR_META)[number];
export type BotAvatarId = BotAvatarMeta['id'];

export const DEFAULT_BOT_AVATAR_ID: BotAvatarId = 'panda';

const KNOWN_IDS = new Set<string>(BOT_AVATAR_META.map((a) => a.id));

/** FNV-1a 32-bit hash for deterministic fallback avatar selection on legacy Bots without a saved avatar. */
function hashString(input: string): number {
  let h = 2166136261;
  for (let i = 0; i < input.length; i++) {
    h ^= input.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return h >>> 0;
}

export function isKnownBotAvatarId(id?: string | null): id is BotAvatarId {
  return !!id && KNOWN_IDS.has(id.trim());
}

/** Resolve a Bot's effective built-in avatar id, falling back deterministically by `botId` when unset or unknown. */
export function resolveBotAvatarId(avatarId?: string | null, botId?: string | null): BotAvatarId {
  const key = avatarId?.trim();
  if (key && KNOWN_IDS.has(key)) {
    return key as BotAvatarId;
  }
  const seed = botId?.trim();
  if (seed) {
    return BOT_AVATAR_META[hashString(seed) % BOT_AVATAR_META.length].id;
  }
  return DEFAULT_BOT_AVATAR_ID;
}

/** Pick the first built-in avatar not yet used on a host, cycling cleanly once all presets are used. */
export function pickNextDefaultBotAvatar(
  existing: readonly { id?: string | null; avatar?: string | null }[],
): BotAvatarId {
  const used = new Set<string>();
  for (const item of existing) {
    used.add(resolveBotAvatarId(item.avatar, item.id));
  }
  for (const preset of BOT_AVATAR_META) {
    if (!used.has(preset.id)) return preset.id;
  }
  return BOT_AVATAR_META[existing.length % BOT_AVATAR_META.length].id;
}
