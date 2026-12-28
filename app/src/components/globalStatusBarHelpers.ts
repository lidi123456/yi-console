// Pure, DOM/React/i18n-free helpers shared by GlobalStatusBar.tsx and Node unit tests.

import type { GlobalStatusBarPinnedFlags, NotesStatusBarBridge, SessionStatusBarBridge } from '../globalStatusBarState.ts';
import { fmtTokens } from '../statsCore.ts';
import type { View } from '../store/state.ts';
import type { SessionInfo, Usage } from '../types.ts';

export type WorkspaceLabelSpec =
  | { ns: 'statusLine'; key: 'newSessionWorkspace' | 'filesWorkspace' | 'settingsWorkspace' }
  | { ns: 'sidebar'; key: 'sessionHistory' | 'usageStats' | 'portForwarding' | 'memory' | 'botsWorkspace' }
  | { ns: 'searchView'; key: 'searchMessages' }
  | { ns: 'prefsView'; key: 'managePlugins' };

export function derivePinnedFlags(
  bridge: Pick<SessionStatusBarBridge, 'canSwitchAuth' | 'onOpenAuthMenu' | 'branch' | 'onOpenUsage' | 'cwdShort'> & {
    info: Pick<SessionInfo, 'model'> & Partial<Pick<SessionInfo, 'tool'>>;
  },
): GlobalStatusBarPinnedFlags {
  if (bridge.info.tool === 'shell') {
    return {
      pinnedAccount: false,
      pinnedBranch: false,
      pinnedUsage: false,
      pinnedModel: false,
      pinnedDir: !!bridge.cwdShort,
    };
  }
  return {
    pinnedAccount: bridge.canSwitchAuth && !!bridge.onOpenAuthMenu,
    pinnedBranch: !!bridge.branch,
    pinnedUsage: !!bridge.onOpenUsage,
    pinnedModel: !!bridge.info.model,
    pinnedDir: !!bridge.cwdShort,
  };
}

export function formatUsageSummary(
  info: Pick<SessionInfo, 'usage' | 'contextPercent'>,
  fallbackLabel: string,
): string {
  const u = info.usage;
  const totalTokens = u.inputTokens + u.outputTokens + u.cacheReadTokens + u.cacheWriteTokens;
  const parts: string[] = [];
  if (totalTokens > 0) parts.push(fmtTokens(totalTokens));
  if (info.contextPercent != null && Number.isFinite(info.contextPercent)) {
    parts.push(`${Math.round(info.contextPercent)}%`);
  }
  if (u.costUsd > 0 && Number.isFinite(u.costUsd)) {
    parts.push(`$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}`);
  } else if (u.credits > 0 && Number.isFinite(u.credits)) {
    parts.push(`${u.credits.toFixed(2)} cr`);
  }
  return parts.length > 0 ? parts.join(' · ') : fallbackLabel;
}

/** Compact single-metric usage + context% badge for side-chat, review, and note AI side-pane headers (e.g. "12.3k · 18%", "18%", or ""). */
export function formatSideHeaderUsage(u?: Usage, contextPercent?: number | null): string {
  const parts: string[] = [];
  if (u) {
    const tokens = u.inputTokens + u.outputTokens + u.cacheReadTokens + u.cacheWriteTokens;
    if (tokens > 0) parts.push(fmtTokens(tokens));
    else if (u.costUsd > 0 && Number.isFinite(u.costUsd)) parts.push(`$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}`);
    else if (u.credits > 0 && Number.isFinite(u.credits)) parts.push(`${u.credits.toFixed(1)}c`);
  }
  if (contextPercent != null && Number.isFinite(contextPercent)) {
    parts.push(`${Math.round(contextPercent)}%`);
  }
  return parts.join(' · ');
}

export function formatClientVersion(version: string): string {
  const trimmed = version.trim();
  if (!trimmed) return '';
  return /^v/i.test(trimmed) ? trimmed : `v${trimmed}`;
}

export function formatNotesPath(
  notesBridge: Pick<NotesStatusBarBridge, 'vaultName' | 'relPath'> | null,
  fallbackLabel: string,
): string {
  if (!notesBridge) return fallbackLabel;
  if (notesBridge.vaultName && notesBridge.relPath) {
    return `${notesBridge.vaultName}/${notesBridge.relPath}`;
  }
  return notesBridge.vaultName || notesBridge.relPath || fallbackLabel;
}

/** Resolve menu anchor coordinates, falling back to trigger rect on keyboard activation (0, 0). */
export function resolveAuthMenuAnchor(
  eventCoords: { clientX: number; clientY: number },
  rect: { left: number; top: number },
): { clientX: number; clientY: number } {
  return {
    clientX: eventCoords.clientX || rect.left,
    clientY: eventCoords.clientY || rect.top,
  };
}

/** Map non-session/non-home/non-notes workspace views to their exact localized label namespace and key. */
export function resolveWorkspaceLabelSpec(viewKind: View['kind']): WorkspaceLabelSpec | null {
  switch (viewKind) {
    case 'new':
      return { ns: 'statusLine', key: 'newSessionWorkspace' };
    case 'files':
      return { ns: 'statusLine', key: 'filesWorkspace' };
    case 'settings':
    case 'hosts':
    case 'prefs':
      return { ns: 'statusLine', key: 'settingsWorkspace' };
    case 'history':
      return { ns: 'sidebar', key: 'sessionHistory' };
    case 'stats':
      return { ns: 'sidebar', key: 'usageStats' };
    case 'ports':
      return { ns: 'sidebar', key: 'portForwarding' };
    case 'memory':
      return { ns: 'sidebar', key: 'memory' };
    case 'search':
      return { ns: 'searchView', key: 'searchMessages' };
    case 'bot':
    case 'botCreating':
    case 'botEvents':
      return { ns: 'sidebar', key: 'botsWorkspace' };
    case 'connectors':
      return { ns: 'prefsView', key: 'managePlugins' };
    case 'home':
    case 'notes':
    case 'session':
    default:
      return null;
  }
}
