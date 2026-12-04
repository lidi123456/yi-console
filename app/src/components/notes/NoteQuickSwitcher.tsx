// Obsidian-style Quick Switcher (Ctrl/Cmd + O): fuzzy jump across vaults or press Enter to create a new note.

import { useEffect, useRef, useState } from 'react';
import { useBack } from '../../back';
import { getT, useLang } from '../../i18n';
import {
  closeQuickSwitcher,
  notesCall,
  refreshNotesBootstrap,
  useNotesState,
  type NoteDetail,
  type NoteMeta,
  type NotesListResult,
} from '../../notes';
import { errorToast, navigate } from '../../store';
import { Icon } from '../Icon';
import { statusLabel } from './PropertiesPanel';

const t = getT('notes');

export function NoteQuickSwitcherHost() {
  useLang();
  const open = useNotesState((s) => s.quickSwitcherOpen);
  const bootstrap = useNotesState((s) => s.bootstrap);
  const [query, setQuery] = useState('');
  const [items, setItems] = useState<NoteMeta[]>([]);
  const [idx, setIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  useBack(open, closeQuickSwitcher);

  const bootstrapRef = useRef(bootstrap);
  bootstrapRef.current = bootstrap;

  useEffect(() => {
    if (!open) return;
    setQuery('');
    setIdx(0);
    if (!bootstrapRef.current) void refreshNotesBootstrap();
    const timer = window.setTimeout(() => inputRef.current?.focus(), 20);
    return () => window.clearTimeout(timer);
  }, [open]);

  useEffect(() => {
    if (!open || !bootstrap) return;
    let alive = true;
    const q = query.trim();
    const timer = window.setTimeout(async () => {
      try {
        if (!q) {
          const res = await notesCall<NotesListResult>('notes.list', { vaultId: bootstrap.activeVaultId, sort: 'updated' });
          if (!alive) return;
          setItems(res.notes.slice(0, 20));
        } else {
          const res = await notesCall<{ hits: { meta: NoteMeta }[] }>('notes.search', { query: q, limit: 20 });
          if (!alive) return;
          setItems(res.hits.map((h) => h.meta));
        }
        setIdx(0);
      } catch {
        if (!alive) return;
        setItems([]);
      }
    }, q ? 120 : 0);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [open, query, bootstrap]);

  if (!open) return null;

  const canCreate = query.trim().length > 0 && !items.some((n) => n.title.toLowerCase() === query.trim().toLowerCase());
  const total = items.length + (canCreate ? 1 : 0);

  const runSelection = async (pick: number) => {
    if (pick < items.length) {
      const target = items[pick];
      closeQuickSwitcher();
      navigate({ kind: 'notes', vaultId: target.vaultId, path: target.path });
      return;
    }
    if (canCreate) {
      try {
        const res = await notesCall<{ note: NoteDetail }>('notes.create', {
          vaultId: bootstrap?.activeVaultId ?? 'default',
          title: query.trim(),
          openIfExists: true,
        });
        closeQuickSwitcher();
        navigate({ kind: 'notes', vaultId: res.note.meta.vaultId, path: res.note.meta.path });
      } catch (e) {
        errorToast(e);
      }
    }
  };

  return (
    <div className="modal-bg" onClick={closeQuickSwitcher}>
      <div
        className="modal ui-modal notes-qs-modal"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.nativeEvent.isComposing || e.keyCode === 229) return;
          if (e.key === 'Escape') {
            e.preventDefault();
            closeQuickSwitcher();
          } else if (e.key === 'ArrowDown' && total > 0) {
            e.preventDefault();
            setIdx((i) => (i + 1) % total);
          } else if (e.key === 'ArrowUp' && total > 0) {
            e.preventDefault();
            setIdx((i) => (i - 1 + total) % total);
          } else if (e.key === 'Enter' && total > 0) {
            e.preventDefault();
            void runSelection(idx);
          }
        }}
      >
        <div className="nqs-search">
          <Icon name="search" size={15} />
          <input
            ref={inputRef}
            value={query}
            placeholder={t('quickSwitcherPh')}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
        <div className="nqs-list">
          {items.map((n, i) => (
            <button
              key={`${n.vaultId}:${n.path}`}
              className={`nqs-row ${idx === i ? 'sel' : ''}`}
              onMouseEnter={() => setIdx(i)}
              onClick={() => void runSelection(i)}
            >
              <Icon name="note" size={14} />
              <div className="nqs-row-main">
                <div className="nqs-row-title truncate">{n.title}</div>
                <div className="nqs-row-path truncate">{n.path}</div>
              </div>
              {n.status && <span className={`note-st-pill st-${n.status}`}>{statusLabel(n.status)}</span>}
            </button>
          ))}
          {canCreate && (
            <button
              className={`nqs-row nqs-create ${idx === items.length ? 'sel' : ''}`}
              onMouseEnter={() => setIdx(items.length)}
              onClick={() => void runSelection(items.length)}
            >
              <Icon name="plus" size={14} />
              <span>{t('quickSwitcherCreate', { title: query.trim() })}</span>
            </button>
          )}
          {total === 0 && <div className="nqs-empty">{t('quickSwitcherEmpty')}</div>}
        </div>
      </div>
    </div>
  );
}
