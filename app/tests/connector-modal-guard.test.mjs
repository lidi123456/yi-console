import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  areRequiredFieldsFilled,
  areStringSetsEqual,
  isConnectorConfigDirty,
  isPrimaryBackdropPointerDown,
  shouldCloseModalOnBackdrop,
} from '../src/connectorModalGuard.ts';

const __dir = dirname(fileURLToPath(import.meta.url));
const connectModalSrc = readFileSync(join(__dir, '../src/components/ConnectAppModal.tsx'), 'utf8');
const connectorsViewSrc = readFileSync(join(__dir, '../src/components/ConnectorsView.tsx'), 'utf8');
const authPanelSrc = readFileSync(join(__dir, '../src/components/ConnectorAuthPanel.tsx'), 'utf8');

describe('connectorModalGuard', () => {
  test('isPrimaryBackdropPointerDown accepts only primary direct backdrop presses', () => {
    const bg = {};
    const inner = {};
    assert.equal(
      isPrimaryBackdropPointerDown({ isPrimary: true, pointerType: 'mouse', button: 0, target: bg, currentTarget: bg }),
      true,
    );
    assert.equal(
      isPrimaryBackdropPointerDown({ isPrimary: true, pointerType: 'touch', button: 0, target: bg, currentTarget: bg }),
      true,
    );
    // Right click or secondary pointer must not arm backdrop close
    assert.equal(
      isPrimaryBackdropPointerDown({ isPrimary: true, pointerType: 'mouse', button: 2, target: bg, currentTarget: bg }),
      false,
    );
    assert.equal(
      isPrimaryBackdropPointerDown({ isPrimary: false, pointerType: 'touch', button: 0, target: bg, currentTarget: bg }),
      false,
    );
    // Press starting inside modal content must not arm backdrop close
    assert.equal(
      isPrimaryBackdropPointerDown({ isPrimary: true, pointerType: 'mouse', button: 0, target: inner, currentTarget: bg }),
      false,
    );
  });

  test('allows backdrop close only on clean direct gesture when idle and clean', () => {
    assert.equal(
      shouldCloseModalOnBackdrop({ startedOnBackdrop: true, endedOnBackdrop: true, busy: false, dirty: false }),
      true,
    );
    assert.equal(
      shouldCloseModalOnBackdrop({ startedOnBackdrop: true, endedOnBackdrop: true }),
      true,
    );
  });

  test('blocks forward and reverse drag gestures across modal boundary', () => {
    assert.equal(
      shouldCloseModalOnBackdrop({ startedOnBackdrop: false, endedOnBackdrop: true, busy: false, dirty: false }),
      false,
    );
    assert.equal(
      shouldCloseModalOnBackdrop({ startedOnBackdrop: true, endedOnBackdrop: false, busy: false, dirty: false }),
      false,
    );
  });

  test('blocks backdrop close while testing/saving/authenticating or when form is dirty/showing test feedback', () => {
    assert.equal(
      shouldCloseModalOnBackdrop({ startedOnBackdrop: true, endedOnBackdrop: true, busy: true, dirty: false }),
      false,
    );
    assert.equal(
      shouldCloseModalOnBackdrop({ startedOnBackdrop: true, endedOnBackdrop: true, busy: false, dirty: true }),
      false,
    );
    assert.equal(
      shouldCloseModalOnBackdrop({ startedOnBackdrop: true, endedOnBackdrop: true, busy: true, dirty: true }),
      false,
    );
  });

  test('isConnectorConfigDirty compares current values against schema defaults accurately', () => {
    const defaults = { imapPort: 993, imapSecurity: 'ssl', useIdle: true };
    assert.equal(isConnectorConfigDirty({ ...defaults }, defaults), false);
    assert.equal(isConnectorConfigDirty({ ...defaults, emailAddress: '' }, defaults), false);
    assert.equal(isConnectorConfigDirty({ ...defaults, emailAddress: 'a@example.com' }, defaults), true);
    assert.equal(isConnectorConfigDirty({ ...defaults, imapPort: 143 }, defaults), true);
    assert.equal(isConnectorConfigDirty({ ...defaults, useIdle: false }, defaults), true);
    assert.equal(isConnectorConfigDirty({ ...defaults, tags: ['ops'] }, { ...defaults, tags: ['ops'] }), false);
    assert.equal(isConnectorConfigDirty({ ...defaults, tags: ['ops', 'dev'] }, { ...defaults, tags: ['ops'] }), true);
  });

  test('areStringSetsEqual checks bound bot selections regardless of order', () => {
    assert.equal(areStringSetsEqual([], []), true);
    assert.equal(areStringSetsEqual(['b1', 'b2'], ['b2', 'b1']), true);
    assert.equal(areStringSetsEqual(['b1'], ['b1', 'b2']), false);
    assert.equal(areStringSetsEqual(['b1'], ['b2']), false);
  });

  test('areRequiredFieldsFilled rejects missing or whitespace-only required values', () => {
    assert.equal(areRequiredFieldsFilled({ verifyCode: '8888' }, ['verifyCode']), true);
    assert.equal(areRequiredFieldsFilled({ verifyCode: '   ' }, ['verifyCode']), false);
    assert.equal(areRequiredFieldsFilled({}, ['verifyCode']), false);
    assert.equal(areRequiredFieldsFilled({ count: 0 }, ['count']), true);
    assert.equal(areRequiredFieldsFilled({ flag: false }, ['flag']), true);
  });
});

