import { useEffect, useMemo, useState } from 'react';
import { parseAnsi, stripAnsi } from '../ansi';
import { filterDedupedStatusLineItems, setSessionGitChanged, type GlobalStatusBarPinnedFlags } from '../globalStatusBarState';
import { getT, trErr, trKey, useLang } from '../i18n';
import { agentCapsOf, useStore } from '../store';
import { rpc } from '../transport';
import { agentCaps, findAgentInfo, sessionAgentId, sessionToolLabel, type AcpAgentInfo, type AgentInfo, type DaemonSettings, type ErrorDetail, type HubEvent, type Quota, type SessionInfo, type StatusLineSettings } from '../types';
import { basename, fmtTokens, shortPath, STATUS_LABEL } from '../util';

export { parseAnsi };

const t = getT('statusLine');

export const DEFAULT_STATUS_LINE: StatusLineSettings = {
  items: ['model', 'context', 'branch', 'tokens', 'cost'],
  template: '',
  command: '',
  useClaude: true,
};

/** Built-in fields: id, name shown in settings, description */
export function getStatusFields(): [string, string, string][] {
  return [
    ['model', t('fieldModelName'), t('fieldModelDesc')],
    ['context', t('fieldContextName'), t('fieldContextDesc')],
    ['tokens', t('fieldTokensName'), t('fieldTokensDesc')],
    ['cost', t('fieldCostName'), t('fieldCostDesc')],
    ['lastTurn', t('fieldLastTurnName'), t('fieldLastTurnDesc')],
    ['branch', t('fieldBranchName'), t('fieldBranchDesc')],
    ['dir', t('fieldDirName'), t('fieldDirDesc')],
    ['cwd', t('fieldCwdName'), t('fieldCwdDesc')],
    ['status', t('fieldStatusName'), t('fieldStatusDesc')],
    ['tool', t('fieldToolName'), t('fieldToolDesc')],
    ['account', t('fieldAccountName'), t('fieldAccountDesc')],
    ['quota', t('fieldQuotaName'), t('fieldQuotaDesc')],
  ];
}

/** Variables usable in the template */
export const TEMPLATE_VARS = ['model', 'context', 'tokens', 'cost', 'lastTurn', 'branch', 'dirty', 'changed', 'ahead', 'behind', 'dir', 'cwd', 'status', 'tool', 'account', 'title', 'quota', 'command'];

const GIT_KEYS = ['branch', 'dirty', 'changed', 'ahead', 'behind'];
const COMPACT_LOCAL_KEYS = new Set(['model', 'context', 'tokens', 'cost', 'lastTurn', 'account', 'tool', 'status']);
const COMPACT_DEFAULT_ITEMS = ['model', 'context', 'tokens', 'cost', 'lastTurn'];

// ---------- Host settings cache: fetched once per host, invalidated when the settings page saves ----------

const settingsCache = new Map<string, Promise<StatusLineSettings>>();
const listeners = new Set<() => void>();

function hostStatusLine(hostId: string) {
  let p = settingsCache.get(hostId);
  if (!p) {
    p = rpc<DaemonSettings>(hostId, 'settings.get')
      .then((s) => ({ ...DEFAULT_STATUS_LINE, ...(s.statusLine ?? {}) }))
      .catch(() => DEFAULT_STATUS_LINE);
    settingsCache.set(hostId, p);
  }
  return p;
}

export function invalidateStatusLine(hostId: string) {
  settingsCache.delete(hostId);
  for (const f of listeners) f();
}

function Ansi({ text }: { text: string }) {
  const spans = useMemo(() => parseAnsi(text), [text]);
  return (
    <span className="sl-cmd">
      {spans.map((p, i) => (
        <span key={i} style={p.style}>
          {p.text}
        </span>
      ))}
    </span>
  );
}

// ---------- Values ----------

interface Git {
  branch: string;
  detached?: boolean;
  ahead: number;
  behind: number;
  changed: number;
}

function lastTurnMs(events: HubEvent[]): number | null {
  for (let i = events.length - 1; i >= 0; i--) {
    if (events[i].kind !== 'turn_end') continue;
    const end = events[i].ts;
    let start: number | null = null;
    for (let j = i - 1; j >= 0 && events[j].kind !== 'turn_end'; j--) if (events[j].kind === 'user_message') start = events[j].ts;
    return start == null ? null : end - start;
  }
  return null;
}

const fmtMs = (ms: number) => (ms < 60_000 ? `${(ms / 1000).toFixed(1)}s` : `${Math.floor(ms / 60_000)}m${String(Math.round((ms % 60_000) / 1000)).padStart(2, '0')}s`);

