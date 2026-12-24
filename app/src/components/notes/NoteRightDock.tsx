// Unified Tabbed Right Dock for Yi Console Notes (Plan A):
// Consolidates AI Side-Chat, Links (Sessions + Backlinks + Outlinks + Unlinked Mentions),
// Document Outline, and Local/Vault Relation Graph into a single calm, resizable right sidebar.

import { mapHost } from '../../bots';
import { getT, useLang } from '../../i18n';
import type { BacklinkHit, NoteDetail, NoteSessionLink, PendingWrite } from '../../notes';
import { navigate, useStore } from '../../store';
import { resolveAgentDisplay, resolveSessionBadge, type SessionInfo } from '../../types';
import { Icon, StatusSpinner, ToolBadge } from '../Icon';
import { NoteAiSidePane } from './NoteAiSidePane';
import type { NoteSelectionContext } from './NoteEditor';
import { NoteGraphView } from './NoteGraphView';
import { isDraftNotePath } from './noteDrafts';
import type { NoteDockTab } from './noteWorkspace';

const t = getT('notes');

export interface NoteRightDockProps {
  detail: NoteDetail;
  src: string;
  version: number;
  activeTab: NoteDockTab;
  width?: number;
  mobile?: boolean;
  selection: NoteSelectionContext | null;
  pendingWrite: PendingWrite | null;
  pendingProposedRaw: string | null;
  onChangeTab: (tab: NoteDockTab) => void;
  onClose: () => void;
  onClearSelection: () => void;
  onAcceptPending: () => void;
  onRejectPending: () => void;
  onUndoActivity: (undoId: string, actId: string) => void;
  onOpenNote: (path: string, opts?: { newTab?: boolean }) => void;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onJumpLine: (line: number) => void;
  onNewLinkedSession: () => void;
  onUnlinkSession: (link: NoteSessionLink) => void;
  onLinkMention: (hit: BacklinkHit) => void;
  onSaveDraft?: () => void;
}