describe('Connector modal source regression guards', () => {
  test('connector modals never bind raw onClick={onClose} on .modal-bg and close on click using pointer endpoints (no ghost click-through)', () => {
    assert.equal(/className="modal-bg"\s+onClick=\{onClose\}/.test(connectModalSrc), false);
    assert.equal(/className="modal-bg"\s+onClick=\{onClose\}/.test(connectorsViewSrc), false);
    assert.ok(connectModalSrc.includes('isPrimaryBackdropPointerDown'));
    assert.ok(connectModalSrc.includes('backdropUpRef'));
    assert.ok(connectModalSrc.includes('shouldCloseModalOnBackdrop'));
    assert.ok(connectorsViewSrc.includes('isPrimaryBackdropPointerDown'));
    assert.ok(connectorsViewSrc.includes('backdropUpRef'));
    assert.ok(connectorsViewSrc.includes('shouldCloseModalOnBackdrop'));
    // Ensure onClose() is never called directly inside onPointerUp (which would cause touch click-through)
    assert.equal(/onPointerUp=\{\(e\)\s*=>\s*\{[^}]*onClose\(\)/.test(connectModalSrc), false);
    assert.equal(/onPointerUp=\{\(e\)\s*=>\s*\{[^}]*onClose\(\)/.test(connectorsViewSrc), false);
  });

  test('TokenRevealModal disables backdrop dismissal to protect one-time secrets', () => {
    const start = connectModalSrc.indexOf('export function TokenRevealModal');
    const end = connectModalSrc.indexOf('export function ConnectAppModal');
    assert.ok(start >= 0 && end > start);
    const body = connectModalSrc.slice(start, end);
    assert.ok(body.includes('<div className="modal-bg">'), 'TokenRevealModal backdrop must have no close handler');
    assert.equal(body.includes('shouldCloseModalOnBackdrop'), false);
  });

  test('ConnectAppModal pins .conn-test-banner outside .conn-connect-body above .conn-connect-actions and guards unmount/busy', () => {
    const bodyIdx = connectModalSrc.indexOf('className="conn-connect-body"');
    const bannerIdx = connectModalSrc.indexOf('conn-test-banner');
    const actionsIdx = connectModalSrc.indexOf('conn-connect-actions');
    assert.ok(bodyIdx > 0 && bannerIdx > bodyIdx && actionsIdx > bannerIdx);
    // Ensure conn-test-banner is rendered after the closing of the activeGroup auth block, right before footer actions
    const betweenBodyAndBanner = connectModalSrc.slice(bodyIdx, bannerIdx);
    assert.ok(betweenBodyAndBanner.includes('activeGroup && activeManifest'), 'banner must sit in footer block');
    assert.ok(connectModalSrc.includes('mountedRef'));
    assert.ok(connectModalSrc.includes('onActiveChange={setAuthActive}'));
    assert.ok(connectModalSrc.includes('if (busy || testing) return false'));
  });

  test('ConnectorAuthPanel guards IME composition, required fields, and reports active session state', () => {
    assert.ok(authPanelSrc.includes('isImeComposing(e)'));
    assert.ok(authPanelSrc.includes('areRequiredFieldsFilled'));
    assert.ok(authPanelSrc.includes('onActiveChange'));
    assert.ok(authPanelSrc.includes('width: 440'));
  });
});