function values(
  info: SessionInfo,
  events: HubEvent[],
  git: Git | null,
  quota: Quota | null,
  cmd: string,
  home?: string,
  acpAgents?: readonly AcpAgentInfo[],
  agents?: readonly AgentInfo[],
) {
  const u = info.usage;
  const tokens = u.inputTokens + u.outputTokens + u.cacheReadTokens + u.cacheWriteTokens;
  const turn = lastTurnMs(events);
  const q = quota?.windows.filter((w) => w.usedPercent != null).sort((a, b) => (b.usedPercent ?? 0) - (a.usedPercent ?? 0))[0];
  const qLabel = q ? (q.labelKey ? trKey(q.labelKey, q.label, q.labelParams ?? undefined) : q.label) : '';
  const cost = [u.costUsd ? `$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}` : '', u.credits ? `${u.credits.toFixed(2)} credits` : '']
    .filter(Boolean)
    .join(' ');
  const branchLabel = git ? (git.detached ? t('detachedHead') : git.branch) : '';
  const v: Record<string, string> = {
    model: info.model ?? '',
    context: info.contextPercent != null ? `${t('context')} ${Math.round(info.contextPercent)}%` : '',
    tokens: tokens ? `${fmtTokens(tokens)} tokens` : '',
    cost,
    lastTurn: turn != null ? `${t('last')} ${fmtMs(turn)}` : '',
    branch: branchLabel,
    dirty: git && git.changed > 0 ? '*' : '',
    changed: git ? String(git.changed) : '',
    ahead: git?.ahead ? `↑${git.ahead}` : '',
    behind: git?.behind ? `↓${git.behind}` : '',
    dir: basename(info.cwd),
    cwd: shortPath(info.cwd, home),
    status: STATUS_LABEL[info.status] ?? info.status,
    tool: sessionToolLabel(info, acpAgents, agents),
    account:
      info.accountLabel ??
      (agentCaps(info, agents).authMode === 'providerAuth' ? (findAgentInfo(agents, info)?.activeAccountLabel ?? '') : ''),
    title: info.title,
    quota: q ? `${qLabel} ${Math.round(q.usedPercent ?? 0)}%` : '',
    command: cmd,
  };
  return v;
}

/** Display of built-in fields (the branch field includes change count and ahead/behind) */
function itemText(id: string, v: Record<string, string>, git: Git | null) {
  if (id === 'branch') {
    if (!git) return '';
    return [`⎇ ${v.branch}`, git.changed ? `±${git.changed}` : '', v.ahead, v.behind].filter(Boolean).join(' ');
  }
  return v[id] ?? '';
}

