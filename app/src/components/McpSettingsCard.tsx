import { useState } from 'react';
import { useBack } from '../back';
import { getT } from '../i18n';
import { TOOL_LABEL, type AgentInfo, type McpServerConfig, type ToolKind } from '../types';
import { Icon } from './Icon';
import { askConfirm } from './Overlay';
import { Segmented, Switch } from './settings/primitives';

const t = getT('mcpSettings');
const BUILTIN_MCP_TOOLS: ToolKind[] = [
  'claude',
  'codex',
  'cursor',
  'kiro',
  'qoder',
  'codebuddy',
  'antigravity',
  'opencode',
  'pi',
];
const BUILTIN_MCP_TOOL_SET = new Set<string>(BUILTIN_MCP_TOOLS);

export interface McpAcpAgentRef {
  id: string;
  name: string;
}

export const blankMcpServer = (): McpServerConfig => ({
  name: '',
  enabled: true,
  transport: 'stdio',
  command: '',
  args: [],
  env: {},
  url: '',
  headers: {},
  agents: [],
  tools: [],
});

/**
 * Effective scope IDs for display/editing: exact agent IDs (`"claude"`, `"acp:foo"`, ...)
 * plus `"acp"` only when the explicit all-custom-ACP wildcard is present in `tools`.
 */
export function effectiveMcpScopes(server: McpServerConfig): string[] {
  const out: string[] = [];
  const push = (id: string) => {
    if (id && !out.includes(id)) out.push(id);
  };
  const agents = server.agents ?? [];
  if (agents.length > 0) {
    for (const a of agents) push(a);
    if (server.tools.includes('acp')) push('acp');
    return out;
  }
  for (const tk of server.tools) push(tk);
  return out;
}

/**
 * Build synchronized `(agents, tools)` fields from exact scope IDs without widening
 * specific custom ACP IDs (`"acp:<slug>"`) into the legacy all-ACP wildcard `"acp"`.
 */
export function buildMcpSelectionFields(
  all: boolean,
  selected: string[],
): { agents: string[]; tools: ToolKind[] } {
  if (all || selected.length === 0) {
    return { agents: [], tools: [] };
  }
  const uniq = Array.from(new Set(selected.filter(Boolean)));
  const agents = uniq.filter((s) => s !== 'acp');
  const tools: ToolKind[] = [];
  for (const s of uniq) {
    if (s === 'acp' || BUILTIN_MCP_TOOL_SET.has(s)) {
      tools.push(s as ToolKind);
    }
  }
  return { agents, tools };
}

/** Human-readable display label for an MCP scope ID (`"claude"`, `"acp"`, `"acp:<slug>"`, etc.). */
export function mcpScopeLabel(
  scope: string,
  acpAgents?: readonly McpAcpAgentRef[],
  agents?: readonly AgentInfo[],
): string {
  if (scope === 'acp') return t('allAcp');
  const live = agents?.find((a) => a.id === scope);
  if (live?.displayName) return live.displayName;
  if (scope.startsWith('acp:')) {
    const slug = scope.slice(4);
    return acpAgents?.find((a) => a.id === slug)?.name || slug;
  }
  return TOOL_LABEL[scope as ToolKind] ?? scope;
}

