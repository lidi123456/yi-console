// Scalable grouped multi-select for MCP server scopes & compact list summary pills.
// Strictly zero concrete built-in AI agent names (OCP guarded).
import { useMemo, useState } from 'react';
import {
  resolveHostAgentCatalog,
  scoreAgentMatch,
  type AgentCatalogItem,
  type DraftAcpAgentInput,
} from '../agentCatalog';
import { fuzzyScore } from '../fuzzy';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import type { AgentInfo, ToolInfo } from '../types';
import { Icon, ToolBadge } from './Icon';
import { StatusPill } from './settings/primitives';

const t = getT('agentPicker');

export interface AgentMultiSelectProps {
  agents?: readonly AgentInfo[];
  tools?: readonly ToolInfo[];
  acpAgents?: readonly DraftAcpAgentInput[];
  supportsPerAcp?: boolean;
  selectedScopes: readonly string[];
  onChange: (nextScopes: string[]) => void;
  allAcpLabel: string;
  scopeLabel: (scope: string) => string;
}

export function AgentMultiSelect({
  agents,
  tools,
  acpAgents,
  supportsPerAcp = true,
  selectedScopes,
  onChange,
  allAcpLabel,
  scopeLabel,
}: AgentMultiSelectProps) {
  useLang();
  const [query, setQuery] = useState('');
  const [uninstalledOpen, setUninstalledOpen] = useState(false);

  const catalog = useMemo(
    () =>
      resolveHostAgentCatalog(
        { agents: agents as AgentInfo[] | undefined, tools: tools as ToolInfo[] | undefined },
        { offlineFallback: true, draftAcpAgents: acpAgents },
      ),
    [agents, tools, acpAgents],
  );

  const builtinMcp = useMemo(
    () => catalog.filter((item) => item.category === 'ai' && !item.custom && item.capabilities.mcp),
    [catalog],
  );
  const customAcp = useMemo(
    () => catalog.filter((item) => item.category === 'ai' && item.custom),
    [catalog],
  );

  const selectedSet = useMemo(() => new Set(selectedScopes), [selectedScopes]);
  const builtinIdSet = useMemo(() => new Set(builtinMcp.map((x) => x.id)), [builtinMcp]);
  const visibleCustomIdSet = useMemo(
    () => (supportsPerAcp ? new Set(customAcp.map((x) => x.id)) : new Set<string>()),
    [supportsPerAcp, customAcp],
  );

  // Selected unknown or legacy scopes (including historical acp:<slug> when supportsPerAcp === false) float into Group 1.
  const unknownSelectedScopes = useMemo(
    () =>
      selectedScopes.filter(
        (s) => s !== 'acp' && !builtinIdSet.has(s) && !visibleCustomIdSet.has(s),
      ),
    [selectedScopes, builtinIdSet, visibleCustomIdSet],
  );

  const q = query.trim();
  const searching = q.length > 0;

  const primaryBuiltins = useMemo(() => {
    if (searching) {
      return builtinMcp
        .map((item, idx) => ({ item, idx, score: scoreAgentMatch(item, q) }))
        .filter((x) => x.score >= 0)
        .sort((a, b) => (b.score !== a.score ? b.score - a.score : a.idx - b.idx))
        .map((x) => x.item);
    }
    return builtinMcp.filter((item) => item.available || selectedSet.has(item.id));
  }, [builtinMcp, searching, q, selectedSet]);

  const uninstalledBuiltins = useMemo(
    () => (searching ? [] : builtinMcp.filter((item) => !item.available && !selectedSet.has(item.id))),
    [builtinMcp, searching, selectedSet],
  );

  const filteredUnknowns = useMemo(() => {
    if (!searching) return unknownSelectedScopes;
    return unknownSelectedScopes.filter(
      (s) => fuzzyScore(scopeLabel(s), q) >= 0 || fuzzyScore(s, q) >= 0,
    );
  }, [unknownSelectedScopes, searching, q, scopeLabel]);

  const showAllAcpChip = !searching || fuzzyScore(allAcpLabel, q) >= 0 || fuzzyScore('acp', q) >= 0;

  const visibleCustomItems = useMemo(() => {
    if (!supportsPerAcp) return [] as AgentCatalogItem[];
    if (!searching) return customAcp;
    return customAcp
      .map((item, idx) => ({ item, idx, score: scoreAgentMatch(item, q) }))
      .filter((x) => x.score >= 0)
      .sort((a, b) => (b.score !== a.score ? b.score - a.score : a.idx - b.idx))
      .map((x) => x.item);
  }, [supportsPerAcp, customAcp, searching, q]);

  const toggleScope = (scope: string) => {
    const isOn = selectedSet.has(scope);
    if (isOn) {
      onChange(selectedScopes.filter((s) => s !== scope));
      return;
    }
    if (scope === 'acp') {
      // Mutual exclusion: selecting wildcard 'acp' drops concrete 'acp:<slug>' scopes while keeping built-ins.
      onChange([...selectedScopes.filter((s) => !s.startsWith('acp:')), 'acp']);
      return;
    }
    if (scope.startsWith('acp:')) {
      // Mutual exclusion: selecting a concrete 'acp:<slug>' removes wildcard 'acp'.
      onChange([...selectedScopes.filter((s) => s !== 'acp'), scope]);
      return;
    }
    onChange([...selectedScopes, scope]);
  };

  const selectInstalled = () => {
    const next: string[] = [];
    for (const item of builtinMcp) {
      if (item.available && item.capabilities.mcp) next.push(item.id);
    }
    if (supportsPerAcp) {
      for (const item of customAcp) {
        if (item.enabled && item.available && item.capabilities.mcp) next.push(item.id);
      }
    }
    onChange(next);
  };

  const renderBuiltInChip = (item: AgentCatalogItem) => {
    const on = selectedSet.has(item.id);
    return (
      <button
        key={item.id}
        type="button"
        aria-pressed={on}
        data-scope={item.id}
        className={`ui-chip${on ? ' active' : ''}${!item.available ? ' ams-chip-muted' : ''}`}
        onClick={() => toggleScope(item.id)}
      >
        {on && <Icon name="check" size={11} />}
        <ToolBadge tool={item.id} size={14} label={item.displayName} color={item.color} />
        <span>{item.displayName}</span>
        {!item.available && <span className="ams-chip-tag">({t('notInstalledBadge')})</span>}
      </button>
    );
  };

  const hasGroup1 = primaryBuiltins.length > 0 || filteredUnknowns.length > 0;
  const hasGroup2 = showAllAcpChip || visibleCustomItems.length > 0;

  return (
    <div className="ams-wrap">
      <div className="ams-bar">
        <div className="ams-search">
          <Icon name="search" size={13} />
          <input
            type="text"
            value={query}
            placeholder={t('searchMcpPlaceholder')}
            aria-label={t('searchMcpPlaceholder')}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key !== 'Escape') return;
              if (isImeComposing(e)) {
                e.stopPropagation();
                return;
              }
              if (query.length > 0) {
                e.preventDefault();
                e.stopPropagation();
                setQuery('');
              }
            }}
          />
          {query && (
            <button
              type="button"
              className="ap-search-clear"
              aria-label={t('clearSearch')}
              onClick={() => setQuery('')}
            >
              <Icon name="x" size={11} />
            </button>
          )}
        </div>
        <div className="ams-bar-acts">
          <span className="ams-count">{t('selectedCount', { count: selectedScopes.length })}</span>
          <button
            type="button"
            className="ams-act-btn primary-soft"
            data-ams-select-installed=""
            onClick={selectInstalled}
          >
            {t('selectInstalled')}
          </button>
          <button
            type="button"
            className="ams-act-btn"
            disabled={selectedScopes.length === 0}
            onClick={() => onChange([])}
          >
            {t('clearAll')}
          </button>
        </div>
      </div>

      <div className="ams-scroll">
        {hasGroup1 && (
          <div className="ams-group">
            <div className="ams-group-hd">
              <span>{t('installedAndSelected')}</span>
              <span>{primaryBuiltins.length + filteredUnknowns.length}</span>
            </div>
            <div className="mcp-tool-scopes">
              {primaryBuiltins.map(renderBuiltInChip)}
              {filteredUnknowns.map((scope) => {
                const on = selectedSet.has(scope);
                const label = scopeLabel(scope);
                const isCustomScope = scope.startsWith('acp:');
                return (
                  <button
                    key={scope}
                    type="button"
                    aria-pressed={on}
                    data-scope={scope}
                    className={`ui-chip ams-chip-muted${on ? ' active' : ''}`}
                    onClick={() => toggleScope(scope)}
                  >
                    {on && <Icon name="check" size={11} />}
                    <ToolBadge tool={isCustomScope ? 'acp' : scope} size={14} label={label} />
                    <span>{label}</span>
                  </button>
                );
              })}
            </div>
          </div>
        )}

        {hasGroup2 && (
          <div className="ams-group" data-ams-custom-group="">
            <div className="ams-group-hd">
              <span>{t('customAcpGroup')}</span>
              {supportsPerAcp && visibleCustomItems.length > 0 && (
                <span className="ams-group-hint">{t('allAcpMutexHint')}</span>
              )}
            </div>
            <div className="mcp-tool-scopes">
              {showAllAcpChip && (
                <button
                  key="acp"
                  type="button"
                  aria-pressed={selectedSet.has('acp')}
                  data-scope="acp"
                  className={`ui-chip${selectedSet.has('acp') ? ' active' : ''}`}
                  onClick={() => toggleScope('acp')}
                >
                  {selectedSet.has('acp') && <Icon name="check" size={11} />}
                  <ToolBadge tool="acp" size={14} label={allAcpLabel} />
                  <span>{allAcpLabel}</span>
                </button>
              )}
              {visibleCustomItems.map((item) => {
                const on = selectedSet.has(item.id);
                const muted = !item.enabled || (!item.capabilities.mcp && !on);
                return (
                  <button
                    key={item.id}
                    type="button"
                    aria-pressed={on}
                    data-scope={item.id}
                    className={`ui-chip${on ? ' active' : ''}${muted ? ' ams-chip-muted' : ''}`}
                    onClick={() => toggleScope(item.id)}
                  >
                    {on && <Icon name="check" size={11} />}
                    <ToolBadge tool="acp" size={14} label={item.displayName} color={item.color} />
                    <span>{item.displayName}</span>
                    {!item.enabled && <span className="ams-chip-tag">({t('disabledBadge')})</span>}
                    {item.enabled && item.isDraftOnly && (
                      <span className="ams-chip-tag">({t('unsavedBadge')})</span>
                    )}
                    {item.enabled && !item.isDraftOnly && !item.capabilities.mcp && !on && (
                      <span className="ams-chip-tag">({t('mcpOffBadge')})</span>
                    )}
                  </button>
                );
              })}
            </div>
          </div>
        )}

        {!searching && uninstalledBuiltins.length > 0 && (
          <div className="ams-group">
            <button
              type="button"
              className="ams-uninst-toggle"
              aria-expanded={uninstalledOpen}
              data-ams-uninstalled-toggle=""
              onClick={() => setUninstalledOpen((v) => !v)}
            >
              <span>{t('uninstalledGroup', { count: uninstalledBuiltins.length })}</span>
              <Icon name={uninstalledOpen ? 'up' : 'down'} size={12} />
            </button>
            {uninstalledOpen && (
              <div className="mcp-tool-scopes">
                {uninstalledBuiltins.map(renderBuiltInChip)}
              </div>
            )}
          </div>
        )}

        {searching && !hasGroup1 && !hasGroup2 && (
          <div className="ap-empty">
            <span>{t('noMatch')}</span>
            <button type="button" className="link-btn small" onClick={() => setQuery('')}>
              {t('clearSearch')}
            </button>
          </div>
        )}
      </div>
    </div>
  );
}

export function AgentScopeSummary({
  scopes,
  max = 3,
  allLabel,
  resolveLabel,
}: {
  scopes: readonly string[];
  max?: number;
  allLabel: string;
  resolveLabel: (scope: string) => string;
}) {
  if (scopes.length === 0) {
    return <StatusPill>{allLabel}</StatusPill>;
  }
  const shown = scopes.slice(0, max);
  const rest = scopes.length - shown.length;
  const fullList = scopes.map(resolveLabel).join(', ');
  return (
    <span className="ams-sum">
      {shown.map((scope) => (
        <StatusPill key={scope} tone="info">
          {resolveLabel(scope)}
        </StatusPill>
      ))}
      {rest > 0 && (
        <span className="ams-sum-more" title={fullList}>
          <StatusPill tone="info">+{rest}</StatusPill>
        </span>
      )}
    </span>
  );
}
