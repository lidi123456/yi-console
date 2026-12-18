// Shared quick-action helpers for Accounts, Quota dialog, and Usage Stats across Home & Sidebar Inbox.
import { useEffect, useMemo, useState, useSyncExternalStore } from 'react';
import { getT, useLang } from './i18n';
import { getState, navigate, useStore, type HostEntry } from './store';
import { agentCaps, isSideChatSession, sessionProjectDir, TOOL_LABEL, type SessionInfo, type ToolKind } from './types';
import { basename, lsGet } from './util';
import { useBots } from './bots';
import { unseenTurn, useNow, useSeenVersion } from './overview';
import { buildInboxBuckets, resolveTriageBarState, type InboxBotCandidate, type InboxItem } from './sidebarRail';
import { openAccountManager } from './components/AccountManagerModal';
import { botDot, needsYouCount } from './components/BotsSection';
import { Icon } from './components/Icon';
import { QuotaDialog } from './components/OverviewPanels';
import { openMenu } from './components/Overlay';

const th = getT('home');
const ts = getT('sidebar');
const tap = getT('agentPicker');

const OPEN_QUOTA_EVENT = 'yi-console:open-quota-dialog';

export interface HomeTriageState {
  active: boolean;
  activeKey: string | null;
}

let pendingHomeTriage: { key?: string; until: number } | null = null;
let homeTriageState: HomeTriageState = { active: false, activeKey: null };
const triageSubs = new Set<() => void>();

function notifyTriage() {
  for (const fn of triageSubs) fn();
}

/** Enter Home Inbox triage mode for the immediately following navigation (keeps Inbox pinned and enables the session triage bar). */
export function markHomeInboxTriage(itemKey?: string) {
  pendingHomeTriage = { key: itemKey, until: Date.now() + 2_000 };
  const nextKey = itemKey ?? null;
  if (!homeTriageState.active || homeTriageState.activeKey !== nextKey) {
    homeTriageState = { active: true, activeKey: nextKey };
    notifyTriage();
  }
}

/** Exit Home Inbox triage mode (e.g. when returning to Overview or switching to a Host drawer session). */
export function exitHomeInboxTriage() {
  pendingHomeTriage = null;
  if (homeTriageState.active || homeTriageState.activeKey !== null) {
    homeTriageState = { active: false, activeKey: null };
    notifyTriage();
  }
}

/** Subscribe reactively to the active Home Inbox triage session state. */
export function useHomeTriage(): HomeTriageState {
  return useSyncExternalStore(
    (cb) => {
      triageSubs.add(cb);
      return () => triageSubs.delete(cb);
    },
    () => homeTriageState,
  );
}

/** Consume the one-shot Home triage marker (returns `{ active, key }`). */
export function consumeHomeInboxTriage(): { active: boolean; key?: string } {
  const cur = pendingHomeTriage;
  pendingHomeTriage = null;
  if (!cur || Date.now() > cur.until) return { active: false };
  return { active: true, key: cur.key };
}

/** Open the multi-host QuotaDialog from anywhere (Home header or Sidebar Inbox quick strip). */
export function openQuotaDialog(hostId?: string) {
  window.dispatchEvent(new CustomEvent<{ hostId?: string }>(OPEN_QUOTA_EVENT, { detail: { hostId } }));
}

/** Global host mounted once in App.tsx so QuotaDialog works regardless of active view. */
export function QuotaDialogHost() {
  const hosts = useStore((s) => s.hosts);
  const connected = hosts.filter((h) => h.status.status === 'connected');
  const [open, setOpen] = useState(false);
  const [targetHostId, setTargetHostId] = useState<string | undefined>(undefined);
  const [openSeq, setOpenSeq] = useState(0);

  useEffect(() => {
    const onOpen = (e: Event) => {
      if (!getState().hosts.some((h) => h.status.status === 'connected')) return;
      const hostId = (e as CustomEvent<{ hostId?: string }>).detail?.hostId;
      setTargetHostId(hostId);
      setOpenSeq((n) => n + 1);
      setOpen(true);
    };
    window.addEventListener(OPEN_QUOTA_EVENT, onOpen);
    return () => window.removeEventListener(OPEN_QUOTA_EVENT, onOpen);
  }, []);

  useEffect(() => {
    if (open && connected.length === 0) {
      setOpen(false);
    }
  }, [open, connected.length]);

  if (!open || connected.length === 0) return null;
  return (
    <QuotaDialog
      key={openSeq}
      hosts={connected}
      initialHostId={targetHostId}
      onClose={() => setOpen(false)}
    />
  );
}

