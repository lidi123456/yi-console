// Notion/Obsidian-style smart collapsible YAML Frontmatter properties panel.
// Default collapsed state shows a compact 1-line summary strip (only filled pills + subtle `+ Properties` trigger)
// so pure notes start prose immediately below the title; clicking any pill or trigger expands the full borderless form.

import { useEffect, useMemo, useState } from 'react';
import { getT, useLang } from '../../i18n';
import type { NoteMeta, NotePriority, NoteStatus } from '../../notes';
import { Icon } from '../Icon';
import { askText } from '../Overlay';

const t = getT('notes');

const BUILTIN_KEYS = new Set(['status', 'priority', 'project', 'due', 'pinned', 'tags', 'title', 'created', 'updated']);

export interface PropertiesPanelProps {
  meta: NoteMeta;
  properties: Record<string, unknown>;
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
  const raw = properties.tags ?? properties.tag;
  const out: string[] = [];
  const push = (s: string) => {
    for (const part of s.split(/[,\s]+/)) {
      const clean = part.trim().replace(/^#/, '');
      if (clean && !out.includes(clean)) out.push(clean);
    }
  };
  if (Array.isArray(raw)) {
    for (const v of raw) {
      if (typeof v === 'string') push(v);
    }
  } else if (typeof raw === 'string') {
    push(raw);
  }
  return out;
}

export function PropertiesPanel({ meta, properties, onPatch }: PropertiesPanelProps) {
  useLang();
  const [expanded, setExpanded] = useState(false);
  const [tagDraft, setTagDraft] = useState('');
  const [addingTag, setAddingTag] = useState(false);
  const [projectDraft, setProjectDraft] = useState<string | null>(null);

  // Reset transient drafts and collapse back to the airy summary strip when switching notes
  useEffect(() => {
    setExpanded(false);
    setProjectDraft(null);
    setTagDraft('');
    setAddingTag(false);
  }, [meta.vaultId, meta.path]);

  const fmTags = useMemo(() => extractFrontmatterTags(properties), [properties]);
  const inlineTags = useMemo(() => {
    const fmSet = new Set(fmTags);
    return meta.tags.filter((tg) => !fmSet.has(tg));
  }, [fmTags, meta.tags]);

  const customEntries = Object.entries(properties).filter(([k]) => !BUILTIN_KEYS.has(k.toLowerCase()));

  const commitTag = () => {
    const clean = tagDraft.trim().replace(/^#/, '');
    setTagDraft('');
    setAddingTag(false);
    if (!clean) return;
    const next = Array.from(new Set([...fmTags, clean]));
    onPatch({ tags: next });
  };

  const removeTag = (tag: string) => {
    const next = fmTags.filter((x) => x !== tag);
    onPatch({ tags: next.length ? next : null });
  };

  const addCustomProp = async () => {
    const key = (await askText({ title: t('addProperty'), placeholder: t('propNamePrompt') }))?.trim();
    if (!key) return;
    const val = await askText({ title: key, placeholder: t('propValuePrompt', { key }) });
    if (val === null) return;
    onPatch({ [key]: val.trim() || null });
  };

  const editCustomProp = async (key: string, current: unknown) => {
    const curStr = Array.isArray(current) ? current.join(', ') : String(current ?? '');
    const val = await askText({ title: key, value: curStr, placeholder: t('propValuePrompt', { key }) });
    if (val === null) return;
    onPatch({ [key]: val.trim() || null });
  };

  const statusDotCls = meta.status ? STATUS_DOT[meta.status] ?? 'dot-todo' : 'dot-none';
  const allSummaryTags = useMemo(() => [...fmTags, ...inlineTags], [fmTags, inlineTags]);
  const hasAnyFilled = Boolean(
    meta.status || meta.priority || meta.project || meta.due || allSummaryTags.length > 0 || customEntries.length > 0,
  );

  return (
    <div className={`notes-props ${expanded ? 'is-expanded' : 'is-collapsed'}`}>
      {!expanded ? (
        <div className="np-summary-strip">
          {meta.status && (
            <button type="button" className="np-sum-pill np-sum-status" onClick={() => setExpanded(true)}>
              <span className={`note-dot ${statusDotCls}`} />
              <span>{statusLabel(meta.status)}</span>
            </button>
          )}
          {meta.priority && (
            <button
              type="button"
              className={`np-sum-pill prio-${meta.priority}`}
              onClick={() => setExpanded(true)}
            >
              {meta.priority === 'high' ? `↑ ${priorityLabel(meta.priority)}` : priorityLabel(meta.priority)}
            </button>
          )}
          {meta.project && (
            <button type="button" className="np-sum-pill" onClick={() => setExpanded(true)}>
              <Icon name="folder" size={11} />
              <span>{meta.project}</span>
            </button>
          )}
          {meta.due && (
            <button type="button" className="np-sum-pill" onClick={() => setExpanded(true)}>
              <Icon name="calendar" size={11} />
              <span>{meta.due}</span>
            </button>
          )}
          {allSummaryTags.slice(0, 5).map((tag) => (
            <button key={tag} type="button" className="np-sum-pill np-sum-tag" onClick={() => setExpanded(true)}>
              {`#${tag}`}
            </button>
          ))}
          {allSummaryTags.length > 5 && (
            <button type="button" className="np-sum-pill np-sum-tag" onClick={() => setExpanded(true)}>
              {`+${allSummaryTags.length - 5}`}
            </button>
          )}
          {customEntries.slice(0, 2).map(([k, v]) => (
            <button key={k} type="button" className="np-sum-pill" onClick={() => setExpanded(true)}>
              <span className="np-sum-k">{`${k}:`}</span>
              <span>{Array.isArray(v) ? v.join(', ') : String(v ?? '')}</span>
            </button>
          ))}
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
        </div>
      ) : (
      /* Notion-style borderless one-property-per-row grid */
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
            <Icon name="spark" size={13} />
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
              <input
                autoFocus
                className="np-tag-in"
                value={tagDraft}
                placeholder={t('addTagPlaceholder')}
                onChange={(e) => setTagDraft(e.target.value)}
                onBlur={commitTag}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    commitTag();
                  } else if (e.key === 'Escape') {
                    setTagDraft('');
                    setAddingTag(false);
                  }
                }}
              />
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

        {customEntries.map(([k, v]) => (
          <div className="np-row" key={k}>
            <div className="np-key">
              <Icon name="list" size={13} />
              <span className="truncate">{k}</span>
            </div>
            <div className="np-val">
              <button type="button" className="np-custom-plain" onClick={() => void editCustomProp(k, v)}>
                {Array.isArray(v) ? v.join(', ') : String(v ?? '')}
              </button>
            </div>
          </div>
        ))}

        <div className="np-foot-row">
          <button type="button" className="np-add-prop-btn" onClick={() => void addCustomProp()}>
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
