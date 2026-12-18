// Scalable management rail shared by HostToolsSection (264px) and AccountManagerModal (232px).
// Desktop: sticky search + optional filter pills + primary/extra/collapsible-uninstalled list + sticky footer.
// Mobile (<= 760px): compact 44px single-line top bar opening a searchable Bottom Sheet.
// Strictly zero concrete built-in AI agent names (OCP guarded).
import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import {
  partitionManagementCatalog,
  scoreAgentMatch,
  type AgentCatalogItem,
} from '../agentCatalog';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import type { AgentId } from '../types';
import {
  openAgentPicker,
  useNarrowViewport,
  type AgentPickerFooterAction,
  type AgentPickerSection,
} from './AgentPicker';
import { Icon, ToolBadge } from './Icon';

const t = getT('agentPicker');

export interface AgentRailFilterTab {
  key: string;
  label: string;
}

export interface AgentRailExtraSection {
  key: string;
  title?: string;
  headerAction?: ReactNode;
  items: readonly AgentCatalogItem[];
  emptyNode?: ReactNode;
  separatorBefore?: boolean;
  /** Render inside mobile Bottom Sheet as its own section when non-empty. */
  sheetTitle?: string;
}

export interface AgentRailListProps {
  className: string;
  ariaLabel: string;
  role?: 'tablist' | 'navigation';
  /** Built-in AI items partitioned into primary vs collapsible uninstalled. */
  items: readonly AgentCatalogItem[];
  selectedId: AgentId;
  onSelect: (id: AgentId) => void;
  isPromoted?: (item: AgentCatalogItem) => boolean;
  sortPrimary?: (a: AgentCatalogItem, b: AgentCatalogItem) => number;
  renderItem: (item: AgentCatalogItem, ctx: { selected: boolean; section: 'primary' | 'uninstalled' | 'extra' }) => ReactNode;
  /** Optional header rendered above search (e.g. title + host switcher in AccountManagerModal). */
  header?: ReactNode;
  searchPlaceholder?: string;
  filters?: readonly AgentRailFilterTab[];
  activeFilter?: string;
  onFilterChange?: (key: string) => void;
  /** When true (e.g. a filter pill like Installed/Updates is active), hide the uninstalled collapse disclosure. */
  hideUninstalledWhenFiltered?: boolean;
  primarySectionTitle?: string;
  extraSections?: readonly AgentRailExtraSection[];
  footer?: ReactNode;
  /** Force-expand uninstalled disclosure when an explicit initialTarget resides in it. */
  revealTargetId?: AgentId | null;
  /** Mobile 44px single-line bar slots */
  mobileLeading?: ReactNode;
  mobileTrailing?: ReactNode;
  mobileSelectedItem?: AgentCatalogItem;
  mobileSelectedLabel?: string;
  mobileSelectedBadge?: ReactNode;
  mobileSheetTitle?: string;
  mobileSheetFooterActions?: readonly AgentPickerFooterAction[];
  renderSheetBadge?: (item: AgentCatalogItem) => ReactNode;
  renderSheetSub?: (item: AgentCatalogItem) => ReactNode;
}

