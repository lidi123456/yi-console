import { queryAgentCatalog, recordAgentUse, resolveHostAgentCatalog } from '../agentCatalog';
import { botCall, refreshBots, requestAdoptSession, requestEditBotAvatar, switchBotTool, type BotConfig } from '../bots';
import { getT } from '../i18n';
import { isUnknownMethod } from '../rpcError';
import { agentCapsOf, errorToast, getState, handleSessionsRemoved, hostAgents, hostStatus, isSchedulesUnsupported, loadSession, navigate, openNewSession, panelSessionId, replaceView, skey, toast } from '../store';
import { hubCall, rpc } from '../transport';
import { agentCaps, isAiSession, isHostSession, isScheduleEligibleSession, resolveAgentDisplay, resolveSessionBadge, sessionAgentId, sessionToolLabel, type AgentInfo, type HubEvent, type SessionInfo, type ToolKind } from '../types';
import { requestScheduleModal } from './ScheduleModal';
import { filePanelOpenKey, filePanelTreeOpenKey, filePanelViewKey } from '../filePanelLayout';
import { downloadText, isMobile, lsSet, safeFileName, sessionMarkdown, toB64 } from '../util';
import { customHandoffTemplate, handoffPrompt, handoffTemplate, handoffViaSessionRead, templateNeedsDigest, templateNeedsPath } from '../handoff';
import { markSeen, markUnread, unseenTurn } from '../overview';
import { canToggleReadState } from '../sidebarStatus';
import { canReferenceSessions, sessionDigest } from '../sessionRefs';
import { writeClipboard } from '../clipboard';
import { hasAgentAuth } from '../agentAuthMenu';
import { selectDeletable, type BatchDeleteRule } from '../sessionBatchDelete';
import { openAccountManager } from './AccountManagerModal';
import { openAgentPicker } from './AgentPicker';
import { openBatchDeleteModal } from './BatchDeleteModal';
import { openBrowserProfileModal } from './BrowserProfileModal';
import { closeWebTabsMatching, NATIVE_WEB, nativeProfileDelete, nativeProfileStorageId } from './NativeWeb';
import { sideSessionIcon } from './Icon';
import { askConfirm, askText, openMenu, type MenuItem } from './Overlay';

const tx = getT('sessionActions');

/** When the session page receives this, it opens the file panel on "Changes" */
export const OPEN_CHANGES = 'yi-console:open-changes';

/** Sessions whose file panel should switch to "Changes" (and optionally select a specific turn checkpoint).
 *  The event alone isn't enough: a panel that was closed mounts only after the event fired, so it takes the request here */
const pendingChanges = new Set<string>();
const pendingTurns = new Map<string, number>();
const pendingChangesCwd = new Map<string, string>();
export const takeOpenChanges = (hostId: string, sessionId: string) => pendingChanges.delete(skey(hostId, sessionId));
export const takeOpenTurn = (hostId: string, sessionId: string): number | null => {
  const k = skey(hostId, sessionId);
  const t = pendingTurns.get(k);
  pendingTurns.delete(k);
  return t ?? null;
};
export const takeOpenChangesCwd = (hostId: string, sessionId: string): string | null => {
  const k = skey(hostId, sessionId);
  const cwd = pendingChangesCwd.get(k);
  pendingChangesCwd.delete(k);
  return cwd ?? null;
};

/** View changes: go to the session page and open the "Changes" view of the file panel on the right.
 *  When `cwd` is given (e.g. from Overview's ProjectPanel or a side chat card), treat it as a one-shot navigation
 *  override instead of persisting it onto the parent session's file-panel directory preference. */
export function showChanges(hostId: string, targetId: string, cwd?: string) {
  const sessionId = panelSessionId(hostId, targetId);
  const k = skey(hostId, sessionId);
  lsSet(filePanelOpenKey(k), true);
  lsSet(filePanelTreeOpenKey(k), true);
  lsSet(filePanelViewKey(k), 'changes');
  if (cwd) pendingChangesCwd.set(k, cwd);
  else pendingChangesCwd.delete(k);
  pendingChanges.add(k);
  pendingTurns.delete(k);
  navigate({ kind: 'session', hostId, sessionId });
  setTimeout(() => window.dispatchEvent(new CustomEvent(OPEN_CHANGES, { detail: { hostId, sessionId, cwd } })), 0);
}

/** Open the file panel on the "Changes" view scoped to a specific completed turn's checkpoint diff */
export function showTurnDiff(hostId: string, sessionId: string, turn: number) {
  const k = skey(hostId, sessionId);
  lsSet(filePanelOpenKey(k), true);
  lsSet(filePanelTreeOpenKey(k), true);
  lsSet(filePanelViewKey(k), 'changes');
  pendingChanges.add(k);
  pendingTurns.set(k, turn);
  setTimeout(() => window.dispatchEvent(new CustomEvent(OPEN_CHANGES, { detail: { hostId, sessionId, turn } })), 0);
}

export { OPEN_FILE, openFileInPanel, openFilesInPanel, takeOpenFile, takeOpenFiles, type OpenFileReq } from '../store';

// Session actions: shared by the menu at the top right of the session page and the sidebar context menu

