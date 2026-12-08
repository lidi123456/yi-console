import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  canUseNativeBrowser,
  cdpOnlyReasonKey,
  isAwaitingCdpUpgrade,
  isCdpBackendReady,
  isLocalBrowserHost,
  resolveBrowserEngine,
} from '../src/browserEngine.ts';

test('isLocalBrowserHost distinguishes local host from ssh/relay/proxy hosts', () => {
  assert.equal(isLocalBrowserHost({ config: { kind: 'local' } }, 'local'), true);
  assert.equal(isLocalBrowserHost({ config: { kind: 'ssh' } }, 'h-ssh'), false);
  assert.equal(isLocalBrowserHost({ config: { kind: 'relay' } }, 'h-relay'), false);
  assert.equal(isLocalBrowserHost({ config: { kind: 'proxy' } }, 'h-proxy'), false);
  assert.equal(isLocalBrowserHost(undefined, 'local'), true);
  assert.equal(isLocalBrowserHost(undefined, 'h-remote'), false);
});

test('local Windows desktop retains dual mode while remote hosts always use CDP', () => {
  // Local Windows desktop: dual mode (defaults to native, honors persisted cdp/native)
  assert.equal(canUseNativeBrowser(true, true), true);
  assert.equal(resolveBrowserEngine(true, true, undefined), 'native');
  assert.equal(resolveBrowserEngine(true, true, 'native'), 'native');
  assert.equal(resolveBrowserEngine(true, true, 'cdp'), 'cdp');

  // Remote host on Windows desktop: CDP-only even if legacy session persisted native
  assert.equal(canUseNativeBrowser(true, false), false);
  assert.equal(resolveBrowserEngine(true, false, undefined), 'cdp');
  assert.equal(resolveBrowserEngine(true, false, 'native'), 'cdp');
  assert.equal(resolveBrowserEngine(true, false, 'cdp'), 'cdp');

  // Non-Windows / web / mobile clients: CDP-only on both local and remote hosts
  assert.equal(canUseNativeBrowser(false, true), false);
  assert.equal(canUseNativeBrowser(false, false), false);
  assert.equal(resolveBrowserEngine(false, true, 'native'), 'cdp');
  assert.equal(resolveBrowserEngine(false, false, 'native'), 'cdp');
});

test('cdpOnlyReasonKey differentiates remote hosts from non-Windows local clients', () => {
  assert.equal(cdpOnlyReasonKey(false), 'remoteHostCdpOnlyHint');
  assert.equal(cdpOnlyReasonKey(true), 'remoteCdpOnlyHint');
});

test('CDP attach and interactions wait until persisted backend engine is cdp', () => {
  // Legacy remote native session upgrading to CDP: not ready until backend persists 'cdp'
  assert.equal(isAwaitingCdpUpgrade('cdp', 'native'), true);
  assert.equal(isCdpBackendReady('cdp', 'native'), false);

  // Upgraded or freshly created remote CDP session: backend is ready
  assert.equal(isAwaitingCdpUpgrade('cdp', 'cdp'), false);
  assert.equal(isCdpBackendReady('cdp', 'cdp'), true);

  // Local native session: neither awaiting CDP upgrade nor using CDP backend
  assert.equal(isAwaitingCdpUpgrade('native', 'native'), false);
  assert.equal(isCdpBackendReady('native', 'native'), false);
});
