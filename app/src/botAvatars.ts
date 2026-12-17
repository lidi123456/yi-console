// Vite-bundled felt-plush animal built-in Bot avatar images paired with pure preset metadata.

import capybaraImg from './assets/bot-avatars/capybara.webp';
import corgiImg from './assets/bot-avatars/corgi.webp';
import frogImg from './assets/bot-avatars/frog.webp';
import hedgehogImg from './assets/bot-avatars/hedgehog.webp';
import koalaImg from './assets/bot-avatars/koala.webp';
import otterImg from './assets/bot-avatars/otter.webp';
import pandaImg from './assets/bot-avatars/panda.webp';
import penguinImg from './assets/bot-avatars/penguin.webp';
import rabbitImg from './assets/bot-avatars/rabbit.webp';
import raccoonImg from './assets/bot-avatars/raccoon.webp';
import redPandaImg from './assets/bot-avatars/red-panda.webp';
import tigerImg from './assets/bot-avatars/tiger.webp';
import {
  BOT_AVATAR_META,
  DEFAULT_BOT_AVATAR_ID,
  isKnownBotAvatarId,
  pickNextDefaultBotAvatar,
  resolveBotAvatarId,
  type BotAvatarId,
  type BotAvatarMeta,
} from './botAvatarIds';

export { DEFAULT_BOT_AVATAR_ID, isKnownBotAvatarId, pickNextDefaultBotAvatar, resolveBotAvatarId };
export type { BotAvatarId };

export type BotAvatarPreset = BotAvatarMeta & {
  src: string;
};

const AVATAR_SRCS: Record<BotAvatarId, string> = {
  panda: pandaImg,
  'red-panda': redPandaImg,
  capybara: capybaraImg,
  penguin: penguinImg,
  raccoon: raccoonImg,
  rabbit: rabbitImg,
  koala: koalaImg,
  frog: frogImg,
  hedgehog: hedgehogImg,
  otter: otterImg,
  corgi: corgiImg,
  tiger: tigerImg,
};

export const BOT_AVATARS: readonly BotAvatarPreset[] = BOT_AVATAR_META.map((m) => ({
  ...m,
  src: AVATAR_SRCS[m.id],
}));

const BY_ID = new Map<BotAvatarId, BotAvatarPreset>(BOT_AVATARS.map((a) => [a.id, a]));

export function resolveBotAvatar(avatarId?: string | null, botId?: string | null): BotAvatarPreset {
  const id = resolveBotAvatarId(avatarId, botId);
  return BY_ID.get(id) ?? BOT_AVATARS[0];
}