export function AgentRailList({
  className,
  ariaLabel,
  role,
  items,
  selectedId,
  onSelect,
  isPromoted,
  sortPrimary,
  renderItem,
  header,
  searchPlaceholder,
  filters,
  activeFilter,
  onFilterChange,
  hideUninstalledWhenFiltered = false,
  primarySectionTitle,
  extraSections,
  footer,
  revealTargetId,
  mobileLeading,
  mobileTrailing,
  mobileSelectedItem,
  mobileSelectedLabel,
  mobileSelectedBadge,
  mobileSheetTitle,
  mobileSheetFooterActions,
  renderSheetBadge,
  renderSheetSub,
}: AgentRailListProps) {
  useLang();
  const [query, setQuery] = useState('');
  const [uninstalledOpen, setUninstalledOpen] = useState(false);
  const mobile = useNarrowViewport(760);
  const railScrollRef = useRef<HTMLDivElement>(null);
  const mobileTriggerRef = useRef<HTMLButtonElement>(null);
  const revealedTargetRef = useRef<AgentId | null>(null);

  const part = useMemo(
    () =>
      partitionManagementCatalog(items, {
        query,
        isPromoted,
        sortPrimary,
      }),
    [items, query, isPromoted, sortPrimary],
  );

  // Auto-expand uninstalled disclosure and scroll selected item into view once per explicit target.
  useEffect(() => {
    const target = revealTargetId;
    if (!target) {
      revealedTargetRef.current = null;
      return;
    }
    if (revealedTargetRef.current === target) return;
    const inUninstalled = part.uninstalled.some((x) => x.id === target);
    if (inUninstalled) {
      revealedTargetRef.current = target;
      setUninstalledOpen(true);
      requestAnimationFrame(() => {
        const node = railScrollRef.current?.querySelector<HTMLElement>(`[data-rail-id="${CSS.escape(target)}"]`);
        node?.scrollIntoView({ block: 'nearest' });
      });
    }
  }, [revealTargetId, part.uninstalled]);

  // Filter extra sections during search so custom ACP / shell entries are searchable too.
  const filteredExtras = useMemo(() => {
    const q = query.trim();
    if (!extraSections?.length) return [];
    if (!q) return extraSections;
    return extraSections
      .map((sec) => ({
        ...sec,
        items: sec.items
          .map((item, idx) => ({ item, idx, score: scoreAgentMatch(item, q) }))
          .filter((x) => x.score >= 0)
          .sort((a, b) => (b.score !== a.score ? b.score - a.score : a.idx - b.idx))
          .map((x) => x.item),
      }))
      .filter((sec) => sec.items.length > 0);
  }, [extraSections, query]);

  const showUninstalled =
    !part.searching &&
    !hideUninstalledWhenFiltered &&
    part.uninstalled.length > 0;

  const hasAnyVisible =
    part.primary.length > 0 ||
    showUninstalled ||
    filteredExtras.some((sec) => sec.items.length > 0 || (!part.searching && !!sec.emptyNode));

  const openMobileSheet = () => {
    const allBuiltIn = partitionManagementCatalog(items, { isPromoted, sortPrimary });
    const sections: AgentPickerSection[] = [];
    if (allBuiltIn.primary.length > 0) {
      sections.push({
        key: 'primary',
        title: primarySectionTitle || t('groupAi'),
        items: allBuiltIn.primary,
      });
    }
    for (const sec of extraSections ?? []) {
      if (sec.items.length > 0) {
        sections.push({
          key: sec.key,
          title: sec.sheetTitle || sec.title || t('groupCustom'),
          items: sec.items,
        });
      }
    }
    if (allBuiltIn.uninstalled.length > 0) {
      sections.push({
        key: 'uninstalled',
        title: t('uninstalledGroup', { count: allBuiltIn.uninstalled.length }),
        items: allBuiltIn.uninstalled,
        collapsible: true,
        defaultCollapsed: true,
      });
    }
    const flatAll = sections.flatMap((s) => [...s.items]);
    openAgentPicker({
      items: flatAll,
      value: selectedId,
      customSections: sections,
      forceSearch: true,
      title: mobileSheetTitle || ariaLabel,
      searchPlaceholder: searchPlaceholder || t('searchRailPlaceholder'),
      footerActions: mobileSheetFooterActions,
      renderBadge: renderSheetBadge,
      renderSub: renderSheetSub,
      anchorEl: mobileTriggerRef.current,
      returnFocusEl: mobileTriggerRef.current,
      onSelect: (id) => onSelect(id),
    });
  };

  const selectedBadgeItem =
    mobileSelectedItem ??
    items.find((x) => x.id === selectedId) ??
    extraSections?.flatMap((s) => s.items).find((x) => x.id === selectedId);

  const RailTag = role === 'navigation' ? 'nav' : 'div';

  if (mobile) {
    return (
      <div className="arl-mobile-bar">
        {mobileLeading}
        <button
          ref={mobileTriggerRef}
          type="button"
          className="arl-mobile-trigger"
          aria-haspopup="dialog"
          onClick={openMobileSheet}
        >
          {selectedBadgeItem && (
            <ToolBadge
              tool={selectedBadgeItem.custom ? 'acp' : selectedBadgeItem.id}
              size={18}
              label={selectedBadgeItem.displayName}
              color={selectedBadgeItem.color}
            />
          )}
          <span className="truncate grow">
            {mobileSelectedLabel || selectedBadgeItem?.displayName || selectedId}
          </span>
          {mobileSelectedBadge}
          <Icon name="down" size={11} />
        </button>
        {mobileTrailing}
      </div>
    );
  }

  return (
      <RailTag
        className={`${className} arl-desktop`}
        role={role === 'tablist' ? 'tablist' : undefined}
        aria-label={ariaLabel}
      >
        <div className="arl-top">
          {header}
          <div className="arl-search">
            <Icon name="search" size={13} />
            <input
              type="text"
              value={query}
              placeholder={searchPlaceholder || t('searchRailPlaceholder')}
              aria-label={searchPlaceholder || t('searchRailPlaceholder')}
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
                title={t('clearSearch')}
                onClick={() => setQuery('')}
              >
                <Icon name="x" size={11} />
              </button>
            )}
          </div>
          {filters && filters.length > 0 && onFilterChange && (
            <div className="arl-filters" role="group">
              {filters.map((f) => (
                <button
                  key={f.key}
                  type="button"
                  className={`arl-filter-btn${activeFilter === f.key ? ' active' : ''}`}
                  aria-pressed={activeFilter === f.key}
                  onClick={() => onFilterChange(f.key)}
                >
                  {f.label}
                </button>
              ))}
            </div>
          )}
        </div>

        <div className="arl-scroll" ref={railScrollRef}>
          {!hasAnyVisible ? (
            <div className="arl-empty">
              <div>{t('noMatch')}</div>
              {query && (
                <button type="button" className="link-btn small" onClick={() => setQuery('')}>
                  {t('clearSearch')}
                </button>
              )}
            </div>
          ) : (
            <>
              {primarySectionTitle && part.primary.length > 0 && !part.searching && (
                <div className="arl-sec-hd">
                  <span className="truncate">{primarySectionTitle}</span>
                  <span>{part.primary.length}</span>
                </div>
              )}
              {part.primary.map((item) => (
                <div key={item.id} data-rail-id={item.id}>
                  {renderItem(item, { selected: item.id === selectedId, section: 'primary' })}
                </div>
              ))}

              {filteredExtras.map((sec) => (
                <div key={sec.key}>
                  {sec.separatorBefore && <div className="ss-tool-sep" />}
                  {(sec.title || sec.headerAction) && (
                    <div className="ss-tool-group-hd">
                      <span className="truncate">{sec.title}</span>
                      {sec.headerAction}
                    </div>
                  )}
                  {sec.items.map((item) => (
                    <div key={item.id} data-rail-id={item.id}>
                      {renderItem(item, { selected: item.id === selectedId, section: 'extra' })}
                    </div>
                  ))}
                  {!part.searching && sec.items.length === 0 && sec.emptyNode}
                </div>
              ))}

              {showUninstalled && (
                <div>
                  <button
                    type="button"
                    className="arl-disclosure"
                    aria-expanded={uninstalledOpen}
                    data-arl-uninstalled-toggle=""
                    onClick={() => setUninstalledOpen((v) => !v)}
                  >
                    <span className="arl-disclosure-l">
                      <span className={`arl-chev${uninstalledOpen ? ' open' : ''}`}>
                        <Icon name="chevron" size={12} />
                      </span>
                      <span className="truncate">{t('uninstalledGroup', { count: part.uninstalled.length })}</span>
                    </span>
                  </button>
                  {uninstalledOpen &&
                    part.uninstalled.map((item) => (
                      <div key={item.id} data-rail-id={item.id}>
                        {renderItem(item, { selected: item.id === selectedId, section: 'uninstalled' })}
                      </div>
                    ))}
                </div>
              )}
            </>
          )}
        </div>

        {footer && <div className="arl-foot">{footer}</div>}
      </RailTag>
  );
}
