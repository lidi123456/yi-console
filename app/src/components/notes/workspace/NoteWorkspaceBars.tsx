import type { MouseEvent, ReactNode } from 'react';
import { getT } from '../../../i18n';
import { openQuickCapture, type NoteMeta, type NoteStatus, type VaultConfig } from '../../../notes';
import { Icon } from '../../Icon';
import { askText } from '../../Overlay';
import { MOD } from '../../Palette';
import { NoteTabBar } from '../NoteTabBar';
import { NotesKanban } from '../NotesKanban';
import { statusLabel } from '../PropertiesPanel';
import type { NoteDraft } from '../noteDrafts';
import type { NoteDockTab, NotePaneId, NoteTab } from '../noteWorkspace';

const t = getT('notes');

export interface NotesKanbanShellProps {
  activeVault: VaultConfig | undefined;
  query: string;
  visibleNotes: NoteMeta[];
  onOpenVaultMenu: (e: MouseEvent) => void;
  onSwitchToNotes: () => void;
  onQueryChange: (q: string) => void;
  onOpenFilterMenu: (e: MouseEvent) => void;
  onOpenNote: (path: string) => void;
  onMoveStatus: (note: NoteMeta, nextStatus: NoteStatus) => Promise<void>;
  onQuickCreate: (title: string, status: NoteStatus) => void;
  onDispatchNote: (note: NoteMeta) => void;
}

export function NotesKanbanShell({
  activeVault,
  query,
  visibleNotes,
  onOpenVaultMenu,
  onSwitchToNotes,
  onQueryChange,
  onOpenFilterMenu,
  onOpenNote,
  onMoveStatus,
  onQuickCreate,
  onDispatchNote,
}: NotesKanbanShellProps) {
  return (
    <div className="notes-kanban-shell">
      <div className="nv-kanban-bar">
        <button type="button" className="nv-vault-inline" onClick={onOpenVaultMenu}>
          <span className="nv-vault-title truncate">{activeVault?.name ?? t('defaultVault')}</span>
          {activeVault?.isObsidian && <span className="nv-obs-dot" title={t('obsidianVault')} />}
          <Icon name="down" size={12} />
        </button>

        <div className="nv-seg">
          <button type="button" className="nv-seg-btn" onClick={onSwitchToNotes}>
            <Icon name="list" size={13} /> {t('viewNotes')}
          </button>
          <button type="button" className="nv-seg-btn active">
            <Icon name="kanban" size={13} /> {t('viewKanban')}
          </button>
        </div>

        <div className="nv-kanban-right">
          <div className="nv-search-compact">
            <Icon name="search" size={13} />
            <input value={query} placeholder={t('searchPlaceholder')} onChange={(e) => onQueryChange(e.target.value)} />
          </div>
          <button type="button" className="icon-btn" title={t('more')} onClick={onOpenFilterMenu}>
            <Icon name="list" size={14} />
          </button>
          <button type="button" className="btn soft small" onClick={() => openQuickCapture({ asTodo: true })}>
            <Icon name="plus" size={13} /> {t('newNote')}
          </button>
        </div>
      </div>

      <NotesKanban
        notes={visibleNotes.filter((n) => !n.inTrash)}
        onOpenNote={onOpenNote}
        onMoveStatus={(note, nextStatus) => void onMoveStatus(note, nextStatus)}
        onCreateInCol={async (st) => {
          const title = (
            await askText({ title: `${t('newNote')} (${statusLabel(st)})`, placeholder: t('quickCaptureTitlePh') })
          )?.trim();
          if (title) onQuickCreate(title, st);
        }}
        onDispatchNote={onDispatchNote}
      />
    </div>
  );
}

export interface NoteTabsBarProps {
  tabs: NoteTab[];
  draftById: Map<string, NoteDraft>;
  noteByPath: Map<string, NoteMeta>;
  effectiveSplit: boolean;
  activePane: NotePaneId;
  primaryPath: string | null;
  secondaryPath: string | null;
  dockOpen: boolean;
  dockTab: NoteDockTab;
  modeSwitcher: ReactNode;
  onOpenNote: (path: string, opts?: { pane?: NotePaneId }) => void;
  onCloseTab: (path: string) => void;
  onOpenTabContextMenu: (e: MouseEvent, tab: NoteTab) => void;
  onInstantCreate: () => void;
  onOpenNewTabMenu?: (e: MouseEvent<HTMLElement>) => void;
  onToggleSplit: () => void;
  onToggleRightDock: (tab: NoteDockTab) => void;
}