/** For export: fetch all events of the session (opening only fetched the most recent part) */
async function allEvents(hostId: string, sessionId: string): Promise<HubEvent[]> {
  const r = await rpc<{ events: HubEvent[] }>(hostId, 'session.history', { sessionId, limit: 20000 });
  return r.events;
}

async function call(hostId: string, sessionId: string, method: string, params: Record<string, unknown> = {}, ok?: string) {
  try {
    await rpc(hostId, method, { sessionId, ...params });
    if (ok) toast(ok);
  } catch (e) {
    errorToast(e);
  }
}

export async function renameSession(hostId: string, info: SessionInfo) {
  const t = await askText({
    title: tx('renameSession'),
    value: info.title || '',
    placeholder: tx('sessionTitle'),
    okText: tx('save'),
  });
  const next = t?.trim();
  if (!next || next === info.title) return;
  await call(hostId, info.id, 'session.rename', { title: next });
  if (info.bot?.role === 'bot' && info.bot.botId) {
    try {
      const full = await botCall<{ config: BotConfig }>('bots.get', { id: info.bot.botId }, hostId);
      if (full?.config && full.config.name !== next) {
        await botCall('bots.save', { config: { ...full.config, name: next } }, hostId);
        await refreshBots(hostId).catch(() => {});
      }
    } catch {
      // Best-effort sync of Bot display name alongside session title
    }
  }
}

export async function exportSession(hostId: string, info: SessionInfo, how: 'copy' | 'download') {
  try {
    const acpAgents = hostStatus(hostId).hello?.acpAgents;
    const md = sessionMarkdown(info, await allEvents(hostId, info.id), sessionToolLabel(info, acpAgents, hostAgents(hostId)));
    if (how === 'copy') toast((await writeClipboard(md)) ? tx('copiedAsMarkdown') : tx('failedToCopy'));
    else await downloadText(`${safeFileName(info.title)}.md`, md);
  } catch (e) {
    errorToast(e);
  }
}

/** Continue with another tool: open the new session dialog with a first message that asks the new tool to read the original
 *  session and report back. The new session gets yi_session read access to the original one, so the default message carries
 *  the session title and id for `session_read`, fetching `session.digest` only when a custom template uses `{digest}`. The
 *  log file (for Cursor, a Markdown export into the upload directory) is only looked up when the template uses {path} /
 *  {format}, or for terminal sessions session_read can't fully see */
export async function handoffSession(hostId: string, info: SessionInfo, opts: { limit?: boolean } = {}) {
  try {
    // The daemon also says whether there's any user message: a session with no conversation yet has nothing to hand off
    // (the menu already filters most empty sessions; this catches ACP sessions created before anything was said, and after /clear).
    // Older daemons don't send hasUser; skip the check then
    let { path, hasUser } = await rpc<{ path: string | null; hasUser?: boolean }>(hostId, 'session.logFile', { sessionId: info.id });
    const agents = hostAgents(hostId);
    const custom = customHandoffTemplate();
    const needDigest = !!custom && templateNeedsDigest(custom);
    let digest = '';
    let supported = true;
    if (needDigest) {
      try {
        digest = await sessionDigest(hostId, info.id);
      } catch (e) {
        if (!isUnknownMethod(e)) throw e;
        supported = false;
      }
    } else if (handoffViaSessionRead(info, agents) || custom) {
      // Lightweight capability check: daemons that support session.readGrants also grant yi_session access on handoffFrom
      try {
        await rpc(hostId, 'session.readGrants', { sessionId: info.id });
      } catch (e) {
        if (!isUnknownMethod(e)) throw e;
        supported = false;
      }
    }
    const tpl = handoffTemplate(info, supported, agents);
    const needPath = templateNeedsPath(tpl) || !supported || !handoffViaSessionRead(info, agents);
    if (!path && needPath && info.mode === 'terminal') {
      // Exporting needs our event log, which has no messages for a terminal session
      toast(tx('noReadableLogForThisTerminalSession'));
      return;
    }
    if (hasUser === false) {
      toast(tx('thisSessionHasNoConversation'));
      return;
    }
    const exported = needPath && !path;
    if (exported) {
      // No readable log file (Cursor): export the whole conversation as Markdown, which needs all events
      const done = toast(tx('loadingConversation'), 'loading');
      let events: HubEvent[];
      try {
        events = await allEvents(hostId, info.id);
      } finally {
        done();
      }
      const acpAgents = hostStatus(hostId).hello?.acpAgents;
      const md = sessionMarkdown(info, events, sessionToolLabel(info, acpAgents, agents));
      const name = `${safeFileName(info.title)}.md`;
      path = (await rpc<{ path: string }>(hostId, 'session.attachFile', { sessionId: info.id, name, data: toB64(md) })).path;
    }
    // From a usage limit: don't default to a tool that is itself waiting for its limit to reset on this host.
    // Open built-in agents report `tool: 'acp'` with their real id in `session.agent`, whereas custom ACP
    // agents keep `from: 'acp'` + `fromAcpAgentId` so NewSession excludes only that custom ACP agent.
    const handoffToolKey = (s: Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'>): ToolKind => {
      const aid = sessionAgentId(s);
      return (aid && !aid.startsWith('acp:') ? aid : s.tool) as ToolKind;
    };
    const avoid = opts.limit
      ? [...new Set((getState().sessions[hostId] ?? []).filter((s) => s.autoResume || s.autoResumePaused).map(handoffToolKey))]
      : undefined;
    openNewSession({
      hostId,
      cwd: info.cwd,
      handoff: {
        from: handoffToolKey(info),
        fromAcpAgentId: info.acpAgentId,
        prompt: handoffPrompt(info, { path: path ?? '', exported, digest, supported, agents }),
        fromId: info.id,
        perm: info.permissionMode,
        avoid,
      },
    });
  } catch (e) {
    errorToast(e);
  }
}

