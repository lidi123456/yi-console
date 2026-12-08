import type { HostConfig } from './types';

export type BrowserEngine = 'native' | 'cdp';

export function isLocalBrowserHost(host: { config: Pick<HostConfig, 'kind'> } | undefined, hostId: string): boolean {
  return host ? host.config.kind === 'local' : hostId === 'local';
}

export function canUseNativeBrowser(nativeWeb: boolean, isLocalHost: boolean): boolean {
  return nativeWeb && isLocalHost;
}

export function resolveBrowserEngine(
  nativeWeb: boolean,
  isLocalHost: boolean,
  persisted?: BrowserEngine | null,
): BrowserEngine {
  return canUseNativeBrowser(nativeWeb, isLocalHost) ? (persisted ?? 'native') : 'cdp';
}

export function cdpOnlyReasonKey(isLocalHost: boolean): 'remoteHostCdpOnlyHint' | 'remoteCdpOnlyHint' {
  return isLocalHost ? 'remoteCdpOnlyHint' : 'remoteHostCdpOnlyHint';
}

export function isCdpBackendReady(effectiveEngine: BrowserEngine, persisted?: BrowserEngine | null): boolean {
  return effectiveEngine === 'cdp' && persisted === 'cdp';
}

export function isAwaitingCdpUpgrade(effectiveEngine: BrowserEngine, persisted?: BrowserEngine | null): boolean {
  return effectiveEngine === 'cdp' && persisted !== 'cdp';
}