export function NoteTabsBar({
  tabs,
  draftById,
  noteByPath,
  effectiveSplit,
  activePane,
  primaryPath,
  secondaryPath,
  dockOpen,
  dockTab,
  modeSwitcher,
  onOpenNote,
  onCloseTab,
  onOpenTabContextMenu,
  onInstantCreate,
  onOpenNewTabMenu,
  onToggleSplit,
  onToggleRightDock,
}: NoteTabsBarProps) {
  return (
    <NoteTabBar
      tabs={tabs}
      activeTabPath={effectiveSplit && activePane === 'secondary' ? secondaryPath : primaryPath}
      draftById={draftById}
      noteByPath={noteByPath}
      onSelectTab={(path) => onOpenNote(path, { pane: effectiveSplit ? activePane : 'primary' })}
      onCloseTab={onCloseTab}
      onTabContextMenu={onOpenTabContextMenu}
      onNewTab={onInstantCreate}
      onNewTabContextMenu={onOpenNewTabMenu}
      rightControls={
        <>
          {modeSwitcher}

          <button
            type="button"
            className={`icon-btn ne-hist-btn${effectiveSplit ? ' active' : ''}`}
            title={effectiveSplit ? t('closeSplit') : t('splitView')}
            aria-label={effectiveSplit ? t('closeSplit') : t('splitView')}
            aria-pressed={effectiveSplit}
            onClick={onToggleSplit}
          >
            <Icon name="columns" size={14} />
          </button>

          <button
            type="button"
            className={`ne-outline-btn ne-ai-btn ${dockOpen && dockTab === 'ai' ? 'active' : ''}`}
            title={`${t('aiSideTitle')} (${MOD}+J)`}
            onClick={() => onToggleRightDock('ai')}
          >
            <Icon name="sideChat" size={13} />
            <span>{t('dockAi')}</span>
          </button>

          <button
            type="button"
            className={`icon-btn ne-hist-btn${dockOpen && dockTab !== 'ai' ? ' active' : ''}`}
            title={t('inspector')}
            aria-label={t('inspector')}
            onClick={() => onToggleRightDock(dockTab === 'ai' ? 'links' : dockTab)}
          >
            <Icon name="panelRight" size={14} />
          </button>
        </>
      }
    />
  );
}

export interface NoteMobileDockBarProps {
  dockOpen: boolean;
  dockTab: NoteDockTab;
  modeSwitcher: ReactNode;
  onToggleRightDock: (tab: NoteDockTab) => void;
}

export function NoteMobileDockBar({
  dockOpen,
  dockTab,
  modeSwitcher,
  onToggleRightDock,
}: NoteMobileDockBarProps) {
  return (
    <div className="ne-mobile-dock-bar">
      {modeSwitcher}
      <div className="ne-mobile-dock-acts">
        <button
          type="button"
          className={`icon-btn ne-hist-btn ${dockOpen && dockTab === 'links' ? 'active' : ''}`}
          title={t('dockLinks')}
          aria-label={t('dockLinks')}
          onClick={() => onToggleRightDock('links')}
        >
          <Icon name="link" size={14} />
        </button>
        <button
          type="button"
          className={`icon-btn ne-hist-btn ${dockOpen && dockTab === 'outline' ? 'active' : ''}`}
          title={t('dockOutline')}
          aria-label={t('dockOutline')}
          onClick={() => onToggleRightDock('outline')}
        >
          <Icon name="outline" size={14} />
        </button>
        <button
          type="button"
          className={`icon-btn ne-hist-btn ${dockOpen && dockTab === 'graph' ? 'active' : ''}`}
          title={t('dockGraph')}
          aria-label={t('dockGraph')}
          onClick={() => onToggleRightDock('graph')}
        >
          <Icon name="graph" size={14} />
        </button>
        <button
          type="button"
          className={`ne-outline-btn ne-ai-btn ${dockOpen && dockTab === 'ai' ? 'active' : ''}`}
          onClick={() => onToggleRightDock('ai')}
        >
          <Icon name="sideChat" size={13} />
          <span>{t('dockAi')}</span>
        </button>
      </div>
    </div>
  );
}