interface ReadGrant {
  sessionId: string;
  title: string;
  tool: string;
  grantedAt: number;
  inherited: boolean;
}

/** Sessions this session's AI may read through yi_session (granted by @ references and hand-offs); clicking one revokes it.
 *  Grants inherited from a side chat's parent are listed but revoked from the parent */
async function readableSessionsMenu(hostId: string, info: SessionInfo) {
  let grants: ReadGrant[];
  try {
    grants = await rpc<ReadGrant[]>(hostId, 'session.readGrants', { sessionId: info.id });
  } catch (e) {
    errorToast(e);
    return;
  }
  if (!grants.length) {
    toast(tx('noReadableSessions'));
    return;
  }
  const agents = hostAgents(hostId);
  const acpAgents = hostStatus(hostId).hello?.acpAgents;
  const hostSessions = getState().sessions[hostId] ?? [];
  const at = { clientX: window.innerWidth / 2, clientY: Math.min(160, window.innerHeight / 3) };
  openMenu(
    at,
    grants.map((g) => {
      const target = hostSessions.find((s) => s.id === g.sessionId);
      const badge = target
        ? resolveSessionBadge(target, agents, acpAgents)
        : (() => {
            const disp = resolveAgentDisplay(g.tool, agents, acpAgents);
            return { tool: g.tool, label: disp.label, color: disp.color };
          })();
      return {
        label: g.title?.trim() || tx('untitledSession'),
        tool: badge.tool,
        toolLabel: badge.label,
        toolColor: badge.color,
        hint: g.inherited ? tx('grantInheritedFromParent') : tx('clickToRevokeReadAccess'),
        disabled: g.inherited,
        run: async () => {
          const ok = await askConfirm({
            title: tx('revokeReadAccessTitle'),
            message: tx('revokeReadAccessMessage', { title: g.title?.trim() || tx('untitledSession') }),
            okText: tx('revoke'),
            danger: true,
          });
          if (!ok) return;
          try {
            await rpc(hostId, 'session.revokeRead', { sessionId: info.id, targetId: g.sessionId });
            // A side chat may still read the target through its main session's grant
            const left = await rpc<ReadGrant[]>(hostId, 'session.readGrants', { sessionId: info.id });
            toast(left.some((x) => x.sessionId === g.sessionId) ? tx('readAccessStillInherited') : tx('readAccessRevoked'));
          } catch (e) {
            errorToast(e);
          }
        },
      };
    }),
  );
}

/** Open the unified batch-delete confirmation checklist for one directory using a quick-clean rule. */
export function openDirBatchDelete(
  hostId: string,
  cwd: string,
  rule: BatchDeleteRule,
  staleDays: number,
  now = Date.now(),
) {
  const st = getState();
  const allHostSessions = st.sessions[hostId] ?? [];
  const activeSessionId =
    st.view.kind === 'session' && st.view.hostId === hostId ? st.view.sessionId : null;
  const sel = selectDeletable(allHostSessions, cwd, rule, {
    staleDays,
    now,
    isUnseen: (s) => unseenTurn(hostId, s),
    activeSessionId,
  });
  if (sel.candidates.length === 0) {
    toast(tx('batchNothingToClean'), 'info');
    return;
  }
  openBatchDeleteModal({
    hostId,
    cwd,
    rule,
    candidates: sel.candidates,
    defaultSelectedIds: sel.defaultSelectedIds,
    protectedCount: sel.protectedCount,
  });
}

