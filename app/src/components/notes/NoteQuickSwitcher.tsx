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
  const [searchedQuery, setSearchedQuery] = useState<string | null>(null);
  const [items, setItems] = useState<NoteMeta[]>([]);
  const [idx, setIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  useBack(open, closeQuickSwitcher);

  const bootstrapRef = useRef(bootstrap);
  bootstrapRef.current = bootstrap;
  // Monotonic open-session generation so Esc + quick reopen cannot let an earlier in-flight Enter hijack the new session
  const sessionGenRef = useRef(0);
  const busyRef = useRef(false);

  useEffect(() => {
    sessionGenRef.current += 1;
    if (!open) {
      busyRef.current = false;
      return;
    }
    setQuery('');
    setSearchedQuery(null);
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
        setSearchedQuery(q);
        setIdx(0);
      } catch {
        if (!alive) return;
        setItems([]);
        setSearchedQuery(q);
      }
    }, q ? 120 : 0);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [open, query, bootstrap]);

  if (!open) return null;

  const trimmedQuery = query.trim();
  const canCreate = trimmedQuery.length > 0 && !items.some((n) => n.title.toLowerCase() === trimmedQuery.toLowerCase());
  const total = items.length + (canCreate ? 1 : 0);

  const runSelection = async (pick: number, forceCreate = false) => {
    if (busyRef.current) return;
    const gen = sessionGenRef.current;
    busyRef.current = true;
    try {
      let activeItems = items;
      let activePick = pick;
      let activeCanCreate = canCreate;
      // If the user hits Enter before the 120ms debounce resolves (and didn't explicitly click Create), fetch fresh results first
      if (!forceCreate && trimmedQuery !== searchedQuery) {
        try {
          if (!trimmedQuery) {
            const res = await notesCall<NotesListResult>('notes.list', {
              vaultId: bootstrap?.activeVaultId ?? 'default',
              sort: 'updated',
            });
            activeItems = res.notes.slice(0, 20);
          } else {
            const res = await notesCall<{ hits: { meta: NoteMeta }[] }>('notes.search', { query: trimmedQuery, limit: 20 });
            activeItems = res.hits.map((h) => h.meta);
          }
          activePick = 0;
          activeCanCreate =
            trimmedQuery.length > 0 && !activeItems.some((n) => n.title.toLowerCase() === trimmedQuery.toLowerCase());
        } catch {
          activeItems = [];
          activePick = 0;
          activeCanCreate = trimmedQuery.length > 0;
        }
        // Abort if the user pressed Escape or reopened Quick Switcher while the lookup was in flight
        if (sessionGenRef.current !== gen) return;
      }
      if (!forceCreate && activePick < activeItems.length) {
        const target = activeItems[activePick];
        closeQuickSwitcher();
        navigate({ kind: 'notes', vaultId: target.vaultId, path: target.path });
        return;
      }
      if ((forceCreate && trimmedQuery.length > 0) || activeCanCreate) {
        try {
          const res = await notesCall<{ note: NoteDetail }>('notes.create', {
            vaultId: bootstrap?.activeVaultId ?? 'default',
            title: trimmedQuery,
            openIfExists: true,
          });
          if (sessionGenRef.current !== gen) return;
          closeQuickSwitcher();
          navigate({ kind: 'notes', vaultId: res.note.meta.vaultId, path: res.note.meta.path });
        } catch (e) {
          if (sessionGenRef.current === gen) errorToast(e);
        }
      }
    } finally {
      if (sessionGenRef.current === gen) busyRef.current = false;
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
          {items.map((n, i) => {
            const qLow = trimmedQuery.toLowerCase();
            const matchedAlias =
              qLow && n.aliases?.length
                ? n.aliases.find((a) => a.toLowerCase().includes(qLow)) ?? null
                : n.aliases?.[0] ?? null;
            return (
              <button
                key={`${n.vaultId}:${n.path}`}
                className={`nqs-row ${idx === i ? 'sel' : ''}`}
                onMouseEnter={() => setIdx(i)}
                onClick={() => void runSelection(i)}
              >
                <Icon name="note" size={14} />
                <div className="nqs-row-main">
                  <div className="nqs-row-title-line">
                    <span className="nqs-row-title truncate">{n.title}</span>
                    {matchedAlias && <span className="nqs-alias-badge truncate">{matchedAlias}</span>}
                  </div>
                  <div className="nqs-row-path truncate">{n.path}</div>
                </div>
                {n.status && <span className={`note-st-pill st-${n.status}`}>{statusLabel(n.status)}</span>}
              </button>
            );
          })}
          {canCreate && (
            <button
              className={`nqs-row nqs-create ${idx === items.length ? 'sel' : ''}`}
              onMouseEnter={() => setIdx(items.length)}
              onClick={() => void runSelection(items.length, true)}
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
