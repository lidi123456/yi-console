// Session Notes Drawer / Tab: inspect linked notes right inside a Session, toggle acceptance checkboxes,
// change task status, preview rich Markdown or Jupyter Notebooks, open on the right split panel,
// cite excerpts in chat, or create/link a note without leaving the conversation.

import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { ImgCtx } from '../../chatImages';
import { addContextRefToChat } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import {
  effectiveNotesSrc,
  ensureSessionNotesMcp,
  loadNoteAssetUrl,
  notesCall,
  openQuickCapture,
  unmapHost,
  useNotesState,
  type NoteDetail,
  type NoteMeta,
  type NoteSessionLink,
  type NoteStatus,
  type NotesListResult,
} from '../../notes';
import { noteTabPath } from '../../noteTabPath';
import { errorToast, getState, navigate, openFileInPanel, toast, useStore } from '../../store';
import { ChatMarkdown } from '../ChatMarkdown';
import { Icon } from '../Icon';
import { parseCanvasJson } from '../canvas/canvasModel';
import { notebookToMarkdown, parseNotebook, type NotebookOutputRef } from '../notebook/nbModel';
import { openMenu } from '../Overlay';
import { capHtmlContextText } from './noteCopilotContext';

const NotebookView = lazy(() => import('../notebook/NotebookView').then((m) => ({ default: m.NotebookView })));
const HtmlArtifactView = lazy(() => import('./HtmlArtifactView').then((m) => ({ default: m.HtmlArtifactView })));

const t = getT('notes');

function isNotebookPath(path: string | undefined): boolean {
  return Boolean(path && /\.ipynb$/i.test(path.trim()));
}

function isHtmlPath(path: string | undefined): boolean {
  return Boolean(path && /\.html?$/i.test(path.trim()));
}