export function NoteRightDock({
  detail,
  src,
  version,
  activeTab,
  width,
  mobile = false,
  selection,
  pendingWrite,
  pendingProposedRaw,
  onChangeTab,
  onClose,
  onClearSelection,
  onAcceptPending,
  onRejectPending,
  onUndoActivity,
  onOpenNote,
  onOpenWikilink,
  onJumpLine,
  onNewLinkedSession,
  onUnlinkSession,
  onLinkMention,
  onSaveDraft,
}: NoteRightDockProps) {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const sessionsByHost = useStore((s) => s.sessions);

  const knownHost = (id: string) => hosts.some((h) => h.config.id === id);
  const resolveSession = (link: NoteSessionLink): { localHostId: string | null; session?: SessionInfo } => {
    const localHostId = src ? mapHost(src, link.hostId, knownHost) : link.hostId;
    if (!localHostId) return { localHostId: null };
    const found = (sessionsByHost[localHostId] ?? []).find((s) => s.id === link.sessionId);
    return { localHostId, session: found };
  };

  const isDraft = isDraftNotePath(detail.meta.path);
  const unlinkedMentions = detail.unlinkedMentions ?? [];
  const visibleSessions = detail.meta.sessions.filter((s) => s.role !== 'copilot');
  const copilotSessions = detail.meta.sessions
    .filter((s) => s.role === 'copilot')
    .map((l) => resolveSession(l).session)
    .filter((s): s is SessionInfo => !!s);
  const copilotRunning = copilotSessions.some((s) => s.status === 'running' || s.status === 'starting');
  const copilotAttn = copilotSessions.some((s) => s.pendingPermissions > 0 || s.status === 'waiting-permission');
  const linkTotal = visibleSessions.length + detail.backlinks.length;

  return (
    <aside className="note-right-dock" style={!mobile && width ? { width } : undefined}>
      <div className="nrd-tabs" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === 'ai'}
          className={`nrd-tab ${activeTab === 'ai' ? 'active' : ''}${copilotAttn ? ' is-attn' : copilotRunning ? ' is-running' : ''}`}
          onClick={() => onChangeTab('ai')}
        >
          <Icon name="sideChat" size={13} />
          <span>{t('dockAi')}</span>
          {copilotSessions.length > 0 && <span className="nrd-cnt">{copilotSessions.length}</span>}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === 'links'}
          className={`nrd-tab ${activeTab === 'links' ? 'active' : ''}`}
          onClick={() => onChangeTab('links')}
        >
          <Icon name="link" size={13} />
          <span>{t('dockLinks')}</span>
          {linkTotal > 0 && <span className="nrd-cnt">{linkTotal}</span>}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === 'outline'}
          className={`nrd-tab ${activeTab === 'outline' ? 'active' : ''}`}
          onClick={() => onChangeTab('outline')}
        >
          <Icon name="outline" size={13} />
          <span>{t('dockOutline')}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === 'graph'}
          className={`nrd-tab ${activeTab === 'graph' ? 'active' : ''}`}
          onClick={() => onChangeTab('graph')}
        >
          <Icon name="graph" size={13} />
          <span>{t('dockGraph')}</span>
        </button>
        <button
          type="button"
          className="icon-btn nrd-close"
          title={t('dockClose')}
          aria-label={t('dockClose')}
          onClick={onClose}
        >
          <Icon name="x" size={13} />
        </button>
      </div>

      <div className="nrd-body">
        {activeTab === 'ai' &&
          (isDraft ? (
            <div className="nrd-draft-empty">
              <Icon name="sideChat" size={22} />
              <p>{t('draftSaveFirstHint')}</p>
              {onSaveDraft && (
                <button type="button" className="btn primary xs" onClick={onSaveDraft}>
                  <Icon name="check" size={11} /> {t('draftSaveBtn')}
                </button>
              )}
            </div>
          ) : (
            <NoteAiSidePane
              detail={detail}
              src={src}
              embedded
              selection={selection}
              onClearSelection={onClearSelection}
              pendingWrite={pendingWrite}
              pendingProposedRaw={pendingProposedRaw}
              onAcceptPending={onAcceptPending}
              onRejectPending={onRejectPending}
              onUndoActivity={onUndoActivity}
              onClose={onClose}
            />
          ))}

        {activeTab === 'links' &&
          (isDraft ? (
            <div className="nrd-draft-empty">
              <Icon name="link" size={22} />
              <p>{t('draftSaveFirstHint')}</p>
              {onSaveDraft && (
                <button type="button" className="btn primary xs" onClick={onSaveDraft}>
                  <Icon name="check" size={11} /> {t('draftSaveBtn')}
                </button>
              )}
            </div>
          ) : (
            <div className="ni-body">
            <section className="ni-sec">
              <div className="ni-sec-hd">
                <span>
                  {t('linkedSessions')} ({visibleSessions.length})
                </span>
                <button type="button" className="btn ghost xs" onClick={onNewLinkedSession}>
                  <Icon name="plus" size={11} /> {t('newLinkedSession')}
                </button>
              </div>
              {visibleSessions.length === 0 ? (
                <p className="ni-empty">{t('noLinkedSessions')}</p>
              ) : (
                <div className="ni-cards">
                  {visibleSessions.map((link) => {
                    const { localHostId, session } = resolveSession(link);
                    const hostHello = localHostId ? hosts.find((h) => h.config.id === localHostId)?.status.hello : undefined;
                    const badge = session
                      ? resolveSessionBadge(session, hostHello?.agents, hostHello?.acpAgents)
                      : (() => {
                          const id = link.toolSnapshot || 'claude';
                          const d = resolveAgentDisplay(id, hostHello?.agents, hostHello?.acpAgents);
                          return { tool: id, label: d.label, color: d.color };
                        })();
                    const title = session?.title || link.titleSnapshot || link.sessionId.slice(0, 8);
                    const running = session?.status === 'running' || session?.status === 'starting';
                    const attn = !!session?.pending;
                    return (
                      <div
                        key={link.id}
                        className={`ni-sess-card ${running ? 'is-running' : ''} ${localHostId && session ? 'clickable' : ''}`}
                        onClick={() => {
                          if (localHostId && session) {
                            navigate({ kind: 'session', hostId: localHostId, sessionId: session.id });
                          }
                        }}
                      >
                        <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
                        <div className="ni-sess-meta">
                          <div className="ni-sess-title truncate">{title}</div>
                          <div className="ni-sess-sub truncate">
                            {session?.worktree?.branch ? (
                              <span className="mono">{session.worktree.branch}</span>
                            ) : link.role ? (
                              <span>{link.role}</span>
                            ) : (
                              <span>{link.hostId}</span>
                            )}
                          </div>
                        </div>
                        {running && <StatusSpinner size={13} />}
                        {!running && attn && <span className="ni-dot-attn" />}
                        <button
                          type="button"
                          className="icon-btn xs ni-unlink"
                          title={t('unlinkSession')}
                          onClick={(e) => {
                            e.stopPropagation();
                            onUnlinkSession(link);
                          }}
                        >
                          <Icon name="x" size={11} />
                        </button>
                      </div>
                    );
                  })}
                </div>
              )}
            </section>

            <section className="ni-sec">
              <div className="ni-sec-hd">
                <span>
                  {t('backlinks')} ({detail.backlinks.length})
                </span>
              </div>
              {detail.backlinks.length === 0 ? (
                <p className="ni-empty">{t('noBacklinks')}</p>
              ) : (
                <div className="ni-cards">
                  {detail.backlinks.map((bl, i) => (
                    <button
                      type="button"
                      key={`${bl.sourcePath}:${bl.line}:${i}`}
                      className="ni-bl-card"
                      onClick={(e) => onOpenNote(bl.sourcePath, { newTab: e.metaKey || e.ctrlKey })}
                      onAuxClick={(e) => {
                        if (e.button === 1) {
                          e.preventDefault();
                          onOpenNote(bl.sourcePath, { newTab: true });
                        }
                      }}
                    >
                      <div className="ni-bl-title truncate">
                        <Icon name="note" size={12} /> {bl.sourceTitle}
                      </div>
                      <div className="ni-bl-snippet">{bl.snippet}</div>
                    </button>
                  ))}
                </div>
              )}
            </section>

            <section className="ni-sec">
              <div className="ni-sec-hd">
                <span>
                  {t('unlinkedMentions')} ({unlinkedMentions.length})
                </span>
              </div>
              {unlinkedMentions.length === 0 ? (
                <p className="ni-empty">{t('noUnlinkedMentions')}</p>
              ) : (
                <div className="ni-cards">
                  {unlinkedMentions.map((um, i) => (
                    <div key={`${um.sourcePath}:${um.line}:${i}`} className="ni-bl-card ni-um-card">
                      <div className="ni-um-top">
                        <button
                          type="button"
                          className="ni-um-open truncate"
                          onClick={(e) => onOpenNote(um.sourcePath, { newTab: e.metaKey || e.ctrlKey })}
                        >
                          <Icon name="note" size={12} />
                          <span className="truncate">{um.sourceTitle}</span>
                        </button>
                        <button
                          type="button"
                          className="btn soft xs ni-um-link-btn"
                          onClick={() => onLinkMention(um)}
                        >
                          {t('linkMention')}
                        </button>
                      </div>
                      <div className="ni-bl-snippet">{um.snippet}</div>
                    </div>
                  ))}
                </div>
              )}
            </section>

            {detail.outlinks.length > 0 && (
              <section className="ni-sec">
                <div className="ni-sec-hd">
                  <span>
                    {t('outlinks')} ({detail.outlinks.length})
                  </span>
                </div>
                <div className="ni-outlinks">
                  {detail.outlinks.map((ol, i) => (
                    <button
                      type="button"
                      key={`${ol.target}:${i}`}
                      className={`ni-out-pill ${ol.resolvedPath ? 'resolved' : 'unresolved'}`}
                      onClick={(e) => {
                        const newTab = e.metaKey || e.ctrlKey;
                        if (ol.resolvedPath) onOpenNote(ol.resolvedPath, { newTab });
                        else onOpenWikilink(ol.target, { newTab });
                      }}
                    >
                      {`[[${ol.alias ?? ol.target}]]`}
                    </button>
                  ))}
                </div>
              </section>
            )}
          </div>
        ))}

        {activeTab === 'outline' && (
          <div className="ni-body">
            <section className="ni-sec">
              {detail.outline.length === 0 ? (
                <p className="ni-empty">{t('noOutline')}</p>
              ) : (
                <div className="ni-outline">
                  {detail.outline.map((h, i) => (
                    <button
                      type="button"
                      key={`${h.line}:${i}`}
                      className="ni-ol-row"
                      style={{ paddingLeft: `${8 + (h.level - 1) * 12}px` }}
                      onClick={() => onJumpLine(h.line)}
                    >
                      <span className="truncate">{h.text}</span>
                    </button>
                  ))}
                </div>
              )}
            </section>
          </div>
        )}

        {activeTab === 'graph' && (
          <NoteGraphView
            vaultId={detail.meta.vaultId}
            focusPath={isDraft ? null : detail.meta.path}
            src={src}
            version={version}
            onOpenNote={onOpenNote}
          />
        )}
      </div>
    </aside>
  );
}
