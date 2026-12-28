// Obsidian-style live ` ```query ` embedded search block rendered with minimal 2px left accent bar.
// Re-evaluates dynamically via `notes.search` on vault changes (stale-while-revalidate, no flicker)
// and lets users click any matched note or line to jump directly into the source note.

import { NodeViewWrapper, type NodeViewProps } from '@tiptap/react';
import { useContext, useEffect, useRef, useState } from 'react';
import { writeClipboard } from '../../../clipboard';
import { formatErrorDetail, getT, useLang } from '../../../i18n';
import { isImeComposing } from '../../../keyboard';
import { notesCall, useNotesState, type SearchHit, type SearchLineMatch, type SearchResponse } from '../../../notes';
import { errorToast, toast } from '../../../store';
import { Icon } from '../../Icon';
import { makePdfTabPath } from '../noteWorkspace';
import { RichEditorCtx } from './types';

const t = getT('notes');
const QUERY_FENCE_LABEL = 'query';

/** Render `text` with exact UTF-16 code-unit highlight spans `[start, end]`. */
export function renderUtf16Highlight(text: string, ranges?: [number, number][]) {
  if (!ranges || ranges.length === 0) return text;
  const parts: Array<{ s: string; hit: boolean }> = [];
  let cursor = 0;
  for (const [rawStart, rawEnd] of ranges) {
    const start = Math.max(cursor, Math.min(text.length, rawStart));
    const end = Math.max(start, Math.min(text.length, rawEnd));
    if (start > cursor) parts.push({ s: text.slice(cursor, start), hit: false });
    if (end > start) parts.push({ s: text.slice(start, end), hit: true });
    cursor = end;
  }
  if (cursor < text.length) parts.push({ s: text.slice(cursor), hit: false });
  return parts.map((p, i) =>
    p.hit ? (
      <mark key={i} className="nl-search-hit">
        {p.s}
      </mark>
    ) : (
      <span key={i}>{p.s}</span>
    ),
  );
}

export function formatSearchLineBadge(m: SearchLineMatch): string {
  if (typeof m.page === 'number') return `p.${m.page}`;
  if (typeof m.cellIndex === 'number') return `C${m.cellIndex + 1}:L${m.cellLine ?? 1}`;
  return `L${m.line}`;
}