export async function deleteSession(hostId: string, info: SessionInfo, deleteProfile?: boolean) {
  const name = info.title || tx('newSession');
  const st = getState();
  const profileId = info.tool === 'browser' ? info.browser?.profileId : undefined;
  const otherOwners = profileId
    ? (st.sessions[hostId] ?? []).filter((s) => s.id !== info.id && s.browser?.profileId === profileId).length
    : 0;
  const willDeleteProfile = !!profileId && otherOwners === 0 && (deleteProfile ?? !info.browser?.persist);
  const message = info.worktree
    ? tx('deleteSessionWithWorktreeNote', { branch: info.worktree.branch })
    : info.tool === 'browser' && info.browser
      ? willDeleteProfile
        ? tx('deleteBrowserWithContainer', { name: info.browser.profileName })
        : tx('deleteBrowserKeepContainer', { name: info.browser.profileName })
      : tx('onlyRemovesTheRecordIn');
  const ok = await askConfirm({
    title: tx('deleteSession', { name }),
    message,
    okText: tx('delete'),
    danger: true,
  });
  if (!ok) return;
  try {
    await rpc(hostId, 'session.delete', {
      sessionId: info.id,
      ...(willDeleteProfile ? { deleteProfile: true } : {}),
    });
  } catch (e) {
    errorToast(e);
    return;
  }
  if (info.tool === 'browser') {
    void hubCall('browser.devtools.close', { id: hostId, sessionId: info.id }).catch(() => {});
    closeWebTabsMatching((k) => k.startsWith(`bs:${hostId}:${info.id}:`));
    const isLocalHost = st.hosts.find((h) => h.config.id === hostId)?.config.kind === 'local';
    if (willDeleteProfile && profileId && NATIVE_WEB) {
      // Also clean up any legacy local WebView2 directory for deleted remote containers
      void nativeProfileDelete(nativeProfileStorageId(hostId, isLocalHost, profileId)).catch(isLocalHost ? errorToast : () => {});
    }
  }
  handleSessionsRemoved(hostId, [info.id]);
}

/** /clear: delete this session's chat history and reset usage; the next message starts a new tool session; the Yi Console session stays the same */
export async function clearSession(hostId: string, info: SessionInfo) {
  const busy = info.status === 'running' || info.status === 'waiting-permission' || info.status === 'starting';
  const tool = sessionToolLabel(info, hostStatus(hostId).hello?.acpAgents, hostAgents(hostId)) || tx('clearToolGeneric');
  const ok = await askConfirm({
    title: tx('clearThisConversation'),
    message: busy ? tx('clearConversationMessageBusy', { tool }) : tx('clearConversationMessage', { tool }),
    okText: tx('clear'),
    danger: true,
  });
  if (!ok) return;
  await call(hostId, info.id, 'session.clear', {}, tx('conversationCleared'));
}

/** Migrate a main-directory session in-place into an isolated Git worktree */
export async function enterWorktree(hostId: string, info: SessionInfo) {
  try {
    const updated = await rpc<SessionInfo>(hostId, 'session.enterWorktree', { sessionId: info.id });
    toast(tx('enteredWorktreeToast', { branch: updated.worktree?.branch ?? '' }), 'info');
  } catch (e) {
    errorToast(e);
  }
}

/** Rename the Git branch of a session's bound worktree in-place (`git branch -m`) */
export async function renameWorktreeBranch(hostId: string, info: SessionInfo) {
  if (!info.worktree) return;
  const v = await askText({
    title: tx('renameWorktreeBranchTitle'),
    value: info.worktree.branch,
    placeholder: tx('worktreeBranchPlaceholder'),
    okText: tx('save'),
  });
  const next = v?.trim();
  if (!next || next === info.worktree.branch) return;
  try {
    const updated = await rpc<SessionInfo>(hostId, 'session.renameWorktree', {
      sessionId: info.id,
      branch: next,
    });
    toast(tx('worktreeBranchRenamed', { branch: updated.worktree?.branch ?? next }));
  } catch (e) {
    errorToast(e);
  }
}

/** Switch the same session between chat mode and terminal mode; the tool continues its original session */
export async function switchMode(hostId: string, info: SessionInfo) {
  const to = info.mode === 'terminal' ? 'structured' : 'terminal';
  const busy = info.status === 'running' || info.status === 'waiting-permission';
  if (to === 'terminal' && busy) {
    const ok = await askConfirm({
      title: tx('switchToTerminalMode'),
      message: tx('aiIsReplyingSwitchingModes'),
      okText: tx('switch'),
    });
    if (!ok) return;
  }
  await call(hostId, info.id, 'session.setMode', { mode: to });
}

/** Open a terminal (shell session) on the host: a local terminal for this machine, a terminal on the remote machine for SSH / relay hosts */
export async function openTerminal(hostId: string, cwd = '~') {
  try {
    const dir = cwd.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || cwd;
    const info = await rpc<SessionInfo>(hostId, 'session.create', {
      tool: 'shell',
      cwd,
      mode: 'terminal',
      title: `${tx('terminal')} · ${dir}`,
      cols: 120,
      rows: 32,
    });
    navigate({ kind: 'session', hostId, sessionId: info.id });
  } catch (e) {
    errorToast(e);
  }
}

/** A new empty session with the same host, directory, tool, UI, permission mode, model, thinking level and (terminal)
 *  command; no history, title, attachments or computer-use grant */
export async function duplicateSession(hostId: string, info: SessionInfo) {
  try {
    const caps = agentCapsOf(hostId, info);
    const n = await rpc<SessionInfo>(hostId, 'session.create', {
      agent: sessionAgentId(info) ?? undefined,
      tool: info.tool,
      acpAgentId: info.acpAgentId || undefined,
      cwd: info.cwd,
      mode: isAiSession(info) && !caps.terminal ? 'structured' : info.mode,
      permissionMode: info.permissionMode || undefined,
      model: info.model || undefined,
      effort: info.effort || undefined,
      modelConfig: Object.fromEntries((info.modelConfigOptions ?? []).filter((o) => o.currentValue).map((o) => [o.id, o.currentValue])),
      command: info.command || undefined,
      cols: 120,
      rows: 32,
    });
    navigate({ kind: 'session', hostId, sessionId: n.id });
  } catch (e) {
    errorToast(e);
  }
}

