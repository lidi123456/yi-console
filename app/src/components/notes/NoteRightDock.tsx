// Unified Tabbed Right Dock for Yi Console Notes (Plan A):
// Consolidates AI Side-Chat, Links (Sessions + Backlinks + Outlinks + Unlinked Mentions),
// Document Outline, and Local/Vault Relation Graph into a single calm, resizable right sidebar.

import { useEffect, useMemo, useState } from 'react';
import { mapHost } from '../../bots';
import { writeClipboard } from '../../clipboard';
import { getT, useLang } from '../../i18n';
import {
  buildNoteDeepLink,
  notesCall,
  type BacklinkHit,
  type NoteDetail,
  type NoteMentionsResult,
  type NoteSessionLink,
  type OutgoingUnlinkedHit,
  type PendingWrite,
} from '../../notes';
import { errorToast, navigate, openFileInPanel, toast, useStore } from '../../store';
import { isHostSession, resolveAgentDisplay, resolveSessionBadge, type SessionInfo } from '../../types';
import { Icon, StatusSpinner, ToolBadge } from '../Icon';
import { NoteAiSidePane } from './NoteAiSidePane';
import type { NoteSelectionContext } from './NoteEditor';
import { NoteGraphView } from './NoteGraphView';
import { isDraftNotePath } from './noteDrafts';
import { formatWikilinkDisplay, parseWikilinkTarget } from './noteLinks';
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
  onOpenNote: (
    path: string,
    opts?: { newTab?: boolean; jumpLine?: number; jumpHeading?: string; jumpBlockId?: string },
  ) => void;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onJumpLine: (line: number) => void;
  onNewLinkedSession: () => void;
  onUnlinkSession: (link: NoteSessionLink) => void;
  onLinkMention: (hit: BacklinkHit) => void;
  onLinkOutgoingMention?: (hit: OutgoingUnlinkedHit) => void;
  onBookmarkHeading?: (headingText: string) => void;
  onOpenGlobalGraph?: () => void;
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
  onLinkOutgoingMention,
  onBookmarkHeading,
  onOpenGlobalGraph,
  onSaveDraft,
}: NoteRightDockProps) {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const sessionsByHost = useStore((s) => s.sessions);

  const isDraft = isDraftNotePath(detail.meta.path);
  const mentionsKey = `${src}::${detail.meta.vaultId}::${detail.meta.path}`;
  const [mentionsState, setMentionsState] = useState<{ key: string; data: NoteMentionsResult } | null>(null);
  const [expandedCtx, setExpandedCtx] = useState<Record<string, boolean>>({});
  const [collapsedBlGroups, setCollapsedBlGroups] = useState<Record<string, boolean>>({});

  // Lazily fetch incoming + outgoing unlinked mentions only when the Links tab is open;
  // key-guarded so switching notes never exposes or links stale mentions from the previous note.
  useEffect(() => {
    if (activeTab !== 'links' || isDraft) {
      setMentionsState(null);
      return;
    }
    const reqKey = mentionsKey;
    setMentionsState((cur) => (cur && cur.key === reqKey ? cur : null));
    let alive = true;
    void notesCall<NoteMentionsResult>(
      'notes.mentions',
      { vaultId: detail.meta.vaultId, path: detail.meta.path },
      src,
    )
      .then((res) => {
        if (alive) setMentionsState({ key: reqKey, data: res });
      })
      .catch(() => {
        if (alive) setMentionsState(null);
      });
    return () => {
      alive = false;
    };
  }, [activeTab, isDraft, mentionsKey, detail.meta.vaultId, detail.meta.path, detail.meta.etag, src, version]);

  const activeMentions = mentionsState && mentionsState.key === mentionsKey ? mentionsState.data : null;

  const groupedBacklinks = useMemo(() => {
    const groups: Array<{ sourcePath: string; sourceTitle: string; hits: BacklinkHit[] }> = [];
    const byPath = new Map<string, { sourcePath: string; sourceTitle: string; hits: BacklinkHit[] }>();
    for (const bl of detail.backlinks) {
      let g = byPath.get(bl.sourcePath);
      if (!g) {
        g = { sourcePath: bl.sourcePath, sourceTitle: bl.sourceTitle, hits: [] };
        byPath.set(bl.sourcePath, g);
        groups.push(g);
      }
      g.hits.push(bl);
    }
    return groups;
  }, [detail.backlinks]);

  const knownHost = (id: string) => hosts.some((h) => h.config.id === id);
  const resolveSession = (link: NoteSessionLink): { localHostId: string | null; session?: SessionInfo } => {
    const localHostId = src ? mapHost(src, link.hostId, knownHost) : link.hostId;
    if (!localHostId) return { localHostId: null };
    const found = (sessionsByHost[localHostId] ?? []).find((s) => s.id === link.sessionId);
    return { localHostId, session: found };
  };

  // Resolve a code file link (`crates/notes/src/vault.rs#L42` or `crates/notes/src/vault.rs:42:5`)
  // to a live `(hostId, sessionId)` FilePanel target:
  // 1. Linked note_sessions (non-copilot first), 2. Active host session matching `meta.project`,
  // 3. Fallback to copying path + toast when no matching session exists.
  const openCodeExternalLink = (rawTarget: string) => {
    const trimmed = rawTarget.trim();
    let relOrAbs = trimmed;
    let lineNo: number | undefined;
    const hashMatch = /^([^#]+?)#L(\d+)(?:-L?\d+)?$/i.exec(trimmed);
    if (hashMatch) {
      relOrAbs = hashMatch[1].trim();
      lineNo = Math.max(1, Number(hashMatch[2]));
    } else {
      // Match trailing `:line` or `:line:col` while preserving Windows drive prefix (`C:\...`)
      const colonMatch = /^((?:[a-zA-Z]:[\\/])?[^:]+?):(\d+)(?::\d+)?$/.exec(trimmed);
      if (colonMatch) {
        relOrAbs = colonMatch[1].trim();
        lineNo = Math.max(1, Number(colonMatch[2]));
      }
    }

    let target: { hostId: string; sessionId: string; cwd?: string } | null = null;
    const orderedLinks = [
      ...detail.meta.sessions.filter((l) => l.role !== 'copilot'),
      ...detail.meta.sessions.filter((l) => l.role === 'copilot'),
    ];
    for (const link of orderedLinks) {
      const resolved = resolveSession(link);
      if (resolved.localHostId && resolved.session && isHostSession(resolved.session)) {
        target = { hostId: resolved.localHostId, sessionId: resolved.session.id, cwd: resolved.session.cwd };
        break;
      }
    }
    if (!target && detail.meta.project) {
      const pLow = detail.meta.project.toLowerCase();
      for (const h of hosts) {
        const hit = (sessionsByHost[h.config.id] ?? []).find(
          (s) =>
            isHostSession(s) &&
            (s.cwd.toLowerCase() === pLow || s.cwd.replace(/\\/g, '/').split('/').pop()?.toLowerCase() === pLow),
        );
        if (hit) {
          target = { hostId: h.config.id, sessionId: hit.id, cwd: hit.cwd };
          break;
        }
      }
    }
    if (target) {
      const isAbs = relOrAbs.startsWith('/') || /^[a-zA-Z]:[\\/]/.test(relOrAbs);
      const baseCwd = target.cwd?.replace(/[\\/]+$/, '') ?? '';
      let fullPath = relOrAbs;
      if (!isAbs && baseCwd) {
        const useBackslash = baseCwd.includes('\\') && !baseCwd.includes('/');
        const cleanRel = relOrAbs.replace(/^\.?[\\/]+/, '');
        fullPath = useBackslash
          ? `${baseCwd}\\${cleanRel.replace(/\//g, '\\')}`
          : `${baseCwd}/${cleanRel.replace(/\\/g, '/')}`;
      }
      openFileInPanel(target.hostId, target.sessionId, fullPath, lineNo ? { line: lineNo } : undefined);
      navigate({ kind: 'session', hostId: target.hostId, sessionId: target.sessionId });
      return;
    }
    void writeClipboard(rawTarget).then(() => toast(t('copiedText')), errorToast);
  };

  const unlinkedMentions = activeMentions?.unlinkedMentions ?? detail.unlinkedMentions ?? [];
  const outgoingUnlinked = activeMentions?.outgoingUnlinkedMentions ?? [];
  const externalLinks = detail.externalLinks ?? [];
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
                  {groupedBacklinks.map((grp) => {
                    const collapsed = Boolean(collapsedBlGroups[grp.sourcePath]);
                    return (
                      <div key={grp.sourcePath} className="ni-bl-group">
                        <div className="ni-bl-group-hd">
                          <button
                            type="button"
                            className="ni-bl-group-toggle"
                            onClick={() =>
                              setCollapsedBlGroups((cur) => ({ ...cur, [grp.sourcePath]: !cur[grp.sourcePath] }))
                            }
                            aria-expanded={!collapsed}
                          >
                            <Icon name={collapsed ? 'chevron' : 'down'} size={11} />
                          </button>
                          <button
                            type="button"
                            className="ni-bl-title truncate"
                            onClick={(e) =>
                              onOpenNote(grp.sourcePath, {
                                newTab: e.metaKey || e.ctrlKey,
                                jumpLine: grp.hits[0]?.line,
                              })
                            }
                          >
                            <Icon name="note" size={12} />
                            <span className="truncate">{grp.sourceTitle}</span>
                          </button>
                          <span className="ni-bl-cnt">{grp.hits.length}</span>
                        </div>
                        {!collapsed && (
                          <div className="ni-bl-group-hits">
                            {grp.hits.map((bl, i) => {
                              const ctxKey = `dock:${bl.sourcePath}:${bl.line}:${i}`;
                              const hasCtx = Boolean(
                                bl.context && bl.context.trim() && bl.context.trim() !== bl.snippet.trim(),
                              );
                              const isExp = Boolean(expandedCtx[ctxKey]);
                              return (
                                <div key={ctxKey} className="ni-bl-hit-wrap">
                                  <button
                                    type="button"
                                    className="ni-bl-hit-btn"
                                    onClick={(e) =>
                                      onOpenNote(bl.sourcePath, {
                                        newTab: e.metaKey || e.ctrlKey,
                                        jumpLine: bl.line,
                                      })
                                    }
                                    onAuxClick={(e) => {
                                      if (e.button === 1) {
                                        e.preventDefault();
                                        onOpenNote(bl.sourcePath, { newTab: true, jumpLine: bl.line });
                                      }
                                    }}
                                  >
                                    <span className="ni-bl-hit-meta">
                                      <span className="ni-bl-ln mono">{`L${bl.line}`}</span>
                                      {bl.isEmbed && <span className="ne-bl-badge">{t('linkBadgeEmbed')}</span>}
                                      {bl.inFrontmatter && <span className="ne-bl-badge">{t('linkBadgeYaml')}</span>}
                                    </span>
                                    <span className="ni-bl-snippet">{bl.snippet}</span>
                                  </button>
                                  {hasCtx && (
                                    <>
                                      <button
                                        type="button"
                                        className="ne-bl-ctx-btn"
                                        onClick={() => setExpandedCtx((cur) => ({ ...cur, [ctxKey]: !cur[ctxKey] }))}
                                      >
                                        {isExp ? t('showLessContext') : t('showMoreContext')}
                                      </button>
                                      {isExp && <pre className="ne-bl-ctx">{bl.context}</pre>}
                                    </>
                                  )}
                                </div>
                              );
                            })}
                          </div>
                        )}
                      </div>
                    );
                  })}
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
                          onClick={(e) =>
                            onOpenNote(um.sourcePath, { newTab: e.metaKey || e.ctrlKey, jumpLine: um.line })
                          }
                        >
                          <Icon name="note" size={12} />
                          <span className="truncate">{um.sourceTitle}</span>
                          <span className="ni-bl-ln mono">{`L${um.line}`}</span>
                        </button>
                        <button
                          type="button"
                          className="btn soft xs ni-um-link-btn"
                          onClick={() => onLinkMention(um)}
                        >
                          {t('linkMention')}
                        </button>
                      </div>
                      {um.matchedTerm && um.matchedTerm.toLowerCase() !== detail.meta.title.toLowerCase() && (
                        <div className="ni-um-term">{um.matchedTerm}</div>
                      )}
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
                  {detail.outlinks.map((ol, i) => {
                    const parsed = parseWikilinkTarget(ol.target);
                    const heading = ol.heading ?? parsed.heading;
                    const blockId = ol.blockId ?? parsed.blockId;
                    const fullTarget = blockId
                      ? `${parsed.pageTarget}#^${blockId}`
                      : heading
                        ? `${parsed.pageTarget}#${heading}`
                        : ol.target;
                    return (
                      <button
                        key={`${fullTarget}:${i}`}
                        type="button"
                        className={`ni-out-pill ${ol.resolvedPath ? 'resolved' : 'unresolved'}`}
                        onClick={(e) => {
                          const newTab = e.metaKey || e.ctrlKey;
                          if (ol.resolvedPath) {
                            onOpenNote(ol.resolvedPath, {
                              newTab,
                              jumpHeading: heading,
                              jumpBlockId: blockId,
                            });
                          } else {
                            onOpenWikilink(fullTarget, { newTab });
                          }
                        }}
                      >
                        <span>{formatWikilinkDisplay(fullTarget, ol.alias)}</span>
                        {ol.isEmbed && <span className="ne-bl-badge">{t('linkBadgeEmbed')}</span>}
                        {ol.inFrontmatter && <span className="ne-bl-badge">{t('linkBadgeYaml')}</span>}
                      </button>
                    );
                  })}
                </div>
              </section>
            )}

            <section className="ni-sec">
              <div className="ni-sec-hd">
                <span>
                  {t('outgoingUnlinkedMentions')} ({outgoingUnlinked.length})
                </span>
              </div>
              {outgoingUnlinked.length === 0 ? (
                <p className="ni-empty">{t('noOutgoingUnlinkedMentions')}</p>
              ) : (
                <div className="ni-cards">
                  {outgoingUnlinked.map((om, i) => (
                    <div key={`${om.targetPath}:${om.line}:${i}`} className="ni-bl-card ni-um-card">
                      <div className="ni-um-top">
                        <button
                          type="button"
                          className="ni-um-open truncate"
                          onClick={() => onJumpLine(om.line)}
                        >
                          <span className="ni-bl-ln mono">{`L${om.line}`}</span>
                          <span className="truncate">{`→ ${om.targetTitle}`}</span>
                        </button>
                        {onLinkOutgoingMention && (
                          <button
                            type="button"
                            className="btn soft xs ni-um-link-btn"
                            onClick={() => onLinkOutgoingMention(om)}
                          >
                            {t('linkMention')}
                          </button>
                        )}
                      </div>
                      {om.matchedTerm.toLowerCase() !== om.targetTitle.toLowerCase() && (
                        <div className="ni-um-term">{om.matchedTerm}</div>
                      )}
                      <div className="ni-bl-snippet">{om.snippet}</div>
                    </div>
                  ))}
                </div>
              )}
            </section>

            {externalLinks.length > 0 && (
              <section className="ni-sec">
                <div className="ni-sec-hd">
                  <span>
                    {t('externalLinks')} ({externalLinks.length})
                  </span>
                </div>
                <div className="ni-cards">
                  {externalLinks.map((ext, i) =>
                    ext.kind === 'web' ? (
                      <a
                        key={`${ext.target}:${ext.line ?? 'fm'}:${i}`}
                        className="ni-ext-row"
                        href={ext.target}
                        target="_blank"
                        rel="noopener noreferrer"
                      >
                        <Icon name="globe" size={12} />
                        <span className="ni-ext-label truncate">{ext.label || ext.target}</span>
                        {typeof ext.line === 'number' && <span className="ni-ext-ln mono">{`L${ext.line}`}</span>}
                        <span className="np-ext-arrow" aria-hidden="true">↗</span>
                      </a>
                    ) : (
                      <button
                        key={`${ext.target}:${ext.line ?? 'fm'}:${i}`}
                        type="button"
                        className="ni-ext-row"
                        onClick={() => {
                          if (ext.kind === 'code') openCodeExternalLink(ext.target);
                          else void writeClipboard(ext.target).then(() => toast(t('copiedText')), errorToast);
                        }}
                      >
                        <Icon name={ext.kind === 'code' ? 'code' : 'file'} size={12} />
                        <span className="ni-ext-label mono truncate">{ext.target}</span>
                        {typeof ext.line === 'number' && <span className="ni-ext-ln mono">{`L${ext.line}`}</span>}
                      </button>
                    ),
                  )}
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
                    <div key={`${h.line}:${i}`} className="ni-ol-item">
                      <button
                        type="button"
                        className="ni-ol-row"
                        style={{ paddingLeft: `${8 + (h.level - 1) * 12}px` }}
                        onClick={() => onJumpLine(h.line)}
                      >
                        <span className="truncate">{h.text}</span>
                      </button>
                      {!isDraft && (
                        <div className="ni-ol-acts">
                          {onBookmarkHeading && (
                            <button
                              type="button"
                              className="icon-btn xs ni-ol-act"
                              title={t('bookmarkHeading')}
                              aria-label={t('bookmarkHeading')}
                              onClick={() => onBookmarkHeading(h.text)}
                            >
                              <Icon name="star" size={11} />
                            </button>
                          )}
                          <button
                            type="button"
                            className="icon-btn xs ni-ol-act"
                            title={t('copyHeadingUrl')}
                            aria-label={t('copyHeadingUrl')}
                            onClick={() => {
                              const url = buildNoteDeepLink(detail.meta.vaultId, detail.meta.path, h.text);
                              void writeClipboard(url).then(() => toast(t('copiedText')), errorToast);
                            }}
                          >
                            <Icon name="link" size={11} />
                          </button>
                        </div>
                      )}
                    </div>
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
            variant="dock"
            onOpenNote={onOpenNote}
            onOpenWikilink={onOpenWikilink}
            onOpenGlobalGraph={onOpenGlobalGraph}
          />
        )}
      </div>
    </aside>
  );
}