export function McpSettingsCard({
  servers,
  agents,
  acpAgents,
  supportsPerAcp = true,
  onChange,
}: {
  servers: McpServerConfig[];
  agents?: readonly AgentInfo[];
  acpAgents?: readonly McpAcpAgentRef[];
  supportsPerAcp?: boolean;
  onChange: (servers: McpServerConfig[]) => void;
}) {
  const [editing, setEditing] = useState<number | null>(null);
  return (
    <div className="card">
      <div className="row">
        <div className="card-title" style={{ flex: 1 }}>
          {t('title')}
        </div>
        <button className="btn small" onClick={() => setEditing(-1)}>
          {t('add')}
        </button>
      </div>
      <p className="muted small">{t('description')}</p>
      {!servers.length && <p className="muted small">{t('empty')}</p>}
      {servers.map((server, index) => (
        <div className="row mcp-server-row" key={server.name || index}>
          <label className="check">
            <input
              type="checkbox"
              checked={server.enabled}
              onChange={(e) => onChange(servers.map((s, i) => (i === index ? { ...s, enabled: e.target.checked } : s)))}
            />
            {server.name}
          </label>
          <span className="muted small" style={{ flex: 1 }}>
            {server.transport === 'http' ? t('http') : t('stdio')}
          </span>
          <button className="btn small" onClick={() => setEditing(index)}>
            {t('edit')}
          </button>
          <button
            className="btn small"
            onClick={async () => {
              if (await askConfirm({ title: t('remove'), message: t('removeQuestion', { name: server.name }) }))
                onChange(servers.filter((_, i) => i !== index));
            }}
          >
            {t('remove')}
          </button>
        </div>
      ))}
      {editing !== null && (
        <McpEditorModal
          initial={editing < 0 ? blankMcpServer() : servers[editing]}
          agents={agents}
          acpAgents={acpAgents}
          supportsPerAcp={supportsPerAcp}
          close={() => setEditing(null)}
          save={(server) => {
            if (servers.some((s, i) => i !== editing && s.name === server.name)) throw new Error(t('duplicate'));
            onChange(editing < 0 ? [...servers, server] : servers.map((s, i) => (i === editing ? server : s)));
            setEditing(null);
          }}
        />
      )}
    </div>
  );
}

