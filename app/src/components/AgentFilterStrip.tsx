// Single-line overflow filter strip (HistoryView / ContinueCliModal) and bounded badge stack.
// Strictly zero concrete built-in AI agent names (OCP guarded).
import { useMemo, useRef } from 'react';
import { partitionOverflowAgents, type AgentCatalogItem } from '../agentCatalog';
import { getT, useLang } from '../i18n';
import { defaultCapabilitiesFor, type AgentId } from '../types';
import { openAgentPicker, type AgentPickerSection } from './AgentPicker';
import { Icon, ToolBadge } from './Icon';

const t = getT('agentPicker');

export interface AgentFilterItem {
  id: AgentId;
  label: string;
  color?: string;
  count: number;
  pending?: boolean;
}

export function AgentFilterStrip({
  items,
  activeId,
  onSelect,
  allLabel,
  allCount,
  maxVisible,
  freezeOrder = false,
  keepZeroCountInOverflow = true,
  compact = false,
}: {
  items: readonly AgentFilterItem[];
  activeId: AgentId | '';
  onSelect: (id: AgentId | '') => void;
  allLabel: string;
  allCount: number | null;
  maxVisible: number;
  freezeOrder?: boolean;
  keepZeroCountInOverflow?: boolean;
  compact?: boolean;
}) {
  useLang();
  const moreBtnRef = useRef<HTMLButtonElement>(null);

  const { visible, overflow } = useMemo(
    () =>
      partitionOverflowAgents(items, {
        maxVisible,
        activeId,
        keepZeroCountInOverflow,
        freezeOrder,
      }),
    [items, maxVisible, activeId, keepZeroCountInOverflow, freezeOrder],
  );

  const overflowHasPending = overflow.some((x) => x.pending);

  const toCatalogItem = (f: AgentFilterItem): AgentCatalogItem => ({
    id: f.id,
    displayName: f.label,
    color: f.color || 'var(--c-acp)',
    custom: f.id.startsWith('acp:'),
    enabled: true,
    available: true,
    accountCount: 0,
    capabilities: defaultCapabilitiesFor(f.id),
    category: 'ai',
  });

  const openOverflow = () => {
    const byId = new Map(overflow.map((x) => [x.id, x]));
    const ready = overflow.filter((x) => !x.pending || x.count > 0);
    const scanning = overflow.filter((x) => x.pending && x.count === 0);
    const sections: AgentPickerSection[] = [];
    if (ready.length > 0) {
      sections.push({
        key: 'ready',
        title: t('groupAi'),
        items: ready.map(toCatalogItem),
      });
    }
    if (scanning.length > 0) {
      sections.push({
        key: 'scanning',
        title: t('scanningGroup'),
        items: scanning.map(toCatalogItem),
      });
    }
    const allOverflowItems = overflow.map(toCatalogItem);
    openAgentPicker({
      items: allOverflowItems,
      value: activeId,
      customSections: sections.length > 1 ? sections : undefined,
      forceSearch: overflow.length > 4,
      align: 'right',
      anchorEl: moreBtnRef.current,
      returnFocusEl: moreBtnRef.current,
      searchPlaceholder: t('searchFilterPlaceholder', { count: overflow.length }),
      renderBadge: (item) => {
        const meta = byId.get(item.id);
        if (!meta) return null;
        if (meta.pending && meta.count === 0) return <span className="spinner mini" />;
        return <span className="ap-badge muted">{meta.count}</span>;
      },
      onSelect: (id) => onSelect(id),
    });
  };

  return (
    <div className={`afs-strip${compact ? ' compact' : ''}`}>
      <button
        type="button"
        className={`afs-pill${activeId === '' ? ' active' : ''}`}
        onClick={() => onSelect('')}
      >
        <span>{allLabel}</span>
        {allCount !== null && <span className="cnt">{allCount}</span>}
      </button>
      {visible.map((item) => (
        <button
          key={item.id}
          type="button"
          className={`afs-pill${activeId === item.id ? ' active' : ''}`}
          title={item.label}
          onClick={() => onSelect(item.id)}
        >
          <ToolBadge
            tool={item.id.startsWith('acp:') ? 'acp' : item.id}
            size={compact ? 14 : 15}
            label={item.label}
            color={item.color}
          />
          <span className="afs-pill-lbl">{item.label}</span>
          <span className="cnt">{item.pending ? '…' : item.count}</span>
        </button>
      ))}
      {overflow.length > 0 && (
        <button
          ref={moreBtnRef}
          type="button"
          className="afs-pill afs-more-btn"
          aria-haspopup="dialog"
          onClick={openOverflow}
        >
          {overflowHasPending && <span className="spinner mini" />}
          <span>{t('moreCount', { count: overflow.length })}</span>
          <Icon name="down" size={10} />
        </button>
      )}
    </div>
  );
}

export function AgentBadgeStack({
  items,
  max = 4,
  size = 16,
  className = '',
}: {
  items: readonly { id: AgentId; label: string; color?: string }[];
  max?: number;
  size?: number;
  className?: string;
}) {
  const shown = items.slice(0, max);
  const rest = items.length - shown.length;
  const fullTitle = items.map((x) => x.label).join(', ');
  return (
    <span className={`abs-stack${className ? ` ${className}` : ''}`}>
      {shown.map((item) => (
        <ToolBadge
          key={item.id}
          tool={item.id.startsWith('acp:') ? 'acp' : item.id}
          size={size}
          label={item.label}
          color={item.color}
        />
      ))}
      {rest > 0 && (
        <span className="abs-overflow" title={fullTitle}>
          +{rest}
        </span>
      )}
    </span>
  );
}