/** Command to continue this session from the command line (the tool's own session ID) */
function resumeCommand(hostId: string, info: SessionInfo): string | null {
  const id = info.externalId;
  if (!id) return null;
  const tpl = agentCapsOf(hostId, info).resumeCliTemplate;
  return tpl ? tpl.replace('{id}', id) : null;
}

/** Copy session IDs: the tool's own ID (absent before a tool session exists), the resume command, the Yi Console internal ID */
function idItems(hostId: string, info: SessionInfo, opts?: { omitResume?: boolean }): MenuItem[] {
  const copy = (text: string, msg: string) => () => writeClipboard(text).then(() => toast(msg));
  const cmd = opts?.omitResume ? null : resumeCommand(hostId, info);
  const tool = sessionToolLabel(info, hostStatus(hostId).hello?.acpAgents, hostAgents(hostId));
  return [
    ...(info.externalId
      ? [
          {
            label: tx('copySessionId', { tool }),
            icon: 'copy',
            hint: info.externalId.slice(0, 8),
            run: copy(info.externalId, tx('copiedSessionId', { tool })),
          },
        ]
      : []),
    ...(cmd ? [{ label: tx('copyResumeCommand'), icon: 'terminal', run: copy(cmd, tx('copied', { cmd })) }] : []),
    {
      label: tx('copyYiConsoleSessionId'),
      icon: 'copy',
      hint: info.id.slice(0, 8),
      run: copy(info.id, tx('copiedYiConsoleSessionId')),
    },
  ];
}

/** Files sessions have no process or conversation: only the session-record actions and directory shortcuts make sense */
function filesMenu(
  hostId: string,
  info: SessionInfo,
  inSession?: boolean,
  reorderItems?: MenuItem[],
  onSelectMultiple?: () => void,
): (MenuItem | '-')[] {
  const sid = info.id;
  return [
    ...(inSession ? [] : [{ label: tx('open'), icon: 'folder', run: () => navigate({ kind: 'session', hostId, sessionId: sid }) }]),
    {
      label: tx('rename'),
      icon: 'edit',
      hint: isMobile() ? undefined : inSession ? tx('doubleClickTitle') : 'F2',
      run: () => renameSession(hostId, info),
    },
    { label: info.pinned ? tx('unpin') : tx('pin'), icon: 'pin', run: () => call(hostId, sid, 'session.pin', { pinned: !info.pinned }) },
    ...(!inSession && onSelectMultiple
      ? [{ label: tx('selectMultiple'), icon: 'check-sq', run: onSelectMultiple }]
      : []),
    ...(reorderItems?.length ? ['-' as const, ...reorderItems] : []),
    '-',
    ...(inSession ? [] : [{ label: tx('viewChanges'), icon: 'diff', run: () => showChanges(hostId, sid) }]),
    { label: tx('portForwarding'), icon: 'external', run: () => navigate({ kind: 'ports', hostId }) },
    { label: tx('copyDirectoryPath'), icon: 'copy', run: () => writeClipboard(info.cwd).then(() => toast(tx('pathCopied'))) },
    '-',
    { label: tx('deleteSession2'), icon: 'trash', danger: true, run: () => deleteSession(hostId, info) },
  ];
}

/** Browser sessions have no AI coding process directly: expose browser-specific record & container actions */
function browserMenu(hostId: string, info: SessionInfo, inSession?: boolean, reorderItems?: MenuItem[]): (MenuItem | '-')[] {
  const sid = info.id;
  const pid = info.browser?.profileId;
  const otherOwners = pid
    ? (getState().sessions[hostId] ?? []).filter((s) => s.id !== sid && s.browser?.profileId === pid).length
    : 1;
  return [
    ...(inSession ? [] : [{ label: tx('open'), icon: 'globe', run: () => navigate({ kind: 'session', hostId, sessionId: sid }) }]),
    {
      label: tx('rename'),
      icon: 'edit',
      hint: isMobile() ? undefined : inSession ? tx('doubleClickTitle') : 'F2',
      run: () => renameSession(hostId, info),
    },
    { label: info.pinned ? tx('unpin') : tx('pin'), icon: 'pin', run: () => call(hostId, sid, 'session.pin', { pinned: !info.pinned }) },
    ...(reorderItems?.length ? ['-' as const, ...reorderItems] : []),
    '-',
    { label: tx('manageBrowserContainers'), icon: 'layers', run: () => openBrowserProfileModal(hostId) },
    { label: tx('portForwarding'), icon: 'external', run: () => navigate({ kind: 'ports', hostId }) },
    {
      label: tx('copyYiConsoleSessionId'),
      icon: 'copy',
      hint: sid.slice(0, 8),
      run: () => writeClipboard(sid).then(() => toast(tx('copiedYiConsoleSessionId'))),
    },
    '-',
    { label: tx('deleteSession2'), icon: 'trash', danger: true, run: () => deleteSession(hostId, info) },
    ...(pid && otherOwners === 0
      ? [
          {
            label: tx('deleteSessionAndContainer'),
            icon: 'trash',
            danger: true,
            run: () => deleteSession(hostId, info, true),
          },
        ]
      : []),
  ];
}