export function McpEditorModal({
  initial,
  agents,
  acpAgents,
  supportsPerAcp = true,
  close,
  save,
}: {
  initial: McpServerConfig;
  agents?: readonly AgentInfo[];
  acpAgents?: readonly McpAcpAgentRef[];
  supportsPerAcp?: boolean;
  close: () => void;
  save: (server: McpServerConfig) => void;
}) {
  const initialScopes = effectiveMcpScopes(initial);
  const [selectedScopes, setSelectedScopes] = useState<string[]>(initialScopes);
  const [draft, setDraft] = useState<McpServerConfig>(() => ({
    ...initial,
    ...buildMcpSelectionFields(initialScopes.length === 0, initialScopes),
  }));
  const [args, setArgs] = useState(JSON.stringify(initial.args, null, 2));
  const [env, setEnv] = useState(JSON.stringify(initial.env, null, 2));
  const [headers, setHeaders] = useState(JSON.stringify(initial.headers, null, 2));
  const [all, setAll] = useState(initialScopes.length === 0);
  const [error, setError] = useState('');
  useBack(true, close);

  const builtinOptions: string[] =
    agents && agents.some((a) => !a.custom)
      ? agents.filter((a) => !a.custom && a.capabilities.mcp).map((a) => a.id)
      : [...BUILTIN_MCP_TOOLS];
  const scopeOptions: string[] = [...builtinOptions, 'acp'];
  if (supportsPerAcp && acpAgents) {
    for (const a of acpAgents) {
      const id = `acp:${a.id}`;
      if (!scopeOptions.includes(id)) scopeOptions.push(id);
    }
  }
  for (const s of selectedScopes) {
    if (!scopeOptions.includes(s)) scopeOptions.push(s);
  }

  const stringMap = (text: string): Record<string, string> => {
    const value = JSON.parse(text);
    if (!value || Array.isArray(value) || typeof value !== 'object' || Object.values(value).some((v) => typeof v !== 'string'))
      throw new Error(t('stringMap'));
    return value;
  };
  const apply = () => {
    try {
      const reserved = new Set(['yi_computer_use', 'yi_browser', 'yi_memory', 'yi_session', 'yi_review', 'yi_console']);
      if (!/^[a-zA-Z0-9_-]{1,64}$/.test(draft.name) || reserved.has(draft.name)) throw new Error(t('invalidName'));
      if (draft.transport === 'stdio' && !draft.command.trim()) throw new Error(t('commandRequired'));
      if (draft.transport === 'http' && !/^https?:\/\//.test(draft.url)) throw new Error(t('urlRequired'));
      if (!all && !selectedScopes.length) throw new Error(t('chooseTool'));
      const parsedArgs: unknown = JSON.parse(args);
      if (!Array.isArray(parsedArgs) || parsedArgs.some((value) => typeof value !== 'string')) throw new Error(t('stringArray'));
      save({
        ...draft,
        ...buildMcpSelectionFields(all, selectedScopes),
        args: parsedArgs as string[],
        env: stringMap(env),
        headers: stringMap(headers),
      });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };
  return (
    <div className="modal-bg" onMouseDown={close}>
      <section
        tabIndex={-1}
        className="modal ui-modal mcp-editor"
        role="dialog"
        aria-modal="true"
        aria-label={t('editor')}
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === 'Escape') close();
          if (e.key === 'Tab') {
            const fields = Array.from(
              e.currentTarget.querySelectorAll<HTMLElement>(
                'button:not(:disabled), input:not(:disabled), textarea:not(:disabled), select:not(:disabled)',
              ),
            );
            if (e.shiftKey && document.activeElement === fields[0]) {
              e.preventDefault();
              fields[fields.length - 1]?.focus();
            } else if (!e.shiftKey && document.activeElement === fields[fields.length - 1]) {
              e.preventDefault();
              fields[0]?.focus();
            }
          }
        }}
      >
        <div className="ui-modal-hd">
          <h3>{t('editor')}</h3>
          <button type="button" className="icon-btn" aria-label={t('close')} onClick={close}>
            <Icon name="x" size={15} />
          </button>
        </div>
        <div className="ui-modal-body form">
          <div className="mcp-grid-2">
            <label>
              {t('name')}
              <input className="mono" autoFocus value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
            </label>
            <div className="field">
              <span>{t('transport')}</span>
              <Segmented<'stdio' | 'http'>
                fullWidth
                value={draft.transport}
                options={[
                  ['stdio', t('stdio')],
                  ['http', t('http')],
                ]}
                onChange={(transport) => setDraft({ ...draft, transport })}
              />
            </div>
          </div>
          {draft.transport === 'stdio' ? (
            <>
              <label>
                {t('command')}
                <input className="mono" value={draft.command} onChange={(e) => setDraft({ ...draft, command: e.target.value })} />
              </label>
              <div className="mcp-grid-2">
                <label>
                  {t('args')}
                  <textarea className="mono" rows={3} value={args} onChange={(e) => setArgs(e.target.value)} />
                </label>
                <label>
                  {t('env')}
                  <textarea className="mono" rows={3} value={env} onChange={(e) => setEnv(e.target.value)} />
                </label>
              </div>
            </>
          ) : (
            <>
              <label>
                {t('url')}
                <input className="mono" value={draft.url} onChange={(e) => setDraft({ ...draft, url: e.target.value })} />
              </label>
              <label>
                {t('headers')}
                <textarea className="mono" rows={3} value={headers} onChange={(e) => setHeaders(e.target.value)} />
              </label>
            </>
          )}
          <p className="small muted" style={{ margin: 0 }}>
            {t('secrets')}
          </p>
          <div className="mcp-scope-box">
            <div className="row" style={{ justifyContent: 'space-between' }}>
              <span className="field-lbl">{t('allTools')}</span>
              <Switch checked={all} onChange={setAll} />
            </div>
            {!all && (
              <div className="mcp-tool-scopes">
                {scopeOptions.map((scope) => {
                  const on = selectedScopes.includes(scope);
                  return (
                    <button
                      key={scope}
                      type="button"
                      aria-pressed={on}
                      className={`ui-chip ${on ? 'active' : ''}`}
                      onClick={() => {
                        const nextScopes = on ? selectedScopes.filter((v) => v !== scope) : [...selectedScopes, scope];
                        setSelectedScopes(nextScopes);
                        setDraft({
                          ...draft,
                          ...buildMcpSelectionFields(false, nextScopes),
                        });
                      }}
                    >
                      {on && <Icon name="check" size={11} />}
                      <span>{mcpScopeLabel(scope, acpAgents, agents)}</span>
                    </button>
                  );
                })}
              </div>
            )}
          </div>
          {error && (
            <p className="error-text small" role="alert" style={{ margin: 0 }}>
              {error}
            </p>
          )}
        </div>
        <div className="ui-modal-ft">
          <button type="button" className="btn" onClick={close}>
            {t('cancel')}
          </button>
          <button type="button" className="btn primary" onClick={apply}>
            {t('apply')}
          </button>
        </div>
      </section>
    </div>
  );
}
