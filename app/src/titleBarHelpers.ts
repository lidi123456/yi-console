/** Pure, DOM/React-free layout and visibility helpers shared by the TitleBar v4 components and unit tests. */

export interface TitleBarCompactionInput {
  mobile?: boolean;
  hasDaemonPill: boolean;
  hasAppPill: boolean;
  hasAttn: boolean;
  viewportWidth?: number;
}

export interface TitleBarCompaction {
  compactAttn: boolean;
  compactPills: boolean;
}

export interface AppUpdatePillState {
  phase: string;
  version?: string;
}

export interface AppUpdatePillVisibilityOptions {
  supported: boolean;
  dismissed: boolean;
  closedIn?: string | null;
}

export interface DaemonUpgradePillEntry {
  phase: string;
  background?: boolean;
}

/** Whether the TitleBar renders the far-left Yi brand button (false on macOS non-fullscreen where traffic lights sit). */
export function shouldShowTitleBarBrand(
  isCustomFrame: boolean,
  isMacOs: boolean,
  isMacFullscreen: boolean,
): boolean {
  return !(isCustomFrame && isMacOs && !isMacFullscreen);
}

/**
 * Pure compaction policy for right-side TitleBar indicators so dual upgrade pills,
 * pending approvals, and frameless window buttons never push the centered command search off-center.
 */
export function resolveTitleBarCompaction(input: TitleBarCompactionInput): TitleBarCompaction {
  if (input.mobile) {
    return { compactAttn: false, compactPills: false };
  }
  const anyUpgrade = input.hasDaemonPill || input.hasAppPill;
  const bothUpgrades = input.hasDaemonPill && input.hasAppPill;
  const narrowSingleWithAttn =
    typeof input.viewportWidth === 'number' && input.viewportWidth < 1360 && anyUpgrade && input.hasAttn;
  const veryNarrowDesktop = typeof input.viewportWidth === 'number' && input.viewportWidth < 960 && anyUpgrade;
  return {
    compactAttn: anyUpgrade,
    compactPills: bothUpgrades || narrowSingleWithAttn || veryNarrowDesktop,
  };
}

/** Whether the title-bar / mobile-bar self-update status pill is currently visible. */
export function isAppUpdatePillVisible(
  u: AppUpdatePillState,
  opts: AppUpdatePillVisibilityOptions,
): boolean {
  const closedIn = opts.closedIn ?? null;
  return (
    opts.supported &&
    closedIn !== u.phase &&
    ((u.phase === 'available' && !opts.dismissed) ||
      ['downloading', 'ready', 'installing', 'permission', 'error'].includes(u.phase))
  );
}

/** Whether any host has a waiting or backgrounded yi-agentd upgrade visible in the title bar. */
export function hasDaemonUpgradePill(upgrades: Record<string, DaemonUpgradePillEntry>): boolean {
  return Object.values(upgrades).some((u) => u.phase === 'waiting' || Boolean(u.background));
}

/**
 * Determine which Overview mode to activate when clicking the TitleBar pending approvals button.
 * Returns `true` for Bots view when only bots need attention, `false` for Sessions view when only
 * host sessions need attention, or `null` when both (or neither) need attention.
 */
export function resolveAttnOverviewMode(hostAttn: number, botAttn: number): boolean | null {
  if (hostAttn === 0 && botAttn > 0) return true;
  if (hostAttn > 0 && botAttn === 0) return false;
  return null;
}
