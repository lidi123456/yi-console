// Notion/Obsidian-style smart collapsible YAML Frontmatter properties panel.
// Default collapsed state shows a compact 1-line summary strip (only filled pills + subtle `+ Properties` trigger)
// so pure notes start prose immediately below the title; clicking any pill or trigger expands the borderless form
// with inline custom property editing (no modal prompts) and vault-wide tag autocomplete.

import { useEffect, useMemo, useState, type ReactNode } from 'react';
import { getT, useLang } from '../../i18n';
import { isImeComposing } from '../../keyboard';
import type { NoteMeta, NotePriority, NoteStatus, TagCount } from '../../notes';
import { Icon } from '../Icon';

const t = getT('notes');

const BUILTIN_KEYS = new Set(['status', 'priority', 'project', 'due', 'pinned', 'tags', 'tag', 'title', 'created', 'updated']);

export interface PropertiesPanelProps {
  meta: NoteMeta;
  properties: Record<string, unknown>;
  allTags?: TagCount[];
  readOnly?: boolean;
  onPatch: (patch: Record<string, unknown>) => void;
}

const STATUS_DOT: Record<string, string> = {
  todo: 'dot-todo',
  in_progress: 'dot-progress',
  in_review: 'dot-review',
  done: 'dot-done',
  archived: 'dot-archived',
};

export function statusLabel(status?: string): string {
  switch (status) {
    case 'todo':
      return t('statusTodo');
    case 'in_progress':
      return t('statusInProgress');
    case 'in_review':
      return t('statusInReview');
    case 'done':
      return t('statusDone');
    case 'archived':
      return t('statusArchived');
    default:
      return t('statusNone');
  }
}

export function priorityLabel(priority?: string): string {
  switch (priority) {
    case 'high':
      return t('priorityHigh');
    case 'medium':
      return t('priorityMedium');
    case 'low':
      return t('priorityLow');
    default:
      return t('priorityNone');
  }
}