export function QueryBlockNodeView({ node, updateAttributes, deleteNode, selected }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const version = useNotesState((s) => s.version);
  const rawQuery = String(node.attrs.query ?? '').trim();

  const [hits, setHits] = useState<SearchHit[]>([]);
  const [totalNotes, setTotalNotes] = useState(0);
  const [totalMatches, setTotalMatches] = useState(0);
  const [queryErrorRaw, setQueryErrorRaw] = useState<{
    message?: string;
    detail?: SearchResponse['errorDetail'];
  } | null>(null);
  const queryError = queryErrorRaw
    ? formatErrorDetail(queryErrorRaw.detail, queryErrorRaw.message ?? '') || null
    : null;
  const [loading, setLoading] = useState(Boolean(rawQuery));
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(rawQuery);
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});
  const loadedKeyRef = useRef('');

  useEffect(() => {
    if (!rawQuery) {
      loadedKeyRef.current = '';
      setHits([]);
      setTotalNotes(0);
      setTotalMatches(0);
      setQueryErrorRaw(null);
      setLoading(false);
      return;
    }
    let alive = true;
    const reqKey = `${ctx.notesSrc ?? ''}\0${ctx.vaultId}\0${rawQuery}`;
    if (loadedKeyRef.current !== reqKey) {
      setLoading(true);
    }
    void notesCall<SearchResponse>(
      'notes.search',
      { vaultId: ctx.vaultId, query: rawQuery, limit: 30 },
      ctx.notesSrc,
    )
      .then((res) => {
        if (!alive) return;
        loadedKeyRef.current = reqKey;
        setHits(res.hits ?? []);
        setTotalNotes(res.totalNotes ?? res.hits?.length ?? 0);
        setTotalMatches(res.totalMatches ?? 0);
        setQueryErrorRaw(
          res.errorDetail || res.error ? { detail: res.errorDetail, message: res.error } : null,
        );
        setLoading(false);
      })
      .catch(() => {
        if (!alive) return;
        loadedKeyRef.current = '';
        setHits([]);
        setTotalNotes(0);
        setTotalMatches(0);
        setQueryErrorRaw(null);
        setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [ctx.vaultId, ctx.notesSrc, rawQuery, version]);

  const commitEdit = () => {
    const next = draft.trim();
    setEditing(false);
    if (next !== rawQuery) {
      updateAttributes({ query: next });
    }
  };

  const openHit = (path: string, opts?: { newTab?: boolean; jumpLine?: number }) => {
    if (ctx.onOpenNoteAtLine) {
      ctx.onOpenNoteAtLine(path, opts);
    } else {
      ctx.onOpenWikilink(path.replace(/\.md$/i, ''), { newTab: opts?.newTab });
    }
  };

  const copyResults = () => {
    const lines = hits.map((h) => `- [[${h.meta.title}]]`);
    void writeClipboard(lines.join('\n')).then(() => toast(t('searchExportCopied')), errorToast);
  };

  return (
    <NodeViewWrapper
      className={`nw-block-wrap nw-embed-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`}
      contentEditable={false}
    >
      <div className="nw-embed-card nw-query-block">
        <div
          className="nw-embed-acts"
          onMouseDown={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
        >
          {hits.length > 0 && (
            <button
              type="button"
              className="nw-embed-act-btn"
              title={t('searchExportLinks')}
              aria-label={t('searchExportLinks')}
              onClick={(e) => {
                e.stopPropagation();
                copyResults();
              }}
            >
              <Icon name="copy" size={11} />
            </button>
          )}
          {!ctx.readOnly && (
            <>
              <button
                type="button"
                className="nw-embed-act-btn"
                title={t('editSource')}
                aria-label={t('editSource')}
                onClick={(e) => {
                  e.stopPropagation();
                  setDraft(rawQuery);
                  setEditing((v) => !v);
                }}
              >
                <Icon name="edit" size={11} />
              </button>
              <button
                type="button"
                className="nw-embed-act-btn danger"
                title={t('deleteBlock')}
                aria-label={t('deleteBlock')}
                onClick={(e) => {
                  e.stopPropagation();
                  deleteNode();
                }}
              >
                <Icon name="trash" size={11} />
              </button>
            </>
          )}
        </div>

        <div className="nw-query-hd">
          <Icon name="search" size={12} />
          <span className="nw-query-badge mono">{QUERY_FENCE_LABEL}</span>
          <span className="nw-query-expr mono truncate" title={rawQuery}>
            {rawQuery || t('queryBlockEmpty')}
          </span>
          {!loading && !queryError && rawQuery && (
            <span className="nw-query-cnt">
              {t('searchSummaryMatches', { notes: totalNotes, matches: totalMatches })}
            </span>
          )}
        </div>

        {editing && !ctx.readOnly ? (
          <div className="nw-query-edit">
            <textarea
              autoFocus
              rows={2}
              className="nw-query-textarea mono"
              value={draft}
              placeholder={t('queryBlockPlaceholder')}
              onChange={(e) => setDraft(e.target.value)}
              onBlur={commitEdit}
              onKeyDown={(e) => {
                if (isImeComposing(e)) return;
                if (e.key === 'Enter' && (e.metaKey || e.ctrlKey || !e.shiftKey)) {
                  e.preventDefault();
                  commitEdit();
                } else if (e.key === 'Escape') {
                  e.preventDefault();
                  setEditing(false);
                }
              }}
            />
          </div>
        ) : queryError ? (
          <div className="nw-query-err">{queryError}</div>
        ) : loading ? (
          <div className="nw-embed-state">{t('queryBlockLoading')}</div>
        ) : !rawQuery ? (
          <div className="nw-embed-state">{t('queryBlockEmpty')}</div>
        ) : hits.length === 0 ? (
          <div className="nw-embed-state">{t('queryBlockNoResults')}</div>
        ) : (
          <div className="nw-query-list">
            {hits.map((h) => {
              const isCol = Boolean(collapsed[h.meta.path]);
              const lineMatches = h.matches ?? [];
              const isPdf = h.meta.docKind === 'pdf';
              const targetPath = isPdf ? makePdfTabPath(h.meta.path) : h.meta.path;
              return (
                <div key={h.meta.path} className="nw-query-group">
                  <div className="nw-query-group-hd">
                    {lineMatches.length > 0 && (
                      <button
                        type="button"
                        className="nw-query-chev"
                        onClick={() => setCollapsed((cur) => ({ ...cur, [h.meta.path]: !cur[h.meta.path] }))}
                        aria-expanded={!isCol}
                      >
                        <Icon name={isCol ? 'chevron' : 'down'} size={10} />
                      </button>
                    )}
                    <button
                      type="button"
                      className="nw-query-note-btn truncate"
                      onClick={(e) => {
                        openHit(targetPath, {
                          newTab: isPdf || e.metaKey || e.ctrlKey,
                          jumpLine: lineMatches[0]?.line ?? (isPdf ? 1 : undefined),
                        });
                      }}
                    >
                      <span className="truncate">{h.meta.title}</span>
                      {h.meta.folder && <span className="nw-query-folder truncate">{h.meta.folder}</span>}
                    </button>
                    {(h.matchCount ?? lineMatches.length) > 0 && (
                      <span className="nw-query-hit-cnt">{h.matchCount ?? lineMatches.length}</span>
                    )}
                  </div>
                  {!isCol && lineMatches.length > 0 && (
                    <div className="nw-query-lines">
                      {lineMatches.slice(0, 6).map((m, i) => (
                        <button
                          key={`${h.meta.path}:${m.line}:${i}`}
                          type="button"
                          className="nw-query-line-row"
                          onClick={(e) => {
                            openHit(targetPath, {
                              newTab: isPdf || e.metaKey || e.ctrlKey,
                              jumpLine: m.line,
                            });
                          }}
                        >
                          <span className="nw-query-ln mono">{formatSearchLineBadge(m)}</span>
                          <span className="nw-query-line-txt truncate">{renderUtf16Highlight(m.text, m.ranges)}</span>
                        </button>
                      ))}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </div>
    </NodeViewWrapper>
  );
}
