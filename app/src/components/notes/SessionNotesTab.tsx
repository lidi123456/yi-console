// Session Notes Drawer / Tab: inspect linked notes right inside a Session, toggle acceptance checkboxes,
// change task status, cite excerpts in chat, or create/link a note without leaving the conversation.

import { useCallback, useEffect, useState } from 'react';
import { unmapHost } from '../../bots';
import { addContextRefToChat } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import {
  effectiveNotesSrc,
  ensureSessionNotesMcp,
  notesCall,
  openQuickCapture,
  useNotesState,
  type NoteDetail,
  type NoteMeta,
  type NoteSessionLink,
  type NoteStatus,
  type NotesListResult,
} from '../../notes';
import { errorToast, getState, navigate, toast } from '../../store';
import { Icon } from '../Icon';
import { openMenu } from '../Overlay';

const t = getT('notes');

interface LinkedEntry {
  link: NoteSessionLink;
  note: NoteMeta | null;
}

export interface SessionNotesTabProps {
  hostId: string;
  sessionId: string;
  projectName?: string;
}

export function SessionNotesTab({ hostId, sessionId, projectName }: SessionNotesTabProps) {
  useLang();
  const ns = useNotesState((s) => s);
  const src = effectiveNotesSrc() ?? '';
  const desktopHost = src ? unmapHost(src, hostId) ?? hostId : hostId;

  const [items, setItems] = useState<LinkedEntry[]>([]);
  const [activeDetail, setActiveDetail] = useState<NoteDetail | null>(null);
  const [loading, setLoading] = useState(false);

  const loadLinks = useCallback(async () => {
    if (!ns.bootstrap) return;
    setLoading(true);
    try {
      const res = await notesCall<{ items: LinkedEntry[] }>('notes.links.list', {
        hostId: desktopHost,
        sessionId,
      });
      setItems(res.items ?? []);
      const firstValid = (res.items ?? []).find((x) => x.note);
      if (firstValid && (!activeDetail || !res.items.some((x) => x.link.relPath === activeDetail.meta.path))) {
        const d = await notesCall<NoteDetail>('notes.get', {
          vaultId: firstValid.link.vaultId,
          path: firstValid.link.relPath,
        });
        setActiveDetail(d);
      } else if (activeDetail) {
        const refreshed = await notesCall<NoteDetail>('notes.get', {
          vaultId: activeDetail.meta.vaultId,
          path: activeDetail.meta.path,
        }).catch(() => null);
        setActiveDetail(refreshed);
      }
    } catch {
      setItems([]);
    } finally {
      setLoading(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ns.bootstrap, desktopHost, sessionId, ns.version]);

  useEffect(() => {
    void loadLinks();
  }, [loadLinks]);

  const openLinkExisting = async (e: React.MouseEvent) => {
    if (!ns.bootstrap) return;
    try {
      const res = await notesCall<NotesListResult>('notes.list', {
        vaultId: ns.bootstrap.activeVaultId,
        sort: 'updated',
      });
      openMenu(
        e,
        res.notes.slice(0, 12).map((n) => ({
          label: n.title,
          icon: 'note',
          run: async () => {
            await notesCall('notes.links.add', {
              vaultId: n.vaultId,
              path: n.path,
              hostId: desktopHost,
              sessionId,
              role: 'ref',
            });
            void loadLinks();
          },
        })),
      );
    } catch (err) {
      errorToast(err);
    }
  };

  if (!ns.bootstrap) {
    return (
      <div className="sn-empty">
        <Icon name="note" size={22} />
        <p>{t('offlineTitle')}</p>
      </div>
    );
  }

  // Extract checkbox lines from activeDetail for interactive acceptance checklist
  const checkboxes: { line: number; checked: boolean; text: string }[] = [];
  if (activeDetail) {
    const bodyLines = activeDetail.body.split(/\r?\n/);
    let inFence = false;
    for (let i = 0; i < bodyLines.length; i++) {
      if (/^\s*(`{3,}|~{3,})/.test(bodyLines[i])) {
        inFence = !inFence;
        continue;
      }
      if (inFence) continue;
      const m = /^\s*(?:[-*+]|\d+[.)])\s+\[([ xX])\]\s*(.*)$/.exec(bodyLines[i]);
      if (m) {
        checkboxes.push({
          line: activeDetail.frontmatterLines + i + 1,
          checked: m[1] === 'x' || m[1] === 'X',
          text: m[2],
        });
      }
    }
  }

  return (
    <div className="session-notes-tab">
      <div className="sn-top">
        <button className="btn soft xs" onClick={(e) => void openLinkExisting(e)}>
          <Icon name="link" size={12} /> {t('sessionNotesLink')}
        </button>
        <button
          className="btn primary xs"
          onClick={() =>
            openQuickCapture({
              project: projectName,
              asTodo: true,
              linkHostId: desktopHost,
              linkSessionId: sessionId,
            })
          }
        >
          <Icon name="plus" size={12} /> {t('sessionNotesNew')}
        </button>
      </div>

      {items.length === 0 && !loading ? (
        <div className="sn-empty">
          <Icon name="note" size={24} />
          <p>{t('sessionNotesEmpty')}</p>
        </div>
      ) : (
        <>
          {items.length > 1 && (
            <div className="sn-pills">
              {items.map((it) => (
                <button
                  key={it.link.id}
                  className={`sn-pill ${activeDetail?.meta.path === it.link.relPath ? 'active' : ''}`}
                  onClick={async () => {
                    const d = await notesCall<NoteDetail>('notes.get', {
                      vaultId: it.link.vaultId,
                      path: it.link.relPath,
                    }).catch(() => null);
                    if (d) setActiveDetail(d);
                  }}
                >
                  <Icon name="note" size={11} />
                  <span className="truncate">{it.note?.title ?? it.link.relPath}</span>
                </button>
              ))}
            </div>
          )}

          {activeDetail && (
            <div className="sn-body">
              <div className="sn-head">
                <h4 className="sn-title">{activeDetail.meta.title}</h4>
                <div className="sn-meta-row">
                  <select
                    className="np-select xs"
                    value={activeDetail.meta.status ?? ''}
                    onChange={async (e) => {
                      const val = (e.target.value || null) as NoteStatus | null;
                      const res = await notesCall<{ note: NoteDetail }>('notes.save', {
                        vaultId: activeDetail.meta.vaultId,
                        path: activeDetail.meta.path,
                        properties: { status: val },
                      }).catch((err) => {
                        errorToast(err);
                        return null;
                      });
                      if (res) setActiveDetail(res.note);
                    }}
                  >
                    <option value="">{t('statusNone')}</option>
                    <option value="todo">{t('statusTodo')}</option>
                    <option value="in_progress">{t('statusInProgress')}</option>
                    <option value="in_review">{t('statusInReview')}</option>
                    <option value="done">{t('statusDone')}</option>
                  </select>
                  {activeDetail.meta.checksTotal > 0 && (
                    <span className="nl-checks">
                      {t('checksProgress', {
                        done: activeDetail.meta.checksDone,
                        total: activeDetail.meta.checksTotal,
                      })}
                    </span>
                  )}
                </div>
              </div>

              {checkboxes.length > 0 && (
                <div className="sn-checks">
                  {checkboxes.map((cb) => (
                    <label key={cb.line} className={`sn-chk-row ${cb.checked ? 'done' : ''}`}>
                      <input
                        type="checkbox"
                        checked={cb.checked}
                        onChange={async (e) => {
                          const res = await notesCall<{ note: NoteDetail }>('notes.toggleCheck', {
                            vaultId: activeDetail.meta.vaultId,
                            path: activeDetail.meta.path,
                            line: cb.line,
                            checked: e.target.checked,
                          }).catch((err) => {
                            errorToast(err);
                            return null;
                          });
                          if (res) setActiveDetail(res.note);
                        }}
                      />
                      <span>{cb.text}</span>
                    </label>
                  ))}
                </div>
              )}

              <div className="sn-preview">{activeDetail.body}</div>

              <div className="sn-foot">
                <button
                  className="btn soft xs"
                  onClick={() =>
                    navigate({
                      kind: 'notes',
                      vaultId: activeDetail.meta.vaultId,
                      path: activeDetail.meta.path,
                    })
                  }
                >
                  {t('openFullNote')}
                </button>
                <button
                  className="btn primary xs"
                  onClick={() => {
                    addContextRefToChat(sessionId, {
                      kind: 'note',
                      path: activeDetail.meta.path,
                      label: activeDetail.meta.title,
                      fromLine: 1,
                      toLine: Math.max(1, activeDetail.body.split('\n').length),
                      content: activeDetail.body,
                      vaultId: activeDetail.meta.vaultId,
                    });
                    const sess = getState().sessions[hostId]?.find((s) => s.id === sessionId);
                    if (sess) void ensureSessionNotesMcp(hostId, sess, { onCite: true });
                    toast(t('insertIntoChat'));
                  }}
                >
                  <Icon name="send" size={11} /> {t('insertIntoChat')}
                </button>
              </div>
            </div>
          )}
        </>
      )}
    </div>
  );
}
