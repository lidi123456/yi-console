// App self-update from GitHub Releases.
// Desktop: tauri-plugin-updater behind update_check / update_download / update_install commands (app/src-tauri/src/updater.rs), reading latest.json.
// Android: the YiConsoleAndroid bridge in MainActivity.kt reads latest-android.json, downloads and verifies the APK into cache, and opens the
// system installer only after the user triggers updateInstall; it reports back through window.__yiUpdate. Browser (yi-web) and iOS: not supported.
// Releases are made by CI from a v* tag (.github/workflows/build.yml, scripts/release-manifest.mjs).

import { useSyncExternalStore } from 'react';
import { trErr } from './i18n';
import { rpcErrorKey, type ErrorDetail } from './rpcError';
import { isTauri } from './transport';
import { lsGet, lsSet } from './util';

export type UpdatePhase =
  | 'idle'
  | 'checking'
  | 'latest'
  | 'available'
  | 'downloading'
  | 'ready'
  | 'installing'
  | 'permission'
  | 'error';

export interface UpdateState {
  phase: UpdatePhase;
  /** Version of the running app */
  current: string;
  /** The newer version found */
  version?: string;
  notes?: string;
  got?: number;
  total?: number | null;
  /** Error of the last download or install */
  error?: string;
  /** Structured error key when available (e.g. updater.notDownloaded) */
  errorKey?: string;
  /** Which operation failed so Retry can re-install or fall back to re-downloading */
  failedStep?: 'download' | 'install';
  /** True only right after an active download finishes in this session, so the ready popover opens once */
  readyPrompt?: boolean;
  checkedAt?: number;
  /** false: this install can't update itself (Linux .deb / .rpm), offer the release page instead */
  installable?: boolean;
}

/** Where releases are published (same repository as the endpoints in tauri.conf.json and MainActivity.kt) */
export const RELEASES_URL = 'https://github.com/lidi123456/yi-console/releases/latest';

interface AndroidBridge {
  appVersion?: () => string;
  updateCheck?: () => void;
  updateDownload?: () => void;
  updateInstall?: () => void;
}

const ua = typeof navigator !== 'undefined' ? navigator.userAgent : '';
const android = (): AndroidBridge | undefined => (window as unknown as { YiConsoleAndroid?: AndroidBridge }).YiConsoleAndroid;
const platform: 'desktop' | 'android' | null = !isTauri
  ? null
  : /Android/i.test(ua)
    ? 'android'
    : /iPhone|iPad/i.test(ua)
      ? null
      : 'desktop';

export const updatePlatform = platform;

/** Whether this build can update itself (the settings card and the title-bar pill only show then) */
export const updateSupported = platform === 'desktop' || (platform === 'android' && !!android()?.updateCheck);

const AUTO_KEY = 'update-auto';
const DISMISS_KEY = 'update-dismissed';
const FIRST_CHECK_MS = 15_000;
const CHECK_EVERY_MS = 6 * 3600_000;

let state: UpdateState = { phase: 'idle', current: '' };
let activeOp: 'download' | 'install' | null = null;
/** Monotonic generation incremented whenever a download/install or native update transition occurs, so stale checks never clobber newer state */
let opEpoch = 0;
const subs = new Set<() => void>();
function set(patch: Partial<UpdateState>) {
  state = { ...state, ...patch };
  for (const f of subs) f();
}

export function useUpdate(): UpdateState {
  return useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    () => state,
  );
}

// ---------- Android events ----------

type AndroidCheckResult = {
  ok: boolean;
  available?: boolean;
  downloaded?: boolean;
  version?: string;
  notes?: string;
  current?: string;
  message?: string;
  errorDetail?: ErrorDetail;
};

let androidCheck: ((r: AndroidCheckResult) => void) | null = null;

type AndroidEvent =
  | ({ type: 'check' } & AndroidCheckResult)
  | { type: 'progress'; got: number; total: number }
  | { type: 'downloaded' }
  | { type: 'permission'; granted?: boolean }
  | { type: 'installing' }
  | { type: 'error'; message: string; errorDetail?: ErrorDetail };