function extractFrontmatterTags(properties: Record<string, unknown>): string[] {
  const out: string[] = [];
  const push = (s: string) => {
    for (const part of s.split(/[,\s]+/)) {
      const clean = part.trim().replace(/^#/, '');
      if (clean && !out.includes(clean)) out.push(clean);
    }
  };
  for (const raw of [properties.tags, properties.tag]) {
    if (Array.isArray(raw)) {
      for (const v of raw) {
        if (typeof v === 'string') push(v);
      }
    } else if (typeof raw === 'string') {
      push(raw);
    }
  }
  return out;
}

export function PropertiesPanel({ meta, properties, allTags = [], readOnly = false, onPatch }: PropertiesPanelProps) {
  useLang();
  const [expanded, setExpanded] = useState(false);
  const [tagDraft, setTagDraft] = useState('');
  const [addingTag, setAddingTag] = useState(false);
  const [tagSugIdx, setTagSugIdx] = useState(0);
  const [projectDraft, setProjectDraft] = useState<string | null>(null);
  const [editingCustomKey, setEditingCustomKey] = useState<string | null>(null);
  const [editingCustomVal, setEditingCustomVal] = useState('');
  const [editingCustomOrig, setEditingCustomOrig] = useState('');
  const [addingCustom, setAddingCustom] = useState(false);
  const [newPropKey, setNewPropKey] = useState('');
  const [newPropVal, setNewPropVal] = useState('');

  // Reset transient drafts and collapse back to the airy summary strip when switching notes
  useEffect(() => {
    setExpanded(false);
    setProjectDraft(null);
    setTagDraft('');
    setAddingTag(false);
    setTagSugIdx(0);
    setEditingCustomKey(null);
    setEditingCustomVal('');
    setEditingCustomOrig('');
    setAddingCustom(false);
    setNewPropKey('');
    setNewPropVal('');
  }, [meta.vaultId, meta.path]);

  const fmTags = useMemo(() => extractFrontmatterTags(properties), [properties]);
  const inlineTags = useMemo(() => {
    const fmSet = new Set(fmTags);
    return meta.tags.filter((tg) => !fmSet.has(tg));
  }, [fmTags, meta.tags]);

  const tagSuggestions = useMemo(() => {
    if (!addingTag) return [];
    const q = tagDraft.trim().replace(/^#/, '').toLowerCase();
    const existing = new Set(fmTags.map((x) => x.toLowerCase()));
    return allTags
      .filter((tg) => !existing.has(tg.tag.toLowerCase()) && (!q || tg.tag.toLowerCase().includes(q)))
      .slice(0, 8);
  }, [addingTag, tagDraft, fmTags, allTags]);

  useEffect(() => {
    setTagSugIdx(0);
  }, [tagDraft, addingTag]);

  const customEntries = Object.entries(properties).filter(([k]) => !BUILTIN_KEYS.has(k.toLowerCase()));

  const commitTag = (override?: string) => {
    const clean = (override ?? tagDraft).trim().replace(/^#/, '');
    setTagDraft('');
    setAddingTag(false);
    setTagSugIdx(0);
    if (!clean) return;
    const next = Array.from(new Set([...fmTags, clean]));
    const patch: Record<string, unknown> = { tags: next };
    if ('tag' in properties) patch.tag = null;
    onPatch(patch);
  };

  const removeTag = (tag: string) => {
    const next = fmTags.filter((x) => x !== tag);
    const patch: Record<string, unknown> = { tags: next.length ? next : null };
    if ('tag' in properties) patch.tag = null;
    onPatch(patch);
  };

  const commitCustomEdit = (key: string) => {
    const trimmed = editingCustomVal.trim();
    const unchanged = trimmed === editingCustomOrig.trim();
    setEditingCustomKey(null);
    setEditingCustomVal('');
    setEditingCustomOrig('');
    if (unchanged) return;
    onPatch({ [key]: trimmed || null });
  };

  const commitNewCustomProp = () => {
    const k = newPropKey.trim();
    const v = newPropVal.trim();
    setAddingCustom(false);
    setNewPropKey('');
    setNewPropVal('');
    if (!k) return;
    onPatch({ [k]: v || '' });
  };

  const statusDotCls = meta.status ? STATUS_DOT[meta.status] ?? 'dot-todo' : 'dot-none';
  const allSummaryTags = useMemo(() => [...fmTags, ...inlineTags], [fmTags, inlineTags]);
  const hasAnyFilled = Boolean(
    meta.status || meta.priority || meta.project || meta.due || allSummaryTags.length > 0 || customEntries.length > 0,
  );

  const showExpanded = !readOnly && expanded;

  const renderPill = (
    key: string,
    cls: string,
    content: ReactNode,
  ) =>
    readOnly ? (
      <span key={key} className={`${cls} is-readonly`}>
        {content}
      </span>
    ) : (
      <button key={key} type="button" className={cls} onClick={() => setExpanded(true)}>
        {content}
      </button>
    );

  return (
    <div className={`notes-props ${showExpanded ? 'is-expanded' : 'is-collapsed'}${readOnly ? ' is-readonly' : ''}`}>
      {!showExpanded ? (
        <div className="np-summary-strip">
          {meta.status &&
            renderPill(
              'status',
              'np-sum-pill np-sum-status',
              <>
                <span className={`note-dot ${statusDotCls}`} />
                <span>{statusLabel(meta.status)}</span>
              </>,
            )}
          {meta.priority &&
            renderPill(
              'priority',
              `np-sum-pill prio-${meta.priority}`,
              meta.priority === 'high' ? `↑ ${priorityLabel(meta.priority)}` : priorityLabel(meta.priority),
            )}
          {meta.project &&
            renderPill(
              'project',
              'np-sum-pill',
              <>
                <Icon name="folder" size={11} />
                <span>{meta.project}</span>
              </>,
            )}
          {meta.due &&
            renderPill(
              'due',
              'np-sum-pill',
              <>
                <Icon name="calendar" size={11} />
                <span>{meta.due}</span>
              </>,
            )}
          {allSummaryTags.slice(0, 5).map((tag) =>
            renderPill(`tag-${tag}`, 'np-sum-pill np-sum-tag', `#${tag}`),
          )}
          {allSummaryTags.length > 5 &&
            renderPill('tag-more', 'np-sum-pill np-sum-tag', `+${allSummaryTags.length - 5}`)}
          {customEntries.slice(0, 2).map(([k, v]) =>
            renderPill(
              `custom-${k}`,
              'np-sum-pill',
              <>
                <span className="np-sum-k">{`${k}:`}</span>
                <span>{Array.isArray(v) ? v.join(', ') : String(v ?? '')}</span>
              </>,
            ),
          )}
          {!readOnly && (
            <button
              type="button"
              className="np-expand-btn"
              onClick={() => setExpanded(true)}
              aria-expanded={false}
            >
              <Icon name="plus" size={11} />
              <span>{hasAnyFilled ? t('propsTrigger') : t('addProperty')}</span>
              {hasAnyFilled && <Icon name="down" size={11} />}
            </button>
          )}
        </div>
      ) : (
        <div className="notes-props-rows">
          <div className="np-row">
            <div className="np-key">
              <Icon name="clock" size={13} />
              <span>{t('propStatus')}</span>
            </div>
            <div className="np-val">
              <span className={`note-dot ${statusDotCls}`} />
              <select
                className="np-bare-select"
                aria-label={t('propStatus')}
                value={meta.status ?? ''}
                onChange={(e) => onPatch({ status: (e.target.value as NoteStatus) || null })}
              >
                <option value="">{t('statusNone')}</option>
                <option value="todo">{t('statusTodo')}</option>
                <option value="in_progress">{t('statusInProgress')}</option>
                <option value="in_review">{t('statusInReview')}</option>
                <option value="done">{t('statusDone')}</option>
                <option value="archived">{t('statusArchived')}</option>
              </select>
            </div>
          </div>

          <div className="np-row">
            <div className="np-key">
              <Icon name="target" size={13} />
              <span>{t('propPriority')}</span>
            </div>
            <div className="np-val">
              <select
                className={`np-bare-select ${meta.priority ? `prio-${meta.priority}` : 'is-empty'}`}
                aria-label={t('propPriority')}
                value={meta.priority ?? ''}
                onChange={(e) => onPatch({ priority: (e.target.value as NotePriority) || null })}
              >
                <option value="">{t('priorityNone')}</option>
                <option value="low">{t('priorityLow')}</option>
                <option value="medium">{t('priorityMedium')}</option>
                <option value="high">{t('priorityHigh')}</option>
              </select>
            </div>
          </div>

          <div className="np-row">
            <div className="np-key">
              <Icon name="folder" size={13} />
              <span>{t('propProject')}</span>
            </div>
            <div className="np-val">
              <input
                className="np-bare-input"
                aria-label={t('propProject')}
                value={projectDraft ?? meta.project ?? ''}
                placeholder={t('projectPlaceholder')}
                onChange={(e) => setProjectDraft(e.target.value)}
                onBlur={() => {
                  if (projectDraft !== null) {
                    const trimmed = projectDraft.trim();
                    if (trimmed !== (meta.project ?? '')) {
                      onPatch({ project: trimmed || null });
                    }
                    setProjectDraft(null);
                  }
                }}
                onKeyDown={(e) => {
                  if (isImeComposing(e)) return;
                  if (e.key === 'Enter') (e.target as HTMLInputElement).blur();
                }}
              />
            </div>
          </div>

          <div className="np-row">
            <div className="np-key">
              <Icon name="calendar" size={13} />
              <span>{t('propDue')}</span>
            </div>
            <div className="np-val">
              <input
                type="date"
                className={`np-bare-input np-bare-date ${meta.due ? '' : 'is-empty'}`}
                aria-label={t('propDue')}
                value={meta.due ?? ''}
                onChange={(e) => onPatch({ due: e.target.value || null })}
              />
            </div>
          </div>

          <div className="np-row">
            <div className="np-key">
              <Icon name="tag" size={13} />
              <span>{t('propTags')}</span>
            </div>
            <div className="np-val np-tags-val">
              {fmTags.map((tag) => (
                <span key={`fm-${tag}`} className="np-plain-tag">
                  <span>{`#${tag}`}</span>
                  <button
                    type="button"
                    className="np-tag-x"
                    onClick={() => removeTag(tag)}
                    aria-label={t('close')}
                  >
                    <Icon name="x" size={10} />
                  </button>
                </span>
              ))}
              {inlineTags.map((tag) => (
                <span key={`in-${tag}`} className="np-plain-tag np-inline-tag" title={t('inlineTagHint')}>
                  <span>{`#${tag}`}</span>
                </span>
              ))}
              {addingTag ? (
                <div className="np-tag-ac-wrap">
                  <input
                    autoFocus
                    className="np-tag-in"
                    value={tagDraft}
                    placeholder={t('addTagPlaceholder')}
                    onChange={(e) => setTagDraft(e.target.value)}
                    onBlur={() => commitTag()}
                    onKeyDown={(e) => {
                      if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                      if (e.key === 'ArrowDown' && tagSuggestions.length > 0) {
                        e.preventDefault();
                        setTagSugIdx((i) => (i + 1) % tagSuggestions.length);
                      } else if (e.key === 'ArrowUp' && tagSuggestions.length > 0) {
                        e.preventDefault();
                        setTagSugIdx((i) => (i - 1 + tagSuggestions.length) % tagSuggestions.length);
                      } else if (e.key === 'Tab' && tagSuggestions.length > 0) {
                        e.preventDefault();
                        commitTag(tagSuggestions[tagSugIdx]?.tag);
                      } else if (e.key === 'Enter') {
                        e.preventDefault();
                        const exact = tagDraft.trim().replace(/^#/, '');
                        if (!exact && tagSuggestions[tagSugIdx]) {
                          commitTag(tagSuggestions[tagSugIdx].tag);
                        } else if (
                          tagSuggestions[tagSugIdx] &&
                          tagSuggestions[tagSugIdx].tag.toLowerCase().startsWith(exact.toLowerCase()) &&
                          tagSugIdx > 0
                        ) {
                          commitTag(tagSuggestions[tagSugIdx].tag);
                        } else {
                          commitTag();
                        }
                      } else if (e.key === 'Escape') {
                        setTagDraft('');
                        setAddingTag(false);
                      }
                    }}
                  />
                  {tagSuggestions.length > 0 && (
                    <div className="np-tag-ac-pop" role="listbox" onMouseDown={(e) => e.preventDefault()}>
                      {tagSuggestions.map((tg, idx) => (
                        <button
                          key={tg.tag}
                          type="button"
                          role="option"
                          aria-selected={idx === tagSugIdx}
                          className={`np-tag-ac-item ${idx === tagSugIdx ? 'sel' : ''}`}
                          onMouseEnter={() => setTagSugIdx(idx)}
                          onClick={() => commitTag(tg.tag)}
                        >
                          <span className="truncate">{`#${tg.tag}`}</span>
                          <span className="np-tag-ac-cnt">{tg.count}</span>
                        </button>
                      ))}
                    </div>
                  )}
                </div>
              ) : (
                <button
                  type="button"
                  className="np-inline-add"
                  onClick={() => setAddingTag(true)}
                >
                  {meta.tags.length === 0 ? t('addTagPlaceholder') : '+'}
                </button>
              )}
            </div>
          </div>

          {customEntries.map(([k, v]) => {
            const curStr = Array.isArray(v) ? v.join(', ') : String(v ?? '');
            const isEditing = editingCustomKey === k;
            return (
              <div className="np-row np-custom-row" key={k}>
                <div className="np-key">
                  <Icon name="list" size={13} />
                  <span className="truncate">{k}</span>
                </div>
                <div className="np-val">
                  {isEditing ? (
                    <input
                      autoFocus
                      className="np-bare-input np-custom-inline-in"
                      value={editingCustomVal}
                      placeholder={t('propValPlaceholder')}
                      onChange={(e) => setEditingCustomVal(e.target.value)}
                      onBlur={() => commitCustomEdit(k)}
                      onKeyDown={(e) => {
                        if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                        if (e.key === 'Enter') {
                          e.preventDefault();
                          commitCustomEdit(k);
                        } else if (e.key === 'Escape') {
                          setEditingCustomKey(null);
                          setEditingCustomVal('');
                          setEditingCustomOrig('');
                        }
                      }}
                    />
                  ) : (
                    <>
                      <button
                        type="button"
                        className="np-custom-plain"
                        onClick={() => {
                          setEditingCustomKey(k);
                          setEditingCustomVal(curStr);
                          setEditingCustomOrig(curStr);
                        }}
                      >
                        {curStr || t('propValPlaceholder')}
                      </button>
                      <button
                        type="button"
                        className="np-custom-del"
                        title={t('removeProperty')}
                        aria-label={t('removeProperty')}
                        onClick={() => onPatch({ [k]: null })}
                      >
                        <Icon name="x" size={11} />
                      </button>
                    </>
                  )}
                </div>
              </div>
            );
          })}

          {addingCustom && (
            <div className="np-row np-add-inline-row">
              <div className="np-key">
                <input
                  autoFocus
                  className="np-inline-key-in"
                  value={newPropKey}
                  placeholder={t('propKeyPlaceholder')}
                  onChange={(e) => setNewPropKey(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                    if (e.key === 'Escape') {
                      setAddingCustom(false);
                      setNewPropKey('');
                      setNewPropVal('');
                    } else if (e.key === 'Enter') {
                      e.preventDefault();
                      commitNewCustomProp();
                    }
                  }}
                />
              </div>
              <div className="np-val">
                <input
                  className="np-bare-input np-custom-inline-in"
                  value={newPropVal}
                  placeholder={t('propValPlaceholder')}
                  onChange={(e) => setNewPropVal(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                    if (e.key === 'Escape') {
                      setAddingCustom(false);
                      setNewPropKey('');
                      setNewPropVal('');
                    } else if (e.key === 'Enter') {
                      e.preventDefault();
                      commitNewCustomProp();
                    }
                  }}
                />
                <button
                  type="button"
                  className="btn soft xs"
                  disabled={!newPropKey.trim()}
                  onClick={commitNewCustomProp}
                >
                  {t('save')}
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  style={{ width: 22, height: 22 }}
                  aria-label={t('cancel')}
                  onClick={() => {
                    setAddingCustom(false);
                    setNewPropKey('');
                    setNewPropVal('');
                  }}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
            </div>
          )}

          <div className="np-foot-row">
            <button type="button" className="np-add-prop-btn" onClick={() => setAddingCustom(true)}>
              <Icon name="plus" size={12} />
              <span>{t('addProperty')}</span>
            </button>
            <button
              type="button"
              className="np-collapse-btn"
              onClick={() => setExpanded(false)}
              aria-expanded={true}
            >
              <span>{t('collapseProps')}</span>
              <Icon name="up" size={11} />
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