/** Aggregate configured account count and tooltip summary across connected hosts (zero extra RPCs). */
export function collectAccountStats(connected: readonly HostEntry[]): { total: number; tip: string } {
  let total = 0;
  const lines: string[] = [];
  for (const h of connected) {
    const entries: Array<{ text: string; hasActive: boolean; count: number }> = [];
    const hAgents = h.status.hello?.agents;
    if (hAgents && hAgents.length > 0) {
      for (const ai of hAgents) {
        if (ai.capabilities.authMode === 'none') continue;
        const cnt = ai.accountCount ?? 0;
        total += cnt;
        const label = ai.displayName || TOOL_LABEL[ai.id as ToolKind] || ai.id;
        if (ai.activeAccountLabel) {
          entries.push({ text: `${label}: ${ai.activeAccountLabel}`, hasActive: true, count: cnt });
        } else if (cnt > 0) {
          entries.push({ text: `${label} (${cnt})`, hasActive: false, count: cnt });
        }
      }
    } else {
      for (const ti of h.status.hello?.tools ?? []) {
        if (agentCaps(ti.kind).authMode === 'none') continue;
        const cnt = ti.accountCount ?? 0;
        total += cnt;
        const label = TOOL_LABEL[ti.kind] || ti.kind;
        if (ti.activeAccountLabel) {
          entries.push({ text: `${label}: ${ti.activeAccountLabel}`, hasActive: true, count: cnt });
        } else if (cnt > 0) {
          entries.push({ text: `${label} (${cnt})`, hasActive: false, count: cnt });
        }
      }
    }
    if (entries.length) {
      entries.sort((a, b) => (b.hasActive ? 1 : 0) - (a.hasActive ? 1 : 0) || b.count - a.count);
      const shown = entries.slice(0, 4).map((e) => e.text);
      if (entries.length > 4) {
        shown.push(tap('moreTooltipCount', { count: entries.length - 4 }));
      }
      lines.push(connected.length > 1 ? `${h.config.name} · ${shown.join(' · ')}` : shown.join(' · '));
    }
  }
  return { total, tip: lines.length ? lines.join('\n') : th('accountsTip') };
}

/** Launch AccountManagerModal scoped to the remembered or best-matching connected host & tool. */
export function openQuickAccounts(connected: readonly HostEntry[], preferredHostId?: string) {
  const rememberedHost = preferredHostId || lsGet('last-host', '');
  const hostHasAccounts = (h: HostEntry) => {
    const hAgents = h.status.hello?.agents;
    if (hAgents && hAgents.length > 0) {
      return hAgents.some((ai) => ai.capabilities.authMode !== 'none' && (ai.accountCount ?? 0) > 0);
    }
    return (h.status.hello?.tools ?? []).some((ti) => agentCaps(ti.kind).authMode !== 'none' && (ti.accountCount ?? 0) > 0);
  };
  const targetHost =
    connected.find((h) => h.config.id === rememberedHost) ??
    connected.find(hostHasAccounts) ??
    connected[0];
  if (!targetHost) return;
  const targetAgents = targetHost.status.hello?.agents;
  const lastTool = lsGet<ToolKind>('last-tool', 'claude');
  let pickTool: ToolKind | undefined;
  if (targetAgents && targetAgents.length > 0) {
    const manageable = targetAgents.filter((ai) => ai.capabilities.authMode !== 'none');
    pickTool =
      (manageable.some((ai) => ai.id === lastTool && (ai.available || (ai.accountCount ?? 0) > 0))
        ? lastTool
        : undefined) ??
      (manageable.find((ai) => (ai.accountCount ?? 0) > 0)?.id as ToolKind | undefined) ??
      (manageable.find((ai) => ai.available)?.id as ToolKind | undefined);
  } else {
    const hostTools = targetHost.status.hello?.tools ?? [];
    const canManage = (k: ToolKind) => agentCaps(k).authMode !== 'none';
    pickTool =
      (canManage(lastTool) && hostTools.some((ti) => ti.kind === lastTool && (ti.available || (ti.accountCount ?? 0) > 0))
        ? lastTool
        : undefined) ??
      hostTools.find((ti) => canManage(ti.kind) && (ti.accountCount ?? 0) > 0)?.kind ??
      hostTools.find((ti) => canManage(ti.kind) && ti.available)?.kind;
  }
  openAccountManager({ hostId: targetHost.config.id, tool: pickTool });
}

/** Navigate to Usage Stats directly (1 connected host) or show a host picker menu beside the trigger. */
export function openQuickUsageStats(
  connected: readonly HostEntry[],
  anchor?: { clientX: number; clientY: number },
) {
  if (connected.length === 0) return;
  if (connected.length === 1 || !anchor) {
    const remembered = lsGet('last-host', '');
    const pick = connected.find((h) => h.config.id === remembered) ?? connected[0];
    navigate({ kind: 'stats', hostId: pick.config.id });
    return;
  }
  openMenu(
    anchor,
    connected.map((h) => ({
      label: h.config.name,
      icon: h.config.kind === 'local' ? 'laptop' : h.config.kind === 'relay' || h.config.kind === 'proxy' ? 'cloud' : 'server',
      run: () => navigate({ kind: 'stats', hostId: h.config.id }),
    })),
  );
}