/** Whether "Continue in Another Tool" should appear in the session menu.
 *  Chat mode: a Level-2 / HostActive account switch or resume fallback clears `externalId` while keeping the session's
 *  conversation history (`session.logFile` falls back to counting stored user messages and exporting Markdown), whereas a
 *  fresh or `/clear`-ed session has none of `externalId`, `turn`, `usage` or `promptCount`.
 *  Terminal mode: the daemon works out the tool session when asked (`session.logFile`); Cursor's and Antigravity's
 *  sessions have no readable log, and the Markdown export needs our events, which a terminal session doesn't have. */
export function canHandoffSession(info: SessionInfo, promptCount?: number, agents?: readonly AgentInfo[]): boolean {
  if (!isAiSession(info) || info.parentId || info.bot?.role === 'bot') return false;
  if (info.mode === 'structured') {
    const u = info.usage;
    const hasUsage =
      !!u &&
      (u.inputTokens > 0 || u.outputTokens > 0 || u.cacheReadTokens > 0 || u.cacheWriteTokens > 0 || u.costUsd > 0 || u.credits > 0);
    return !!(info.externalId || info.turn || hasUsage || (promptCount ?? 0) > 0);
  }
  const caps = agentCaps(info, agents);
  return info.mode === 'terminal' && (caps.history.localReadable || !!caps.handoffFormatHintKey);
}

/** Focused menu for a Bot's main conversation session (excludes coding-workspace, terminal, handoff, and raw delete actions) */
function botSessionMenu(
  hostId: string,
  info: SessionInfo,
  opts: {
    inSession?: boolean;
    onPromptOutline?: () => void;
    outlineActive?: boolean;
    promptCount?: number;
    menuAnchor?: { clientX: number; clientY: number };
  },
): (MenuItem | '-')[] {
  const alive = info.status !== 'exited' && info.status !== 'error';
  const sid = info.id;
  const mobile = isMobile();
  const botId = info.bot?.botId;
  const tBots = getT('bots');
  const host = getState().hosts.find((h) => h.config.id === hostId);
  const hostHello = host?.status.status === 'connected' ? host.status.hello : undefined;
  const botCandidates = queryAgentCatalog(resolveHostAgentCatalog(hostHello), { isBot: true }).flat;
  return [
    ...(opts.inSession ? [] : [{ label: tx('open'), icon: 'chat', run: () => navigate({ kind: 'session', hostId, sessionId: sid }) }]),
    {
      label: tx('rename'),
      icon: 'edit',
      hint: mobile ? undefined : opts.inSession ? tx('doubleClickTitle') : 'F2',
      run: () => renameSession(hostId, info),
    },
    ...(botId
      ? [{ label: tBots('changeAvatar'), icon: 'image', run: () => requestEditBotAvatar(hostId, botId) }]
      : []),
    { label: tx('clearConversation'), icon: 'trash', run: () => clearSession(hostId, info) },
    ...(hasAgentAuth(agentCapsOf(hostId, info))
      ? [
          {
            label: tx('switchOrManageAccount'),
            icon: 'key',
            run: () =>
              openAccountManager({
                hostId,
                tool: (sessionAgentId(info) ?? info.tool) as ToolKind,
                sessionId: sid,
                accountId: info.accountId,
              }),
          },
        ]
      : []),
    ...(botId && botCandidates.length > 1
      ? (() => {
          const agentsList = hostAgents(hostId);
          const curBotAgent = sessionAgentId(info) ?? info.tool;
          const curDisp = resolveAgentDisplay(curBotAgent, agentsList);
          return [
            {
              label: tBots('switchBotTool'),
              icon: 'forward',
              hint: curDisp.label,
              run: () => {
                const anchor = opts.menuAnchor ?? {
                  clientX: Math.max(16, window.innerWidth - 240),
                  clientY: 52,
                };
                openAgentPicker({
                  items: botCandidates,
                  value: curBotAgent,
                  point: anchor,
                  onSelect: (tk) => {
                    if (tk === curBotAgent) return;
                    const disp = resolveAgentDisplay(tk, agentsList);
                    void switchBotTool(hostId, botId, tk, 'bot')
                      .then((res) => {
                        recordAgentUse(tk);
                        toast(tBots('botToolSwitched', { tool: disp.label }));
                        const nextSid = res.session?.sessionId;
                        if (nextSid && nextSid !== sid) {
                          replaceView({ kind: 'session', hostId, sessionId: nextSid });
                        }
                      })
                      .catch(errorToast);
                  },
                });
              },
            },
          ];
        })()
      : []),
    '-',
    ...(opts.onPromptOutline
      ? [
          {
            label: tx('promptOutline'),
            icon: 'list',
            active: opts.outlineActive,
            hint: opts.promptCount ? String(opts.promptCount) : undefined,
            run: opts.onPromptOutline,
          },
        ]
      : []),
    { label: tx('copyAsMarkdown'), icon: 'copy', run: () => exportSession(hostId, info, 'copy') },
    { label: tx('exportMarkdownFile'), icon: 'download', run: () => exportSession(hostId, info, 'download') },
    ...idItems(hostId, info, { omitResume: true }),
    '-',
    ...(alive ? [{ label: tx('stopProcess'), icon: 'power', run: () => call(hostId, sid, 'session.kill', {}, tx('stopped')) }] : []),
    ...(opts.inSession
      ? [{ label: tx('reload'), icon: 'refresh', run: () => loadSession(hostId, sid, true).catch(errorToast) }]
      : []),
  ];
}

