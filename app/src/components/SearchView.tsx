import { useEffect, useMemo, useRef, useState } from 'react';
import { getT } from '../i18n';
import { isUnknownMethod } from '../rpcError';
import { HighlightText } from '../sessionContentSearch';
import { navigate, useStore } from '../store';
import { rpc } from '../transport';
import { resolveAgentDisplay, resolveSessionBadge, sessionToolLabel, type SearchHit, type SearchMessageRole } from '../types';
import { basename, timeAgo } from '../util';
import { Icon, ToolBadge } from './Icon';

const t = getT('searchView');

interface Group {
  hostId: string;
  hostName: string;
  sessionId: string;
  title: string;
  agent?: SearchHit['agent'];
  tool: SearchHit['tool'];
  acpAgentId?: string | null;
  acpAgentName?: string | null;
  cwd: string;
  hits: SearchHit[];
}

export function SearchView({ initial }: { initial?: string }) {
  const hosts = useStore((s) => s.hosts);
  const allSessions = useStore((s) => s.sessions);
  const [q, setQ] = useState(initial ?? '');
  const [role, setRole] = useState<SearchMessageRole>('all');
  const [hostFilter, setHostFilter] = useState<string>('all');
  const [groups, setGroups] = useState<Group[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [errors, setErrors] = useState<string[]>([]);
  const seq = useRef(0);
  const connected = useMemo(() => hosts.filter((h) => h.status.status === 'connected'), [hosts]);
  const connectedKey = useMemo(() => connected.map((h) => h.config.id).join('\0'), [connected]);

  useEffect(() => {
    if (hostFilter !== 'all' && !connected.some((h) => h.config.id === hostFilter)) {
      setHostFilter('all');
    }
  }, [hostFilter, connected]);

  const targetHosts = useMemo(
    () => (hostFilter === 'all' ? connected : connected.filter((h) => h.config.id === hostFilter)),
    [connected, hostFilter],
  );

  const run = async (query: string, curRole: SearchMessageRole, targets: typeof connected) => {
    const my = ++seq.current;
    if (!query.trim()) {
      setGroups(null);
      setErrors([]);
      setBusy(false);
      return;
    }
    setBusy(true);
    const errs: string[] = [];
    const params: { query: string; limit: number; role?: SearchMessageRole } = {
      query: query.trim(),
      limit: 100,
      ...(curRole !== 'all' ? { role: curRole } : {}),
    };
    const results = await Promise.all(
      targets.map((h) =>
        rpc<SearchHit[]>(h.config.id, 'search.messages', params)
          .then((hits) => ({
            h,
            // Client-side fallback filter for older daemons that ignore the `role` parameter
            hits: curRole === 'all' ? hits : hits.filter((hit) => hit.kind === curRole),
          }))
          .catch((e) => {
            errs.push(`${h.config.name}: ${isUnknownMethod(e) ? t('daemonIsTooOldRestart') : e?.message ?? e}`);
            return { h, hits: [] as SearchHit[] };
          }),
      ),
    );
    if (my !== seq.current) return;
    const map = new Map<string, Group>();
    for (const { h, hits } of results) {
      for (const hit of hits) {
        const k = `${h.config.id}::${hit.sessionId}`;
        let g = map.get(k);
        if (!g) {
          g = {
            hostId: h.config.id,
            hostName: h.config.name,
            sessionId: hit.sessionId,
            title: hit.title,
            agent: hit.agent,
            tool: hit.tool,
            acpAgentId: hit.acpAgentId,
            acpAgentName: hit.acpAgentName,
            cwd: hit.cwd,
            hits: [],
          };
          map.set(k, g);
        }
        g.hits.push(hit);
      }
    }
    // Sessions with the most recent matches first
    setGroups([...map.values()].sort((a, b) => b.hits[0].ts - a.hits[0].ts));
    setErrors(errs);
    setBusy(false);
  };

  useEffect(() => {
    const timer = setTimeout(() => void run(q, role, targetHosts), 250);
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [q, role, hostFilter, connectedKey]);

  const placeholder =
    role === 'user'
      ? t('searchUserMessagesOnly')
      : role === 'assistant'
        ? t('searchAssistantRepliesOnly')
        : t('searchUserMessagesAndReplies');

  const total = groups?.reduce((n, g) => n + g.hits.length, 0) ?? 0;
  return (
    <div className="page">
      <div className="page-head">
        <h2>{t('searchMessages')}</h2>
      </div>
      <div className="search-box">
        <Icon name="search" size={16} />
        <input autoFocus value={q} placeholder={placeholder} onChange={(e) => setQ(e.target.value)} />
        {busy && <span className="spinner" />}
      </div>
      <div className="search-filters">
        <div className="search-role-seg" role="tablist" aria-label={t('filterRoleAria')}>
          <button
            type="button"
            role="tab"
            aria-selected={role === 'all'}
            className={role === 'all' ? 'active' : ''}
            onClick={() => setRole('all')}
          >
            {t('roleAll')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={role === 'user'}
            className={role === 'user' ? 'active' : ''}
            onClick={() => setRole('user')}
          >
            {t('roleUser')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={role === 'assistant'}
            className={role === 'assistant' ? 'active' : ''}
            onClick={() => setRole('assistant')}
          >
            {t('roleAssistant')}
          </button>
        </div>
        {connected.length > 1 && (
          <div className="search-host-chips">
            <button
              type="button"
              className={`search-host-chip ${hostFilter === 'all' ? 'active' : ''}`}
              onClick={() => setHostFilter('all')}
            >
              {t('allHosts')}
            </button>
            {connected.map((h) => (
              <button
                key={h.config.id}
                type="button"
                className={`search-host-chip ${hostFilter === h.config.id ? 'active' : ''}`}
                onClick={() => setHostFilter(h.config.id)}
              >
                {h.config.name}
              </button>
            ))}
          </div>
        )}
      </div>
      {errors.map((e) => (
        <div key={e} className="muted small">
          {e}
        </div>
      ))}
      {groups && (
        <div className="muted small search-sum">
          {total
            ? t('hitsInSessions', { total, sessions: groups.length }) + (total >= 100 ? t('upTo100PerHost') : '')
            : t('noMatches')}
        </div>
      )}
      {!groups && <div className="muted small">{t('onlyYiConsoleSessionsAre')}</div>}
      {groups?.map((g) => {
        const hostObj = hosts.find((h) => h.config.id === g.hostId);
        const sess = (allSessions[g.hostId] ?? []).find((s) => s.id === g.sessionId);
        const hostAgentsList = hostObj?.status.hello?.agents;
        const acpAgents = hostObj?.status.hello?.acpAgents;
        const fallbackAgent = g.agent ?? (g.acpAgentId ? `acp:${g.acpAgentId}` : g.tool);
        const fallbackDisplay = sess ? null : resolveAgentDisplay(fallbackAgent, hostAgentsList, acpAgents);
        const fallbackLabel = fallbackDisplay
          ? (g.acpAgentName && fallbackDisplay.label === g.acpAgentId ? g.acpAgentName : fallbackDisplay.label)
          : '';
        const badge = sess
          ? resolveSessionBadge(sess, hostAgentsList, acpAgents)
          : {
              tool: fallbackAgent.startsWith('acp:') ? 'acp' : fallbackAgent,
              label: fallbackLabel,
              color: fallbackDisplay!.color,
            };
        const toolLabel = sess
          ? sessionToolLabel(sess, acpAgents, hostAgentsList)
          : fallbackLabel;
        return (
        <div key={g.hostId + g.sessionId} className="card search-group">
          <button className="search-session" onClick={() => navigate({ kind: 'session', hostId: g.hostId, sessionId: g.sessionId })}>
            <ToolBadge tool={badge.tool} size={18} label={badge.label} color={badge.color} />
            <span className="truncate">{g.title || t('newSession')}</span>
            <span className="muted small truncate">
              {toolLabel} · {hostObj?.config.name ?? g.hostName} · {basename(g.cwd)}
            </span>
          </button>
          {g.hits.slice(0, 5).map((h) => (
            <button
              key={h.seq}
              className="search-hit"
              onClick={() => navigate({ kind: 'session', hostId: g.hostId, sessionId: g.sessionId, seq: h.seq })}
            >
              <span className={`pill ${h.kind === 'user' ? '' : 'pill-ok'}`}>{h.kind === 'user' ? t('me') : 'AI'}</span>
              <span className="search-snippet">
                <HighlightText text={h.snippet} query={q} />
              </span>
              <span className="muted small">{timeAgo(h.ts)}</span>
            </button>
          ))}
          {g.hits.length > 5 && <div className="muted small pad-x">{t('more', { v: g.hits.length - 5 })}</div>}
        </div>
        );
      })}
    </div>
  );
}