function SessionTriageBarInner({
  hostId,
  sessionId,
  info,
  activeKey,
}: {
  hostId: string;
  sessionId: string;
  info: SessionInfo;
  activeKey: string | null;
}) {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const sessions = useStore((s) => s.sessions);
  const botsByHost = useBots((s) => s.byHost);
  const seenV = useSeenVersion();
  const now = useNow(60_000);

  const botCandidates = useMemo<InboxBotCandidate[]>(() => {
    const out: InboxBotCandidate[] = [];
    for (const [hid, bh] of Object.entries(botsByHost)) {
      const h = hosts.find((x) => x.config.id === hid);
      const hName = h?.config.name ?? hid;
      const hKind = h?.config.kind ?? (hid === 'local' ? 'local' : 'ssh');
      for (const b of bh?.list ?? []) {
        const latest = b.tasks.reduce(
          (mx, x) => Math.max(mx, x.lastReport?.at ?? x.endedAt ?? x.startedAt ?? x.createdAt ?? 0),
          0,
        );
        out.push({
          hostId: hid,
          hostName: hName,
          hostKind: hKind,
          botId: b.config.id,
          botName: b.config.name,
          sessionId: b.session?.sessionId,
          attnCount: needsYouCount(b),
          dot: botDot(b),
          updatedAt: latest,
        });
      }
    }
    return out;
  }, [botsByHost, hosts]);

  const buckets = useMemo(
    () =>
      buildInboxBuckets(
        hosts.map((h) => ({ id: h.config.id, name: h.config.name, kind: h.config.kind })),
        sessions,
        botCandidates,
        { activeViewHostId: hostId, activeViewSessionId: sessionId, isUnseen: unseenTurn, now },
      ),
    // seenV keeps unread buckets fresh
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [hosts, sessions, botCandidates, hostId, sessionId, seenV, now],
  );

  const isActiveKeySideChat = useMemo(() => {
    if (!activeKey) return false;
    const sep = activeKey.indexOf('::');
    if (sep <= 0) return false;
    const hid = activeKey.slice(0, sep);
    const sid = activeKey.slice(sep + 2);
    const sc = sessions[hid]?.find((x) => x.id === sid);
    return !!sc && isSideChatSession(sc);
  }, [activeKey, sessions]);

  const { mode, total, activeIdx, nextItem } = resolveTriageBarState(buckets, {
    hostId,
    sessionId,
    activeKey,
    isActiveKeySideChat,
  });

  const openNext = (it: InboxItem) => {
    markHomeInboxTriage(it.key);
    if (it.kind === 'bot') {
      if (it.sessionId) navigate({ kind: 'session', hostId: it.hostId, sessionId: it.sessionId });
      else navigate({ kind: 'bot', botId: it.botId, src: it.hostId });
      return;
    }
    navigate({ kind: 'session', hostId: it.hostId, sessionId: it.s.id });
  };

  const hostName = hosts.find((h) => h.config.id === hostId)?.config.name ?? hostId;
  const repoName = basename(sessionProjectDir(info));
  const wtBranch = info.worktree?.branch.replace(/^yi\//, '');
  const crumb = wtBranch ? `${hostName} / ${repoName} · ${wtBranch}` : repoName ? `${hostName} / ${repoName}` : hostName;

  return (
    <div
      className={`session-triage-bar${mode === 'calm' ? ' is-calm' : mode === 'review' ? ' is-review' : ''}`}
    >
      <div className="session-triage-left">
        <button
          type="button"
          className="session-triage-back"
          onClick={() => {
            exitHomeInboxTriage();
            navigate({ kind: 'home' });
          }}
        >
          <Icon name="back" size={12} />
          <span>{ts('triageBackOverview')}</span>
        </button>
        <span className="session-triage-crumb truncate" title={crumb}>
          {crumb}
        </span>
      </div>
      <div className="session-triage-right">
        {mode !== 'calm' ? (
          <>
            <span className={`session-triage-count${mode === 'review' ? ' is-review' : ''}`}>
              {mode === 'attn'
                ? activeIdx >= 0
                  ? ts('triageProgress', { current: activeIdx + 1, total })
                  : ts('triageRemaining', { total })
                : activeIdx >= 0
                  ? ts('triageReviewProgress', { current: activeIdx + 1, total })
                  : ts('triageReviewRemaining', { total })}
            </span>
            {nextItem && (
              <button
                type="button"
                className={`session-triage-next${mode === 'review' ? ' is-review' : ''}`}
                onClick={() => openNext(nextItem)}
              >
                {ts('inboxNextWaiting')}
              </button>
            )}
          </>
        ) : (
          <span className="session-triage-done">
            <Icon name="check" size={13} />
            {ts('inboxAllCaughtUp')}
          </span>
        )}
      </div>
    </div>
  );
}

/** Contextual session header bar shown only while actively triaging sessions from Inbox / Overview. */
export function SessionTriageBar({
  hostId,
  sessionId,
  info,
}: {
  hostId: string;
  sessionId: string;
  info: SessionInfo;
}) {
  const triage = useHomeTriage();
  if (!triage.active) return null;
  return <SessionTriageBarInner hostId={hostId} sessionId={sessionId} info={info} activeKey={triage.activeKey} />;
}