if (platform === 'android') {
  (window as unknown as { __yiUpdate: (e: AndroidEvent) => void }).__yiUpdate = (e) => {
    switch (e.type) {
      case 'check':
        androidCheck?.(e);
        androidCheck = null;
        break;
      case 'progress':
        opEpoch++;
        set({ phase: 'downloading', got: e.got, total: e.total > 0 ? e.total : null });
        break;
      case 'downloaded':
        opEpoch++;
        activeOp = null;
        set({
          phase: 'ready',
          readyPrompt: true,
          got: undefined,
          total: undefined,
          error: undefined,
          errorKey: undefined,
          failedStep: undefined,
        });
        break;
      case 'permission':
        opEpoch++;
        activeOp = null;
        set({ phase: 'permission', readyPrompt: false });
        break;
      case 'installing':
        // The system installer is in front now; if the user cancels it there, "Install Again" reuses the verified cached APK
        opEpoch++;
        activeOp = null;
        set({
          phase: 'installing',
          readyPrompt: false,
          error: undefined,
          errorKey: undefined,
          failedStep: undefined,
        });
        break;
      case 'error': {
        opEpoch++;
        const step = activeOp ?? (state.phase === 'downloading' ? 'download' : 'install');
        activeOp = null;
        set({
          phase: 'error',
          readyPrompt: false,
          error: trErr(e.message, e.errorDetail),
          errorKey: e.errorDetail?.key,
          failedStep: step,
        });
        break;
      }
    }
  };
}

// ---------- Check / download / install ----------

async function currentVersion(): Promise<string> {
  if (platform === 'android') return android()?.appVersion?.() ?? '';
  const { getVersion } = await import('@tauri-apps/api/app');
  return getVersion();
}

let checking: Promise<void> | null = null;

/** Look for a newer release. A silent (automatic) check keeps the current phase and error on failure */
export function checkUpdate(silent = false): Promise<void> {
  if (!updateSupported) return Promise.resolve();
  if (checking) return checking;
  // Don't disturb an active download/permission flow, desktop install, or an already-ready / Android-installing state during silent checks
  if (activeOp !== null || ['downloading', 'permission'].includes(state.phase)) return Promise.resolve();
  if (state.phase === 'installing' && (platform === 'desktop' || silent)) return Promise.resolve();
  if (silent && state.phase === 'ready') return Promise.resolve();
  const checkEpoch = opEpoch;
  const isStale = () =>
    checkEpoch !== opEpoch ||
    activeOp !== null ||
    ['downloading', 'permission'].includes(state.phase) ||
    (state.phase === 'installing' && (platform === 'desktop' || silent)) ||
    (silent && state.phase === 'ready');
  if (!silent) set({ phase: 'checking', error: undefined, errorKey: undefined, failedStep: undefined });
  checking = (async () => {
    try {
      let r: {
        current: string;
        version?: string;
        notes?: string;
        available: boolean;
        downloaded?: boolean;
        installable?: boolean;
      };
      if (platform === 'desktop') {
        const { invoke } = await import('@tauri-apps/api/core');
        const v = await invoke<{
          current: string;
          installable?: boolean;
          downloaded?: boolean;
          update: { version: string; notes?: string | null } | null;
        }>('update_check');
        r = {
          current: v.current,
          available: !!v.update,
          downloaded: !!v.downloaded,
          version: v.update?.version,
          notes: v.update?.notes ?? undefined,
          installable: v.installable !== false,
        };
      } else {
        const v = await new Promise<AndroidCheckResult>((resolve) => {
          androidCheck = resolve;
          android()!.updateCheck!();
        });
        if (!v.ok) throw new Error(v.message || 'update check failed');
        r = {
          current: v.current ?? state.current,
          available: !!v.available,
          downloaded: !!v.downloaded,
          version: v.version,
          notes: v.notes,
        };
      }
      // A download or install may have started while the check was in flight; discard stale results
      if (isStale()) return;
      const installable = r.installable !== false;
      const phase: UpdatePhase = !r.available ? 'latest' : r.downloaded && installable ? 'ready' : 'available';
      set({
        current: r.current,
        phase,
        version: r.available ? r.version : undefined,
        notes: r.available ? r.notes : undefined,
        got: undefined,
        total: undefined,
        error: undefined,
        errorKey: undefined,
        failedStep: undefined,
        readyPrompt: false,
        checkedAt: Date.now(),
        installable,
      });
    } catch {
      // A failed check (no release yet, private repository, no network, bad manifest) counts as "no newer version":
      // silent checks never changed phase so they must not overwrite current state; manual checks show "up to date" unless superseded
      if (silent || isStale()) return;
      set({
        phase: 'latest',
        version: undefined,
        notes: undefined,
        got: undefined,
        total: undefined,
        error: undefined,
        errorKey: undefined,
        failedStep: undefined,
        readyPrompt: false,
        checkedAt: Date.now(),
      });
    } finally {
      checking = null;
    }
  })();
  return checking;
}

