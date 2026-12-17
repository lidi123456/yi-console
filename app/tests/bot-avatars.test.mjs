import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';
import {
  BOT_AVATAR_META,
  DEFAULT_BOT_AVATAR_ID,
  isKnownBotAvatarId,
  pickNextDefaultBotAvatar,
  resolveBotAvatarId,
} from '../src/botAvatarIds.ts';

const appDir = path.resolve(import.meta.dirname, '..');
const assetsDir = path.join(appDir, 'src', 'assets', 'bot-avatars');
const enBots = JSON.parse(fs.readFileSync(path.join(appDir, 'src', 'locales', 'en', 'bots.json'), 'utf8'));
const zhBots = JSON.parse(fs.readFileSync(path.join(appDir, 'src', 'locales', 'zh', 'bots.json'), 'utf8'));

describe('built-in Bot avatar catalog', () => {
  test('all preset IDs are valid slugs with real WebP assets and bilingual labels', () => {
    assert.ok(BOT_AVATAR_META.length >= 12);
    const seen = new Set();
    for (const item of BOT_AVATAR_META) {
      assert.match(item.id, /^[a-z0-9][a-z0-9_-]{0,31}$/, `invalid preset slug: ${item.id}`);
      assert.ok(!seen.has(item.id), `duplicate preset id: ${item.id}`);
      seen.add(item.id);

      const filePath = path.join(assetsDir, `${item.id}.webp`);
      assert.ok(fs.existsSync(filePath), `missing asset file: ${filePath}`);
      const buf = fs.readFileSync(filePath);
      assert.ok(buf.length > 4000, `asset ${item.id}.webp unexpectedly tiny (${buf.length} bytes)`);
      assert.equal(buf.subarray(0, 4).toString('ascii'), 'RIFF', `${item.id}.webp missing RIFF header`);
      assert.equal(buf.subarray(8, 12).toString('ascii'), 'WEBP', `${item.id}.webp missing WEBP signature`);

      assert.equal(typeof enBots[item.labelKey], 'string', `missing en bots key ${item.labelKey}`);
      assert.equal(typeof zhBots[item.labelKey], 'string', `missing zh bots key ${item.labelKey}`);
      assert.ok(enBots[item.labelKey].trim().length > 0);
      assert.ok(zhBots[item.labelKey].trim().length > 0);
    }
  });

  test('resolveBotAvatarId honors known IDs and falls back deterministically by botId', () => {
    assert.ok(isKnownBotAvatarId('panda'));
    assert.ok(!isKnownBotAvatarId('nonexistent'));
    assert.equal(resolveBotAvatarId('corgi', 'bot_123'), 'corgi');
    assert.equal(resolveBotAvatarId('  red-panda  ', 'bot_123'), 'red-panda');
    assert.equal(resolveBotAvatarId(undefined, undefined), DEFAULT_BOT_AVATAR_ID);

    // Deterministic fallback for legacy Bots without an explicit avatar
    const fb1 = resolveBotAvatarId(undefined, 'bot_legacy_a');
    const fb2 = resolveBotAvatarId('unknown-future-id', 'bot_legacy_a');
    assert.equal(fb1, fb2);
    assert.ok(isKnownBotAvatarId(fb1));
  });

  test('pickNextDefaultBotAvatar picks unused presets before cycling', () => {
    assert.equal(pickNextDefaultBotAvatar([]), BOT_AVATAR_META[0].id);
    assert.equal(
      pickNextDefaultBotAvatar([{ id: 'b1', avatar: BOT_AVATAR_META[0].id }]),
      BOT_AVATAR_META[1].id,
    );
    // Once all 12 presets are taken, cycles deterministically
    const allUsed = BOT_AVATAR_META.map((m, i) => ({ id: `b${i}`, avatar: m.id }));
    assert.equal(pickNextDefaultBotAvatar(allUsed), BOT_AVATAR_META[0].id);
  });

  test('Bot avatar modal and back-stack review invariants hold', () => {
    const modalSrc = fs.readFileSync(path.join(appDir, 'src', 'components', 'BotAvatarModal.tsx'), 'utf8');
    const botsSrc = fs.readFileSync(path.join(appDir, 'src', 'bots.ts'), 'utf8');
    const backSrc = fs.readFileSync(path.join(appDir, 'src', 'back.ts'), 'utf8');
    const sessionViewSrc = fs.readFileSync(path.join(appDir, 'src', 'components', 'SessionView.tsx'), 'utf8');
    const botsCss = fs.readFileSync(path.join(appDir, 'src', 'styles', 'bots.css'), 'utf8');

    // ri-0: CreateBotModal hands off immediately to BotCreatingView via onStarted
    assert.match(modalSrc, /onStarted:\s*\(\)\s*=>\s*\{/);
    // ri-1: refreshModels guards setModels by reqScope === modelsScopeRef.current
    assert.match(modalSrc, /modelsScopeRef\.current === reqScope/);
    // ri-2: BotAvatarModalHost clears stale editReq on refresh failure or host error
    assert.match(modalSrc, /editHostBots === null && editHostError/);
    // ri-3 & ri1-0: CreateBotModal checks hostConnected, avoids redundant switchHost resets,
    // and keeps host switcher visible when selected host disconnects while another host is online
    assert.match(modalSrc, /if \(nextHid === hostId\) return;/);
    assert.match(modalSrc, /!busy &&\s*hostConnected &&/);
    assert.match(modalSrc, /botHostIds\.length > 1 \|\| \(!hostConnected && botHostIds\.length > 0\)/);
    // ri-4: Modal uses safe top-anchored flex scrolling with margin: auto 0 and skips mobile autofocus
    assert.match(botsCss, /\.modal-bg\.bot-av-modal-bg\s*\{[^}]*align-items:\s*flex-start;/s);
    assert.match(botsCss, /\.modal\.bot-av-modal\s*\{[^}]*margin:\s*auto 0;/s);
    assert.match(modalSrc, /if \(!el \|\| isMobile\(\)\) return;/);
    // ri-5: back.ts re-pushes handlers returning false so busy modals keep back interception
    assert.match(backSrc, /if \(top\(\) === false\) stack\.push\(top\);/);
    assert.match(modalSrc, /if \(busy\) return false;/);
    // ri-6: SessionView header avatar is editable only when sessionBot exists
    assert.match(sessionViewSrc, /editable=\{!!sessionBot\}/);
    // ri-7: updateBotAvatar checks persisted server avatar before claiming success
    assert.match(botsSrc, /persistedAvatar !== trimmed/);
  });
});
