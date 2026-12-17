// Right collapsible Inspector for a Note: Linked AI Sessions (live status), Backlinks/Outlinks, and Outline.

import { useState } from 'react';
import { mapHost } from '../../bots';
import { getT, useLang } from '../../i18n';
import type { NoteDetail, NoteSessionLink } from '../../notes';
import { navigate, useStore } from '../../store';
import { resolveAgentDisplay, resolveSessionBadge, type SessionInfo } from '../../types';
import { Icon, StatusSpinner, ToolBadge } from '../Icon';

const t = getT('notes');

export interface NoteInspectorProps {
  detail: NoteDetail;
  src: string;
  width?: number;
  onNewLinkedSession: () => void;
  onUnlinkSession: (link: NoteSessionLink) => void;
  onOpenNote: (path: string, line?: number) => void;
  onOpenWikilink: (target: string) => void;
  onJumpLine: (line: number) => void;
}

export function NoteInspector({
  detail,
  src,
  width,
  onNewLinkedSession,
  onUnlinkSession,
  onOpenNote,
  onOpenWikilink,
  onJumpLine,
}: NoteInspectorProps) {
  useLang();
  const [tab, setTab] = useState<'links' | 'outline'>('links');
  const hosts = useStore((s) => s.hosts);
  const sessionsByHost = useStore((s) => s.sessions);

  const knownHost = (id: string) => hosts.some((h) => h.config.id === id);

  const resolveSession = (link: NoteSessionLink): { localHostId: string | null; session?: SessionInfo } => {
    const localHostId = src ? mapHost(src, link.hostId, knownHost) : link.hostId;
    if (!localHostId) return { localHostId: null };
    const found = (sessionsByHost[localHostId] ?? []).find((s) => s.id === link.sessionId);
    return { localHostId, session: found };
  };

  return (
    <aside className="note-inspector" style={width ? { width } : undefined}>
      <div className="ni-tabs">
        <button className={`ni-tab ${tab === 'links' ? 'active' : ''}`} onClick={() => setTab('links')}>
          <Icon name="link" size={13} />
          <span>{t('inspector')}</span>
        </button>
        <button className={`ni-tab ${tab === 'outline' ? 'active' : ''}`} onClick={() => setTab('outline')}>
          <Icon name="outline" size={13} />
          <span>{t('outline')}</span>
          {detail.outline.length > 0 && <span className="ni-cnt">{detail.outline.length}</span>}
        </button>
      </div>

      <div className="ni-body">
        {tab === 'links' ? (
          <>
            <section className="ni-sec">
              <div className="ni-sec-hd">
                <span>
                  {t('linkedSessions')} ({detail.meta.sessions.length})
                </span>
                <button className="btn ghost xs" onClick={onNewLinkedSession}>
                  <Icon name="plus" size={11} /> {t('newLinkedSession')}
                </button>
              </div>
              {detail.meta.sessions.length === 0 ? (
                <p className="ni-empty">{t('noLinkedSessions')}</p>
              ) : (
                <div className="ni-cards">
                  {detail.meta.sessions.map((link) => {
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
                      key={`${bl.sourcePath}:${bl.line}:${i}`}
                      className="ni-bl-card"
                      onClick={() => onOpenNote(bl.sourcePath, bl.line)}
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
                      key={`${ol.target}:${i}`}
                      className={`ni-out-pill ${ol.resolvedPath ? 'resolved' : 'unresolved'}`}
                      onClick={() => (ol.resolvedPath ? onOpenNote(ol.resolvedPath) : onOpenWikilink(ol.target))}
                    >
                      {`[[${ol.alias ?? ol.target}]]`}
                    </button>
                  ))}
                </div>
              </section>
            )}
          </>
        ) : (
          <section className="ni-sec">
            {detail.outline.length === 0 ? (
              <p className="ni-empty">{t('noOutline')}</p>
            ) : (
              <div className="ni-outline">
                {detail.outline.map((h, i) => (
                  <button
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
        )}
      </div>
    </aside>
  );
}