/** Download and verify the version found by the last check, then wait in `ready` until the user triggers install */
export async function downloadUpdate(): Promise<void> {
  if (!updateSupported || state.phase === 'downloading' || (platform === 'desktop' && state.phase === 'installing')) return;
  if (state.installable === false) {
    const { openUrl } = await import('./components/PortsView');
    openUrl(RELEASES_URL);
    return;
  }
  opEpoch++;
  activeOp = 'download';
  set({
    phase: 'downloading',
    got: 0,
    total: null,
    error: undefined,
    errorKey: undefined,
    failedStep: undefined,
    readyPrompt: false,
  });
  if (platform === 'android') {
    android()!.updateDownload!();
    return;
  }
  const { invoke } = await import('@tauri-apps/api/core');
  const { listen } = await import('@tauri-apps/api/event');
  const off = await listen<{ got: number; total: number | null }>('update-progress', (e) => {
    const { got, total } = e.payload;
    set({ phase: 'downloading', got, total });
  });
  try {
    await invoke('update_download');
    activeOp = null;
    set({
      phase: 'ready',
      readyPrompt: true,
      got: undefined,
      total: undefined,
      error: undefined,
      errorKey: undefined,
      failedStep: undefined,
    });
  } catch (e) {
    activeOp = null;
    set({
      phase: 'error',
      readyPrompt: false,
      error: trErr(e),
      errorKey: rpcErrorKey(e),
      failedStep: 'download',
    });
  } finally {
    off();
  }
}

/** Install the already-downloaded update. Desktop installs and restarts; Android opens the system installer */
export async function installUpdate(): Promise<void> {
  // On Android "installing" only means the system installer was opened, so allow installing again
  if (!updateSupported || state.phase === 'downloading' || (platform === 'desktop' && state.phase === 'installing')) return;
  if (state.installable === false) {
    const { openUrl } = await import('./components/PortsView');
    openUrl(RELEASES_URL);
    return;
  }
  opEpoch++;
  activeOp = 'install';
  set({
    phase: 'installing',
    readyPrompt: false,
    error: undefined,
    errorKey: undefined,
    failedStep: undefined,
  });
  if (platform === 'android') {
    if (android()?.updateInstall) {
      android()!.updateInstall!();
    } else {
      // Fallback for older native builds that do not expose updateInstall yet
      opEpoch++;
  activeOp = 'download';
      set({ phase: 'downloading', got: 0, total: null });
      android()!.updateDownload!();
    }
    return;
  }
  const { invoke } = await import('@tauri-apps/api/core');
  try {
    // Only returns on failure: on success the app restarts (on Windows the installer closes it first)
    await invoke('update_install');
  } catch (e) {
    activeOp = null;
    set({
      phase: 'error',
      readyPrompt: false,
      error: trErr(e),
      errorKey: rpcErrorKey(e),
      failedStep: 'install',
    });
  }
}

/** Retry the failed update step: re-install when cached package is still valid, otherwise re-download */
export async function retryUpdate(): Promise<void> {
  if (!updateSupported) return;
  if (state.errorKey === 'updater.noPendingUpdate' || state.errorKey === 'updater.checkFirst') {
    await checkUpdate(false);
    if (state.phase === 'ready') return installUpdate();
    if (state.phase === 'available') return downloadUpdate();
    return;
  }
  const mustRedownload =
    state.failedStep === 'download' ||
    state.errorKey === 'updater.notDownloaded' ||
    state.errorKey === 'updater.checksumMismatch';
  return mustRedownload ? downloadUpdate() : installUpdate();
}

/** Mark the one-time download-finished popover prompt as consumed */
export function ackReadyPrompt() {
  if (state.readyPrompt) set({ readyPrompt: false });
}

// ---------- Automatic checks and the title-bar pill ----------

export const autoUpdateEnabled = () => lsGet(AUTO_KEY, true);

let timer: ReturnType<typeof setInterval> | null = null;

/** Called once at startup: read the version, then check after a short delay and every few hours (if enabled) */
export function startUpdateChecks() {
  if (!updateSupported) return;
  currentVersion()
    .then((v) => set({ current: v }))
    .catch(() => {});
  setTimeout(() => autoUpdateEnabled() && checkUpdate(true), FIRST_CHECK_MS);
  if (!timer) timer = setInterval(() => autoUpdateEnabled() && checkUpdate(true), CHECK_EVERY_MS);
}

export function setAutoUpdate(on: boolean) {
  lsSet(AUTO_KEY, on);
  if (on) checkUpdate(true);
}

/** "Later" on the available notice: don't show it again for this version (the settings card still offers it) */
export function dismissUpdate() {
  if (state.version) lsSet(DISMISS_KEY, state.version);
  set({});
}

export const isDismissed = (version?: string) => !!version && lsGet<string>(DISMISS_KEY, '') === version;