export function sessionMenu(
  hostId: string,
  info: SessionInfo,
  opts: {
    inSession?: boolean;
    onMemory?: () => void;
    onNotes?: () => void;
    /** Desktop exposes "New Side Chat" in the top bar, so this entry only appears in the menu on mobile */
    onNewSideChat?: () => void;
    /** Sidebar-only entry point into inline workspace multi-select (also used by mobile touch long-press) */
    onSelectMultiple?: () => void;
    onPromptOutline?: () => void;
    outlineActive?: boolean;
    promptCount?: number;
    /** On mobile the bottom terminal panel toggle lives in the menu (its top-bar spot is taken by usage) */
    term?: boolean;
    onToggleTerm?: () => void;
    menuAnchor?: { clientX: number; clientY: number };
    /** Touch-only reorder entries supplied by Sidebar for movable rows */
    reorderItems?: MenuItem[];
  } = {},
): (MenuItem | '-')[] {
  const alive = info.status !== 'exited' && info.status !== 'error';
  const sid = info.id;
  const mobile = isMobile();
  const curView = getState().view;
  const isCurrentSession = !!opts.inSession || (curView.kind === 'session' && curView.hostId === hostId && curView.sessionId === sid);
  if (info.tool === 'files') return filesMenu(hostId, info, opts.inSession, opts.reorderItems, opts.onSelectMultiple);
  if (info.tool === 'browser') return browserMenu(hostId, info, opts.inSession, opts.reorderItems);
  if (info.bot?.role === 'bot') return botSessionMenu(hostId, info, opts);
  return [
    ...(opts.inSession ? [] : [{ label: tx('open'), icon: 'chat', run: () => navigate({ kind: 'session', hostId, sessionId: sid }) }]),
    {
      label: tx('rename'),
      icon: 'edit',
      hint: mobile ? undefined : opts.inSession ? tx('doubleClickTitle') : 'F2',
      run: () => renameSession(hostId, info),
    },
    ...(info.parentId || info.bot
      ? []
      : [
    ...(isHostSession(info)
      ? [
          {
            label: info.pinned ? tx('unpin') : tx('pin'),
            icon: 'pin',
            run: () => call(hostId, sid, 'session.pin', { pinned: !info.pinned }),
          },
          ...(!opts.inSession && opts.onSelectMultiple
            ? [{ label: tx('selectMultiple'), icon: 'check-sq', run: opts.onSelectMultiple }]
            : []),
          ...(!isCurrentSession && canToggleReadState(info)
            ? [
                unseenTurn(hostId, info)
                  ? {
                      label: tx('markAsRead'),
                      icon: 'check',
                      run: () => markSeen([{ hostId, sessionId: sid, endedAt: info.turn!.endedAt }]),
                    }
                  : {
                      label: tx('markAsUnread'),
                      icon: 'eye',
                      run: () => markUnread(hostId, sid, info.turn!.endedAt!),
                    },
              ]
            : []),
        ]
      : []),
        ]),
    ...(opts.reorderItems?.length ? ['-' as const, ...opts.reorderItems, '-' as const] : []),
    ...(info.parentId ? [] : [{ label: tx('newWithSameSettings'), icon: 'plus', run: () => duplicateSession(hostId, info) }]),
    ...(agentCapsOf(hostId, info).terminal && isAiSession(info) && !info.parentId
      ? [
          info.mode === 'terminal'
            ? { label: tx('switchToChatMode'), icon: 'chat', run: () => switchMode(hostId, info) }
            : { label: tx('switchToTerminalMode2'), icon: 'terminal', run: () => switchMode(hostId, info) },
        ]
      : []),
    ...(isAiSession(info) && info.mode !== 'terminal' ? [{ label: tx('clearConversation'), icon: 'trash', run: () => clearSession(hostId, info) }] : []),
    ...(hasAgentAuth(agentCapsOf(hostId, info)) && !info.parentId
      ? [
          {
            label: tx('switchOrManageAccount'),
            icon: 'key',
            run: () =>
              openAccountManager({
                hostId,
                tool: (sessionAgentId(info) ?? info.tool) as ToolKind,
                sessionId: sid,
                accountId: info.accountId,
              }),
          },
        ]
      : []),
    ...(canHandoffSession(info, opts.promptCount, hostAgents(hostId))
      ? [{ label: tx('continueInAnotherTool'), icon: 'forward', run: () => handoffSession(hostId, info) }]
      : []),
    ...(isScheduleEligibleSession(info) && !isSchedulesUnsupported(hostId)
      ? [
          {
            label: tx('scheduledTasks'),
            icon: 'clock',
            hint: info.activeScheduleCount ? String(info.activeScheduleCount) : undefined,
            run: () => requestScheduleModal({ hostId, sessionId: sid }),
          },
        ]
      : []),
    ...(!info.bot && !info.parentId && info.mode === 'structured' && isAiSession(info) && agentCapsOf(hostId, info).mcp
      ? [
          {
            label: getT('bots')('adoptSessionMenuBtn'),
            icon: 'bot',
            run: () => requestAdoptSession(hostId, sid),
          },
        ]
      : []),
    ...(isHostSession(info) && info.mode === 'structured' && isAiSession(info) && !info.worktree
      ? [
          {
            label: tx('enterIsolatedWorktree'),
            icon: 'git-branch',
            disabled: info.status === 'running' || info.status === 'starting' || info.status === 'waiting-permission',
            run: () => void enterWorktree(hostId, info),
          },
        ]
      : []),
    ...(isHostSession(info) && info.worktree
      ? [
          {
            label: tx('renameWorktreeBranch'),
            icon: 'git-branch',
            run: () => void renameWorktreeBranch(hostId, info),
          },
        ]
      : []),
    '-',
    // Top-bar actions (usage on all viewports; new side chat and bottom terminal panel on desktop) are not repeated in the menu
    ...(opts.onNewSideChat && info.tool !== 'shell' && info.mode === 'structured' && !info.sideChat && mobile
      ? [{ label: tx('newSideChat'), icon: 'sideChat', hint: '/side', run: opts.onNewSideChat }]
      : []),
    { label: tx('viewChanges'), icon: 'diff', run: () => showChanges(hostId, sid) },
    ...(opts.onMemory && info.tool !== 'shell' && info.mode === 'structured' ? [{ label: tx('memory'), icon: 'book', run: opts.onMemory }] : []),
    ...(opts.onNotes && info.tool !== 'shell' && info.mode === 'structured' ? [{ label: getT('notes')('notes'), icon: 'note', run: opts.onNotes }] : []),
    ...(canReferenceSessions(info) ? [{ label: tx('readableSessions'), icon: 'eye', run: () => void readableSessionsMenu(hostId, info) }] : []),
    ...(opts.onPromptOutline && info.tool !== 'shell' && info.mode === 'structured'
      ? [
          {
            label: tx('promptOutline'),
            icon: 'list',
            active: opts.outlineActive,
            hint: opts.promptCount ? String(opts.promptCount) : undefined,
            run: opts.onPromptOutline,
          },
        ]
      : []),
    ...(opts.onToggleTerm && info.tool !== 'shell' && mobile
      ? [{ label: opts.term ? tx('hideTerminalPanel') : tx('openTerminalPanel'), icon: 'terminal', run: opts.onToggleTerm }]
      : []),
    { label: tx('copyAsMarkdown'), icon: 'copy', run: () => exportSession(hostId, info, 'copy') },
    { label: tx('exportMarkdownFile'), icon: 'download', run: () => exportSession(hostId, info, 'download') },
    { label: tx('browseWorkingDirectory'), icon: 'folder', run: () => navigate({ kind: 'files', hostId, path: info.cwd }) },
    { label: tx('portForwarding'), icon: 'external', run: () => navigate({ kind: 'ports', hostId }) },
    { label: tx('copyDirectoryPath'), icon: 'copy', run: () => writeClipboard(info.cwd).then(() => toast(tx('pathCopied'))) },
    ...idItems(hostId, info),
    '-',
    ...(alive ? [{ label: tx('stopProcess'), icon: 'power', run: () => call(hostId, sid, 'session.kill', {}, tx('stopped')) }] : []),
    ...(opts.inSession
      ? [{ label: tx('reload'), icon: 'refresh', run: () => loadSession(hostId, sid, true).catch(errorToast) }]
      : []),
    { label: tx('deleteSession2'), icon: 'trash', danger: true, run: () => deleteSession(hostId, info) },
  ];
}

/** Context menu for a side chat / AI review card on the Overview page */
export function sideSessionMenu(hostId: string, side: SessionInfo, parent: SessionInfo): (MenuItem | '-')[] {
  const alive = side.status !== 'exited' && side.status !== 'error';
  return [
    { label: tx('openSideChat'), icon: sideSessionIcon(!!side.review), run: () => navigate({ kind: 'session', hostId, sessionId: side.id }) },
    { label: tx('openParentSession'), icon: 'chat', run: () => navigate({ kind: 'session', hostId, sessionId: parent.id }) },
    { label: tx('rename'), icon: 'edit', run: () => renameSession(hostId, side) },
    '-',
    { label: tx('copyAsMarkdown'), icon: 'copy', run: () => exportSession(hostId, side, 'copy') },
    { label: tx('exportMarkdownFile'), icon: 'download', run: () => exportSession(hostId, side, 'download') },
    ...idItems(hostId, side),
    '-',
    ...(alive ? [{ label: tx('stopProcess'), icon: 'power', run: () => call(hostId, side.id, 'session.kill', {}, tx('stopped')) }] : []),
    { label: tx('deleteSideChat'), icon: 'trash', danger: true, run: () => deleteSession(hostId, side) },
  ];
}
