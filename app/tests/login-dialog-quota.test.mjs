import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  computeLoginDialogEmailState,
  isPlaceholderAccountLabel,
  shouldProbeLoginEmail,
} from '../src/loginDialogState.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

function makeAccount(overrides = {}) {
  return {
    id: 'acc_1',
    agent: 'acme',
    label: 'acme OAuth',
    authKind: 'oauth',
    state: 'ready',
    active: false,
    failover: true,
    isolation: 'hostActive',
    identity: {},
    inUseSessions: 0,
    ...overrides,
  };
}

describe('LoginDialog supportsQuota email probe & spinner state', () => {
  test('supportsQuota: false never probes agents.quota and never traps the save dialog in a spinner', () => {
    const acc = makeAccount({ label: 'devin OAuth', identity: { workspace: 'app.devin.ai' } });
    assert.equal(isPlaceholderAccountLabel(acc), true);
    assert.equal(
      shouldProbeLoginEmail({
        accId: acc.id,
        supportsQuota: false,
        placeholderLabel: true,
        probedAccId: null,
      }),
      false,
    );

    const state = computeLoginDialogEmailState({ acc, name: null, probingEmail: false });
    assert.equal(state.waitingEmail, false);
    assert.equal(state.showReadingSpinner, false);
    assert.equal(state.shownName, 'devin OAuth');
    assert.equal(state.bannerText, 'app.devin.ai');
  });

  test('supportsQuota: true probes once per account, shows spinner while probing even with workspace, and settles cleanly', () => {
    const acc = makeAccount({ label: 'kiro OAuth', identity: { workspace: 'Builder ID' } });
    assert.equal(
      shouldProbeLoginEmail({
        accId: acc.id,
        supportsQuota: true,
        placeholderLabel: true,
        probedAccId: null,
      }),
      true,
    );
    // Same account is never re-probed after probedAccId records it
    assert.equal(
      shouldProbeLoginEmail({
        accId: acc.id,
        supportsQuota: true,
        placeholderLabel: true,
        probedAccId: acc.id,
      }),
      false,
    );

    // First frame before useEffect runs: pendingProbe prevents placeholder/workspace flash
    const firstFrame = computeLoginDialogEmailState({
      acc,
      name: null,
      probingEmail: false,
      pendingProbe: true,
    });
    assert.equal(firstFrame.waitingEmail, true);
    assert.equal(firstFrame.showReadingSpinner, true);
    assert.equal(firstFrame.shownName, '');
    assert.equal(firstFrame.bannerText, null);

    // While probing is active, waitingEmail takes precedence over workspace so spinner isn't hidden early
    const probing = computeLoginDialogEmailState({
      acc,
      name: null,
      probingEmail: true,
      pendingProbe: false,
    });
    assert.equal(probing.waitingEmail, true);
    assert.equal(probing.showReadingSpinner, true);
    assert.equal(probing.shownName, '');
    assert.equal(probing.bannerText, null);

    // After .finally() clears probingEmail even if email is still absent, spinner stops and label is editable
    const settledNoEmail = computeLoginDialogEmailState({
      acc,
      name: null,
      probingEmail: false,
      pendingProbe: false,
    });
    assert.equal(settledNoEmail.waitingEmail, false);
    assert.equal(settledNoEmail.showReadingSpinner, false);
    assert.equal(settledNoEmail.shownName, 'kiro OAuth');
    assert.equal(settledNoEmail.bannerText, 'Builder ID');

    // If email arrived, banner shows email · plan/workspace
    const settledWithEmail = computeLoginDialogEmailState({
      acc: makeAccount({
        label: 'alice@example.com',
        identity: { email: 'alice@example.com', plan: 'Pro', workspace: 'Builder ID' },
      }),
      name: null,
      probingEmail: false,
      pendingProbe: false,
    });
    assert.equal(settledWithEmail.placeholderLabel, false);
    assert.equal(settledWithEmail.waitingEmail, false);
    assert.equal(settledWithEmail.shownName, 'alice@example.com');
    assert.equal(settledWithEmail.bannerText, 'alice@example.com · Pro');
  });

  test('AccountManagerModal passes supportsQuota and awaits reloadTool; LoginDialog guards async races', () => {
    const modalSrc = fs.readFileSync(path.join(APP_SRC, 'components/AccountManagerModal.tsx'), 'utf8');
    const dialogSrc = fs.readFileSync(path.join(APP_SRC, 'components/AccountDialogs.tsx'), 'utf8');

    assert.match(modalSrc, /supportsQuota=\{supportsQuotaOf\(tool\)\}/);
    assert.match(modalSrc, /const reloadTool = useCallback\(\(\) => loadAccounts\(tool\), \[loadAccounts, tool\]\)/);
    assert.match(dialogSrc, /onReload:\s*\(\) => void \| Promise<unknown>/);
    assert.match(dialogSrc, /const mountedRef = useRef\(true\)/);
    assert.match(dialogSrc, /const probeReqRef = useRef\(0\)/);
    assert.match(dialogSrc, /const reqId = \+\+probeReqRef\.current/);
    assert.match(dialogSrc, /\.then\(\(\) => Promise\.resolve\(onReload\(\)\)\.catch\(\(\) => \{\}\)\)/);
    assert.match(dialogSrc, /if \(mountedRef\.current && probeReqRef\.current === reqId\)/);
    assert.match(dialogSrc, /showReadingSpinner \?/);
  });
});
