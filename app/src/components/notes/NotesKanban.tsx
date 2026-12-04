// Minimalist Opt-in Kanban Board View: aggregates only notes with a `status` property.
// Pure notes without `status` stay calmly out of the board.

import { useState } from 'react';
import { getT, useLang } from '../../i18n';
import type { NoteMeta, NoteStatus } from '../../notes';
import { Icon } from '../Icon';
import { priorityLabel, statusLabel } from './PropertiesPanel';

const t = getT('notes');

const BOARD_COLS: NoteStatus[] = ['todo', 'in_progress', 'in_review', 'done'];

export interface NotesKanbanProps {
  notes: NoteMeta[];
  onOpenNote: (path: string) => void;
  onMoveStatus: (note: NoteMeta, nextStatus: NoteStatus) => void;
  onCreateInCol: (status: NoteStatus) => void;
  onDispatchNote: (note: NoteMeta) => void;
}

export function NotesKanban({
  notes,
  onOpenNote,
  onMoveStatus,
  onCreateInCol,
  onDispatchNote,
}: NotesKanbanProps) {
  useLang();
  const [dragPath, setDragPath] = useState<string | null>(null);
  const [dropCol, setDropCol] = useState<NoteStatus | null>(null);

  const grouped: Record<NoteStatus, NoteMeta[]> = {
    todo: [],
    in_progress: [],
    in_review: [],
    done: [],
    archived: [],
  };

  let pureCount = 0;
  for (const n of notes) {
    if (n.status && n.status in grouped) {
      grouped[n.status].push(n);
    } else {
      pureCount++;
    }
  }
  const shownCount = BOARD_COLS.reduce((acc, c) => acc + grouped[c].length, 0);

  return (
    <div className="notes-kanban-wrap">
      <div className="nk-sub-bar">
        <span>{t('kanbanSubtitle', { shown: shownCount, pure: pureCount })}</span>
      </div>
      <div className="nk-grid">
        {BOARD_COLS.map((col, colIdx) => {
          const items = grouped[col];
          return (
            <div
              key={col}
              className={`nk-col col-${col} ${dropCol === col ? 'drop-over' : ''}`}
              onDragOver={(e) => {
                e.preventDefault();
                setDropCol(col);
              }}
              onDragLeave={() => setDropCol((cur) => (cur === col ? null : cur))}
              onDrop={(e) => {
                e.preventDefault();
                setDropCol(null);
                const path = e.dataTransfer.getData('text/plain') || dragPath;
                setDragPath(null);
                const found = notes.find((n) => n.path === path);
                if (found && found.status !== col) {
                  onMoveStatus(found, col);
                }
              }}
            >
              <div className="nk-col-hd">
                <span className={`note-dot col-${col}`} />
                <span className="nk-col-title">{statusLabel(col)}</span>
                <span className="nk-col-cnt">{items.length}</span>
              </div>

              <div className="nk-col-list">
                {items.map((n) => (
                  <div
                    key={n.path}
                    className={`nk-card ${dragPath === n.path ? 'dragging' : ''}`}
                    draggable
                    onDragStart={(e) => {
                      setDragPath(n.path);
                      e.dataTransfer.setData('text/plain', n.path);
                      e.dataTransfer.effectAllowed = 'move';
                    }}
                    onDragEnd={() => {
                      setDragPath(null);
                      setDropCol(null);
                    }}
                    onClick={() => onOpenNote(n.path)}
                  >
                    <div className="nk-card-title">{n.title}</div>
                    {n.excerpt && <div className="nk-card-excerpt">{n.excerpt}</div>}

                    <div className="nk-card-foot">
                      <div className="nk-card-meta">
                        {n.project && <span className="nk-meta-item">{n.project}</span>}
                        {n.priority && (
                          <span className={`nk-meta-item prio-${n.priority}`}>
                            {n.priority === 'high' ? `↑ ${priorityLabel(n.priority)}` : priorityLabel(n.priority)}
                          </span>
                        )}
                      </div>
                      <div className="nk-card-right">
                        <button
                          type="button"
                          className="nk-ai-hover"
                          title={t('sendToAi')}
                          onClick={(e) => {
                            e.stopPropagation();
                            onDispatchNote(n);
                          }}
                        >
                          <Icon name="spark" size={11} />
                          <span>{t('sendToAiShort')}</span>
                        </button>
                        {n.checksTotal > 0 && (
                          <span className="nk-meta-checks">
                            {`${n.checksDone}/${n.checksTotal}`}
                          </span>
                        )}
                      </div>
                    </div>
                  </div>
                ))}

                {colIdx === 0 && (
                  <button type="button" className="nk-add-plain" onClick={() => onCreateInCol(col)}>
                    <Icon name="plus" size={13} />
                    <span>{t('addTodoInCol')}</span>
                  </button>
                )}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