export function StatusLine({
  hostId,
  info,
  events,
  compact = false,
  reserveSpace = false,
  slotMode = false,
  pinnedFlags,
  onClick,
}: {
  hostId: string;
  info: SessionInfo;
  events: HubEvent[];
  compact?: boolean;
  reserveSpace?: boolean;
  slotMode?: boolean;
  pinnedFlags?: GlobalStatusBarPinnedFlags;
  onClick?: () => void;
}) {
  useLang();
  const [cfg, setCfg] = useState<StatusLineSettings | null>(null);
  const [git, setGit] = useState<Git | null>(null);
  const [cmd, setCmd] = useState<{ text: string; source: string } | null>(null);
  const [errState, setErrState] = useState<{ message: string; detail?: ErrorDetail | null } | null>(null);
  const [quota, setQuota] = useState<Quota | null>(null);
  const [tick, setTick] = useState(0);
  const hello = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello);
  const home = hello?.home;

  useEffect(() => {
    let alive = true;
    const load = () => hostStatusLine(hostId).then((c) => alive && setCfg(c));
    load();
    listeners.add(load);
    return () => {
      alive = false;
      listeners.delete(load);
    };
  }, [hostId]);

  const hasConfiguredFields =
    !!cfg && (cfg.template.trim().length > 0 || cfg.items.length > 0 || cfg.command.trim().length > 0);
  const used =
    !cfg || compact
      ? []
      : cfg.template.trim()
        ? TEMPLATE_VARS.filter((k) => cfg.template.includes(`{${k}}`))
        : cfg.items;
  const wantGit = !compact && used.some((k) => GIT_KEYS.includes(k));
  const wantQuota = !compact && used.includes('quota') && agentCapsOf(hostId, info).quota;
  const wantCmd = !compact && !!cfg && (!!cfg.command.trim() || (cfg.useClaude && !!agentCapsOf(hostId, info).nativeStatusline));
  const needPoll = wantGit || wantCmd || wantQuota;

  // Refresh every 20 s (while visible), and 1 s after the session changes (turn ends, usage changes)
  useEffect(() => {
    if (!needPoll) return;
    const t = setInterval(() => document.visibilityState === 'visible' && setTick((x) => x + 1), 20_000);
    return () => clearInterval(t);
  }, [needPoll]);
  useEffect(() => {
    if (!needPoll) return;
    const t = setTimeout(() => setTick((x) => x + 1), 1000);
    return () => clearTimeout(t);
  }, [info.updatedAt, info.status, needPoll]);

  useEffect(() => {
    if (!cfg) return;
    if (!wantGit) setGit(null);
    if (!wantCmd) {
      setCmd(null);
      setErrState(null);
    }
    if (!wantGit && !wantCmd) return;
    if (wantGit && info.worktree?.branch) {
      const wb = info.worktree.branch;
      setGit((g) => (g && g.branch !== wb ? { ...g, branch: wb } : g));
    }
    let alive = true;
    rpc<{ git?: Git; command?: { text: string; source: string }; error?: string; errorDetail?: ErrorDetail | null }>(hostId, 'session.statusLine', {
      sessionId: info.id,
      git: wantGit,
    })
      .then((r) => {
        if (!alive) return;
        setGit(wantGit ? (r.git ?? null) : null);
        if (wantGit) {
          setSessionGitChanged(hostId, info.cwd, r.git ? r.git.changed : null);
        }
        setCmd(wantCmd ? (r.command ?? null) : null);
        setErrState(wantCmd && (r.error || r.errorDetail) ? { message: r.error ?? '', detail: r.errorDetail } : null);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
    // Refresh immediately when cwd/worktree changes in addition to throttled status updates.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, info.id, info.cwd, info.worktree?.branch, cfg, wantGit, wantCmd, tick]);

  useEffect(() => {
    if (!wantQuota) return setQuota(null);
    rpc<Quota>(hostId, 'agents.quota', {
      agent: sessionAgentId(info) ?? info.tool,
      tool: info.tool,
      accountId: info.accountId ?? undefined,
    })
      .then(setQuota)
      .catch(() => setQuota(null));
    // yi-agentd caches quotas for 60 s, so refreshing every 3rd tick here is enough
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, info.agent, info.tool, info.accountId, wantQuota, Math.floor(tick / 3)]);

  if (!cfg) return null;
  if (compact && !hasConfiguredFields) return null;
  const activeGit = wantGit ? git : null;
  const activeCmd = wantCmd ? cmd : null;
  const activeErrState = wantCmd ? errState : null;
  const v = values(info, events, activeGit, quota, activeCmd?.text ?? '', home, hello?.acpAgents, hello?.agents);
  let builtin = '';
  if (compact) {
    const fromTemplate = cfg.template.trim()
      ? Array.from(cfg.template.matchAll(/\{(\w+)\}/g), (m) => m[1]).filter(
          (k, idx, arr) => COMPACT_LOCAL_KEYS.has(k) && arr.indexOf(k) === idx,
        )
      : [];
    const fromItems = cfg.items.filter((id) => COMPACT_LOCAL_KEYS.has(id));
    const compactItems =
      fromTemplate.length > 0 ? fromTemplate : fromItems.length > 0 ? fromItems : COMPACT_DEFAULT_ITEMS;
    builtin = compactItems
      .map((id) => itemText(id, v, null))
      .filter(Boolean)
      .join('  ·  ');
    if (!builtin.trim()) builtin = v.model || v.tool;
  } else if (cfg.template.trim()) {
    builtin = cfg.template.replace(/\{(\w+)\}/g, (_, k: string) => v[k] ?? `{${k}}`);
  } else {
    const activeItems = slotMode && pinnedFlags ? filterDedupedStatusLineItems(cfg, pinnedFlags) : cfg.items;
    builtin = activeItems
      .map((id) => itemText(id, v, activeGit))
      .filter(Boolean)
      .join('  ·  ');
  }
  // If the template references {command}, don't show the command output separately
  const err = activeErrState ? trErr(activeErrState.message, activeErrState.detail) : '';
  const showCmd = !compact && wantCmd && !!activeCmd?.text && !cfg.template.includes('{command}');
  const showErr = !compact && wantCmd && !!err && !showCmd;
  if (!builtin.trim() && !showCmd && !showErr) {
    if (!slotMode && (reserveSpace || compact) && hasConfiguredFields) {
      return <div className="status-line status-line-empty" aria-hidden="true" />;
    }
    return null;
  }
  const titleParts: string[] = [];
  if (builtin.trim()) titleParts.push(!compact && cfg.template.includes('{command}') ? stripAnsi(builtin).trim() : builtin.trim());
  if (showCmd) titleParts.push(stripAnsi(activeCmd!.text).trim());
  if (showErr) titleParts.push(err.trim());
  const fullTitle = titleParts.filter(Boolean).join('  ·  ');
  const title =
    !compact && wantCmd && activeCmd?.source === 'claude'
      ? fullTitle
        ? `${fullTitle}\n${t('rightSideFromStatuslineCommand')}`
        : t('rightSideFromStatuslineCommand')
      : fullTitle || undefined;
  return (
    <div
      className={`status-line${slotMode ? ' status-line-slot' : ''}${onClick ? ' status-line-clickable' : ''}`}
      title={title}
      role={onClick ? 'button' : undefined}
      tabIndex={onClick ? 0 : undefined}
      onClick={onClick}
      onKeyDown={
        onClick
          ? (e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                onClick();
              }
            }
          : undefined
      }
    >
      {builtin.trim() && (
        <span className="sl-builtin">
          {!compact && cfg.template.includes('{command}') ? <Ansi text={builtin} /> : builtin}
        </span>
      )}
      {showCmd && <Ansi text={activeCmd!.text} />}
      {showErr && <span className="sl-err">{err}</span>}
    </div>
  );
}