function isCanvasPath(path: string | undefined): boolean {
  return Boolean(path && /\.canvas$/i.test(path.trim()));
}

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
  const hostEntry = useStore((st) => st.hosts.find((h) => h.config.id === hostId));
  const effSrc = effectiveNotesSrc();
  const desktopHost = effSrc ? unmapHost(effSrc, hostId) ?? hostId : hostId;

  const [items, setItems] = useState<LinkedEntry[]>([]);
  const [activeDetail, setActiveDetail] = useState<NoteDetail | null>(null);
  const [loading, setLoading] = useState(false);

  const activeDetailRef = useRef<NoteDetail | null>(null);
  activeDetailRef.current = activeDetail;
  const reqSeqRef = useRef(0);
  const aliveRef = useRef(true);

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const mdCtx = useMemo<ImgCtx>(
    () => ({
      hostId,
      hostName: hostEntry?.config.name || hostId,
      local: hostEntry ? hostEntry.config.kind === 'local' : hostId === 'local',
      cwd: '',
      sessionId,
    }),
    [hostId, hostEntry, sessionId],
  );

  const loadLinks = useCallback(async () => {
    if (!ns.bootstrap) return;
    const seq = ++reqSeqRef.current;
    setLoading(true);
    try {
      const res = await notesCall<{ items: LinkedEntry[] }>('notes.links.list', {
        hostId: desktopHost,
        sessionId,
      });
      if (!aliveRef.current || seq !== reqSeqRef.current) return;
      const list = res.items ?? [];
      setItems(list);
      const cur = activeDetailRef.current;
      const firstValid = list.find((x) => Boolean(x.note));
      const stillLinked = Boolean(
        cur &&
          list.some(
            (x) =>
              Boolean(x.note) &&
              x.link.vaultId === cur.meta.vaultId &&
              x.link.relPath === cur.meta.path,
          ),
      );
      if (firstValid && !stillLinked) {
        const d = await notesCall<NoteDetail>('notes.get', {
          vaultId: firstValid.link.vaultId,
          path: firstValid.link.relPath,
        }).catch(() => null);
        if (!aliveRef.current || seq !== reqSeqRef.current) return;
        activeDetailRef.current = d;
        setActiveDetail(d);
      } else if (cur && stillLinked) {
        const refreshed = await notesCall<NoteDetail>('notes.get', {
          vaultId: cur.meta.vaultId,
          path: cur.meta.path,
        }).catch(() => null);
        if (!aliveRef.current || seq !== reqSeqRef.current) return;
        activeDetailRef.current = refreshed;
        setActiveDetail(refreshed);
      } else if (!firstValid) {
        activeDetailRef.current = null;
        setActiveDetail(null);
      }
    } catch {
      if (!aliveRef.current || seq !== reqSeqRef.current) return;
      setItems([]);
    } finally {
      if (aliveRef.current && seq === reqSeqRef.current) {
        setLoading(false);
      }
    }
  }, [ns.bootstrap, desktopHost, sessionId, ns.version]);

  useEffect(() => {
    void loadLinks();
  }, [loadLinks]);

  const handleSelectLinkedNote = useCallback(async (it: LinkedEntry) => {
    const seq = ++reqSeqRef.current;
    const d = await notesCall<NoteDetail>('notes.get', {
      vaultId: it.link.vaultId,
      path: it.link.relPath,
    }).catch(() => null);
    if (!aliveRef.current || seq !== reqSeqRef.current) return;
    if (d) {
      activeDetailRef.current = d;
      setActiveDetail(d);
    }
  }, []);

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
          icon:
            n.docKind === 'notebook' || isNotebookPath(n.path)
              ? 'book'
              : n.docKind === 'html' || isHtmlPath(n.path)
                ? 'globe'
                : n.docKind === 'canvas' || isCanvasPath(n.path)
                  ? 'layers'
                  : 'note',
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

  const activeVaultId = activeDetail?.meta.vaultId ?? '';
  const activePath = activeDetail?.meta.path ?? '';
  const activeEtag = activeDetail?.meta.etag ?? '';

  const handleLoadNotebookOutput = useCallback(
    async (ref: NotebookOutputRef): Promise<{ value: unknown; mime: string } | null> => {
      if (!activeVaultId || !activePath) return null;
      const res = await notesCall<{ value: unknown; mime: string }>('notes.notebookOutput', {
        vaultId: activeVaultId,
        path: activePath,
        refId: ref.id,
        expectedEtag: activeEtag,
        sha256: ref.sha256,
      });
      return res ? { value: res.value, mime: res.mime } : null;
    },
    [activeVaultId, activePath, activeEtag],
  );

  const handleResolveNotebookImage = useCallback(
    (relPath: string) => {
      if (!activeVaultId || !activePath) return Promise.resolve(null);
      return loadNoteAssetUrl(activeVaultId, relPath, activePath, effSrc ?? undefined);
    },
    [activeVaultId, activePath, effSrc],
  );

  const handleConflictReload = useCallback(() => {
    void loadLinks();
  }, [loadLinks]);

  if (!ns.bootstrap) {
    return (
      <div className="sn-empty">
        <Icon name="note" size={22} />
        <p>{t('offlineTitle')}</p>
      </div>
    );
  }

  const activeIsNotebook = Boolean(
    activeDetail && (activeDetail.meta.docKind === 'notebook' || isNotebookPath(activeDetail.meta.path)),
  );
  const activeIsHtml = Boolean(
    activeDetail && !activeIsNotebook && (activeDetail.meta.docKind === 'html' || isHtmlPath(activeDetail.meta.path)),
  );
  const activeIsCanvas = Boolean(
    activeDetail &&
      !activeIsNotebook &&
      !activeIsHtml &&
      (activeDetail.meta.docKind === 'canvas' || isCanvasPath(activeDetail.meta.path)),
  );

  // Extract checkbox lines from Markdown activeDetail for interactive acceptance checklist
  const checkboxes: { line: number; checked: boolean; text: string }[] = [];
  if (activeDetail && !activeIsNotebook && !activeIsHtml && !activeIsCanvas) {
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

  const handleInsertIntoChat = () => {
    if (!activeDetail) return;
    let content = activeDetail.body || activeDetail.raw;
    if (activeIsNotebook) {
      const parsedNb = parseNotebook(activeDetail.raw);
      if (parsedNb.doc) {
        content = notebookToMarkdown(parsedNb.doc, activeDetail.meta.title);
      }
    } else if (activeIsHtml) {
      content = capHtmlContextText(activeDetail.raw || '');
    } else if (activeIsCanvas) {
      content = (activeDetail.raw || '').slice(0, 24_000);
    }
    addContextRefToChat(sessionId, {
      kind: 'note',
      path: activeDetail.meta.path,
      label: activeDetail.meta.title,
      fromLine: 1,
      toLine: Math.max(1, content.split('\n').length),
      content,
      vaultId: activeDetail.meta.vaultId,
    });
    const sess = getState().sessions[hostId]?.find((s) => s.id === sessionId);
    if (sess) void ensureSessionNotesMcp(hostId, sess, { onCite: true });
    toast(t('insertIntoChat'));
  };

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
              {items.map((it) => {
                const isNb = it.note?.docKind === 'notebook' || isNotebookPath(it.link.relPath);
                const isHtml = !isNb && (it.note?.docKind === 'html' || isHtmlPath(it.link.relPath));
                const isCanvas = !isNb && !isHtml && (it.note?.docKind === 'canvas' || isCanvasPath(it.link.relPath));
                const isActive =
                  activeDetail?.meta.vaultId === it.link.vaultId &&
                  activeDetail?.meta.path === it.link.relPath;
                return (
                  <button
                    key={it.link.id}
                    className={`sn-pill ${isActive ? 'active' : ''}`}
                    onClick={() => void handleSelectLinkedNote(it)}
                  >
                    <Icon name={isNb ? 'book' : isHtml ? 'globe' : isCanvas ? 'layers' : 'note'} size={11} />
                    <span className="truncate">{it.note?.title ?? it.link.relPath}</span>
                  </button>
                );
              })}
            </div>
          )}

          {activeDetail && (
            <div className="sn-body">
              <div className="sn-head">
                <h4 className="sn-title">{activeDetail.meta.title}</h4>
                <div className="sn-meta-row">
                  {!activeIsCanvas && !activeIsHtml && !activeIsNotebook && (
                    <select
                      className="np-select xs"
                      value={activeDetail.meta.status ?? ''}
                      onChange={async (e) => {
                        const targetVault = activeDetail.meta.vaultId;
                        const targetPath = activeDetail.meta.path;
                        const val = (e.target.value || null) as NoteStatus | null;
                        const res = await notesCall<{ note: NoteDetail }>('notes.save', {
                          vaultId: targetVault,
                          path: targetPath,
                          properties: { status: val },
                        }).catch((err) => {
                          errorToast(err);
                          return null;
                        });
                        if (
                          res &&
                          aliveRef.current &&
                          activeDetailRef.current?.meta.vaultId === targetVault &&
                          activeDetailRef.current?.meta.path === targetPath
                        ) {
                          activeDetailRef.current = res.note;
                          setActiveDetail(res.note);
                        }
                      }}
                    >
                      <option value="">{t('statusNone')}</option>
                      <option value="todo">{t('statusTodo')}</option>
                      <option value="in_progress">{t('statusInProgress')}</option>
                      <option value="in_review">{t('statusInReview')}</option>
                      <option value="done">{t('statusDone')}</option>
                    </select>
                  )}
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
                          const targetVault = activeDetail.meta.vaultId;
                          const targetPath = activeDetail.meta.path;
                          const res = await notesCall<{ note: NoteDetail }>('notes.toggleCheck', {
                            vaultId: targetVault,
                            path: targetPath,
                            line: cb.line,
                            checked: e.target.checked,
                          }).catch((err) => {
                            errorToast(err);
                            return null;
                          });
                          if (
                            res &&
                            aliveRef.current &&
                            activeDetailRef.current?.meta.vaultId === targetVault &&
                            activeDetailRef.current?.meta.path === targetPath
                          ) {
                            activeDetailRef.current = res.note;
                            setActiveDetail(res.note);
                          }
                        }}
                      />
                      <span>{cb.text}</span>
                    </label>
                  ))}
                </div>
              )}

              {activeIsNotebook ? (
                <div
                  className="sn-preview sn-preview-nb"
                  style={{
                    whiteSpace: 'normal',
                    padding: 0,
                    height: 300,
                    maxHeight: 320,
                    overflow: 'hidden',
                    display: 'flex',
                    flexDirection: 'column',
                  }}
                >
                  <Suspense fallback={null}>
                  <NotebookView
                    raw={activeDetail.raw}
                    path={activeDetail.meta.path}
                    readOnly
                    compact
                    onLoadOutput={handleLoadNotebookOutput}
                    onConflictReload={handleConflictReload}
                    onResolveImage={handleResolveNotebookImage}
                  />
                  </Suspense>
                </div>
              ) : activeIsHtml ? (
                <div
                  className="sn-preview sn-preview-html"
                  style={{
                    whiteSpace: 'normal',
                    padding: 0,
                    height: 300,
                    maxHeight: 320,
                    overflow: 'hidden',
                    display: 'flex',
                    flexDirection: 'column',
                  }}
                >
                  <Suspense fallback={null}>
                  <HtmlArtifactView
                    raw={activeDetail.raw}
                    path={activeDetail.meta.path}
                    readOnly
                    compact
                    hideStatusBar
                  />
                  </Suspense>
                </div>
              ) : activeIsCanvas ? (
                (() => {
                  const parsedCanvas = parseCanvasJson(activeDetail.raw || '');
                  const cNodes = parsedCanvas.doc.nodes;
                  const cEdges = parsedCanvas.doc.edges;
                  return (
                    <div className="sn-preview sn-preview-canvas">
                      <div className="sn-canvas-summary">
                        <Icon name="layers" size={13} />
                        <span>{t('canvasStats', { nodes: cNodes.length, edges: cEdges.length })}</span>
                      </div>
                      {cNodes.length > 0 ? (
                        <div className="sn-canvas-list">
                          {cNodes.slice(0, 8).map((cn) => {
                            const label =
                              cn.type === 'group'
                                ? cn.label || t('canvasDefaultGroupLabel')
                                : cn.type === 'file'
                                  ? cn.file
                                  : cn.type === 'link'
                                    ? cn.url
                                    : cn.text.split(/\r?\n/).find((l) => l.trim())?.replace(/^#+\s*/, '').trim() ||
                                      t('canvasAddText');
                            const ic =
                              cn.type === 'group'
                                ? 'layers'
                                : cn.type === 'file'
                                  ? 'note'
                                  : cn.type === 'link'
                                    ? 'link'
                                    : 'text';
                            return (
                              <div key={cn.id} className="sn-canvas-item">
                                <Icon name={ic} size={11} />
                                <span className="truncate">{label}</span>
                              </div>
                            );
                          })}
                        </div>
                      ) : (
                        <div className="ncv-card-muted">{t('embedEmpty')}</div>
                      )}
                    </div>
                  );
                })()
              ) : (
                <div className="sn-preview sn-preview-md" style={{ whiteSpace: 'normal' }}>
                  <ChatMarkdown text={activeDetail.body} ctx={mdCtx} embedMode="off" disableFullscreen />
                </div>
              )}

              <div className="sn-foot" style={{ flexWrap: 'wrap' }}>
                <div className="row" style={{ gap: 6, flexWrap: 'wrap' }}>
                  <button
                    type="button"
                    className="btn soft xs"
                    onClick={() =>
                      openFileInPanel(
                        hostId,
                        sessionId,
                        noteTabPath(activeDetail.meta.vaultId, activeDetail.meta.path),
                      )
                    }
                  >
                    <Icon name="panelRight" size={12} /> {t('openInSplit')}
                  </button>
                  <button
                    type="button"
                    className="btn soft xs"
                    onClick={() =>
                      navigate({
                        kind: 'notes',
                        vaultId: activeDetail.meta.vaultId,
                        path: activeDetail.meta.path,
                        src: effectiveNotesSrc() || undefined,
                      })
                    }
                  >
                    <Icon name="external" size={12} /> {t('openFullNote')}
                  </button>
                </div>
                <button
                  type="button"
                  className="btn primary xs"
                  onClick={handleInsertIntoChat}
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
