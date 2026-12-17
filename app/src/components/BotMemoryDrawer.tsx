// Slide-over drawer for transparent Markdown Bot identity (SOUL.md), durable memory (MEMORY.md),
// external tamper-proof audit/undo history, monthly model-free task journals, and overnight Tidy-Up.

import { useCallback, useEffect, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { timeAgo } from '../util';
import {
  botCall,
  refreshBots,
  type BotConfig,
  type BotMemoryFilesView,
  type BotMemoryLineView,
} from '../bots';
import { Icon } from './Icon';
import { BotAvatar } from './BotAvatar';

const t = getT('bots');

export type BotMemoryTab = 'soul' | 'memory' | 'history' | 'journal';

function kindBadgeLabel(kind?: string): string {
  switch (kind) {
    case 'rule':
      return t('botMemKindRule');
    case 'preference':
      return t('botMemKindPref');
    case 'decision':
      return t('botMemKindDecision');
    case 'lesson':
      return t('botMemKindLesson');
    default:
      return t('botMemKindFact');
  }
}

function originLabel(origin: string): string {
  switch (origin) {
    case 'owner':
      return t('botMemOriginOwner');
    case 'tidy_up':
      return t('botMemOriginTidy');
    case 'undo':
      return t('botMemOriginUndo');
    default:
      return t('botMemOriginBot');
  }
}

function toggleCodeFence(
  rawLine: string,
  open: { ch: string; len: number } | null,
): { toggled: boolean; open: { ch: string; len: number } | null } {
  let lead = 0;
  while (lead < rawLine.length && rawLine[lead] === ' ') lead += 1;
  if (lead > 3) return { toggled: false, open };
  const rest = rawLine.slice(lead);
  const first = rest[0];
  if (first !== '`' && first !== '~') return { toggled: false, open };
  let count = 0;
  while (count < rest.length && rest[count] === first) count += 1;
  if (count < 3) return { toggled: false, open };
  const after = rest.slice(count);
  if (!open) {
    if (first === '`' && after.includes('`')) return { toggled: false, open };
    return { toggled: true, open: { ch: first, len: count } };
  }
  if (open.ch === first && count >= open.len && /^[ \t\r]*$/.test(after)) {
    return { toggled: true, open: null };
  }
  return { toggled: false, open };
}

/** Remove only the single exact memory line (preferring backend `lineIdx`, falling back to first non-fenced match). */
function removeMemoryLine(memory: string, line: BotMemoryLineView): string | null {
  const lines = memory.split(/\r?\n/);
  let removeIdx = -1;
  if (
    typeof line.lineIdx === 'number' &&
    Number.isInteger(line.lineIdx) &&
    line.lineIdx >= 0 &&
    line.lineIdx < lines.length &&
    lines[line.lineIdx] === line.raw
  ) {
    removeIdx = line.lineIdx;
  } else {
    let openFence: { ch: string; len: number } | null = null;
    for (let i = 0; i < lines.length; i++) {
      const f = toggleCodeFence(lines[i], openFence);
      openFence = f.open;
      if (f.toggled || openFence) continue;
      if (lines[i] === line.raw) {
        removeIdx = i;
        break;
      }
    }
  }
  if (removeIdx < 0) return null;
  lines.splice(removeIdx, 1);
  const next = lines.join('\n');
  if (!next) return '';
  return next.endsWith('\n') ? next : `${next}\n`;
}

export function BotMemoryDrawer({
  botId,
  botName,
  config,
  src,
  initialTab = 'memory',
  onClose,
}: {
  botId: string;
  botName: string;
  config: BotConfig;
  src: string;
  initialTab?: BotMemoryTab;
  onClose: () => void;
}) {
  useLang();
  useBack(true, onClose);

  const [tab, setTab] = useState<BotMemoryTab>(initialTab);
  const [data, setData] = useState<BotMemoryFilesView | null>(null);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);

  const [soulDraft, setSoulDraft] = useState('');
  const [editingMemory, setEditingMemory] = useState(false);
  const [memoryDraft, setMemoryDraft] = useState('');
  const reqIdRef = useRef(0);

  const load = useCallback((): Promise<void> => {
    const reqId = ++reqIdRef.current;
    setLoading(true);
    return botCall<BotMemoryFilesView>('bots.memoryFiles', { id: botId }, src)
      .then((res) => {
        if (reqId !== reqIdRef.current) return;
        setData(res);
        setSoulDraft(res.soul);
        setMemoryDraft(res.memory);
      })
      .catch((e) => {
        if (reqId !== reqIdRef.current) return;
        errorToast(e);
      })
      .finally(() => {
        if (reqId === reqIdRef.current) setLoading(false);
      });
  }, [botId, src]);

  useEffect(() => {
    void load();
    return () => {
      reqIdRef.current += 1;
    };
  }, [load]);

  const saveSoul = async () => {
    setBusy(true);
    try {
      await botCall('bots.saveSoul', { id: botId, content: soulDraft }, src);
      toast(t('botMemSoulSaved'), 'info');
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const saveMemory = async () => {
    setBusy(true);
    try {
      await botCall('bots.saveMemoryFile', { id: botId, file: 'MEMORY.md', content: memoryDraft }, src);
      setEditingMemory(false);
      toast(t('botMemSaved'), 'info');
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const forgetLine = async (line: BotMemoryLineView) => {
    if (!data) return;
    const next = removeMemoryLine(data.memory, line);
    if (next === null) return;
    setBusy(true);
    try {
      await botCall('bots.saveMemoryFile', { id: botId, file: 'MEMORY.md', content: next }, src);
      toast(t('botMemForgot'), 'info');
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const undoEntry = async (undoId: string) => {
    setBusy(true);
    try {
      await botCall('bots.memoryUndo', { id: botId, undoId }, src);
      toast(t('botMemUndone'), 'info');
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const tidyNow = async () => {
    setBusy(true);
    try {
      const res = await botCall<{ changed: boolean; summary: string }>('bots.memoryTidyNow', { id: botId }, src);
      toast(res.changed ? t('botMemTidyDone', { summary: res.summary }) : t('botMemTidyAlreadyClean'), 'info');
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const tidyEnabled = data?.tidyUp.enabled ?? config.tidyUp?.enabled ?? true;
  const tidySchedule: 'night' | 'week' =
    (data?.tidyUp.schedule || config.tidyUp?.schedule) === 'week' ? 'week' : 'night';

  const toggleTidyUp = async () => {
    setBusy(true);
    try {
      await botCall(
        'bots.save',
        {
          config: {
            ...config,
            tidyUp: {
              enabled: !tidyEnabled,
              schedule: tidySchedule,
            },
          },
        },
        src,
      );
      await refreshBots(src);
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const lastUndoId = data?.tidyUp.lastUndoId || null;
  const lastUndoEntry = lastUndoId ? data?.history.find((h) => h.undoId === lastUndoId) : undefined;
  const canUndoLast =
    !!lastUndoId && (lastUndoEntry ? lastUndoEntry.undoable && !lastUndoEntry.undone : (data?.history.length ?? 0) >= 50);

  return (
    <div className="drawer-bg" onClick={onClose}>
      <div className="drawer bot-side-drawer" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="bot-drawer-head">
          <div className="bot-drawer-head-main">
            <BotAvatar avatar={config.avatar} botId={botId} name={botName} size={22} />
            <div className="bot-drawer-head-col">
              <strong>{t('botMemDrawerTitle', { name: botName })}</strong>
              {data?.dir && (
                <span className="mono muted small truncate" title={data.dir}>
                  {data.dir}/{tab === 'soul' ? 'SOUL.md' : 'MEMORY.md'}
                </span>
              )}
            </div>
          </div>
          <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>

        <div className="bot-drawer-tabs" role="tablist">
          <button type="button" role="tab" className={`bot-dtab${tab === 'soul' ? ' active' : ''}`} onClick={() => setTab('soul')}>
            {t('botMemTabSoul')}
          </button>
          <button type="button" role="tab" className={`bot-dtab${tab === 'memory' ? ' active' : ''}`} onClick={() => setTab('memory')}>
            {t('botMemTabMemory', { n: data?.memoryLines ?? 0, cap: data?.memoryCap ?? 200 })}
          </button>
          <button type="button" role="tab" className={`bot-dtab${tab === 'history' ? ' active' : ''}`} onClick={() => setTab('history')}>
            {t('botMemTabHistory', { n: data?.history.length ?? 0 })}
          </button>
          <button type="button" role="tab" className={`bot-dtab${tab === 'journal' ? ' active' : ''}`} onClick={() => setTab('journal')}>
            {t('botMemTabJournal')}
          </button>
        </div>

        <div className="bot-drawer-body">
          {loading && !data ? (
            <div className="bot-drawer-empty muted small">{t('loading')}</div>
          ) : !data ? null : tab === 'soul' ? (
            <div className="bot-mem-editor-wrap">
              <p className="muted small">{t('botMemSoulHint')}</p>
              <textarea
                className="bot-mem-textarea mono"
                value={soulDraft}
                onChange={(e) => setSoulDraft(e.target.value)}
                rows={16}
              />
              <div className="row bot-mem-editor-acts">
                <span className="muted small">{t('botMemHotReloadHint')}</span>
                <button
                  type="button"
                  className="btn small primary"
                  disabled={busy || soulDraft === data.soul}
                  onClick={() => void saveSoul()}
                >
                  {t('save')}
                </button>
              </div>
            </div>
          ) : tab === 'memory' ? (
            editingMemory ? (
              <div className="bot-mem-editor-wrap">
                <p className="muted small">{t('botMemRawHint')}</p>
                <textarea
                  className="bot-mem-textarea mono"
                  value={memoryDraft}
                  onChange={(e) => setMemoryDraft(e.target.value)}
                  rows={16}
                />
                <div className="row bot-mem-editor-acts">
                  <button type="button" className="btn small ghost" onClick={() => { setEditingMemory(false); setMemoryDraft(data.memory); }}>
                    {t('cancel')}
                  </button>
                  <button
                    type="button"
                    className="btn small primary"
                    disabled={busy || memoryDraft === data.memory}
                    onClick={() => void saveMemory()}
                  >
                    {t('save')}
                  </button>
                </div>
              </div>
            ) : (
              <div className="bot-mem-list">
                <div className="bot-mem-list-bar">
                  <span className="muted small">{t('botMemProtectedExplain')}</span>
                  <button type="button" className="btn small ghost" onClick={() => setEditingMemory(true)}>
                    <Icon name="edit" size={12} />
                    <span>{t('botMemEditRaw')}</span>
                  </button>
                </div>
                {data.parsedLines.length === 0 ? (
                  <div className="bot-drawer-empty muted small">{t('botMemEmpty')}</div>
                ) : (
                  data.parsedLines.map((line, i) => (
                    <div key={line.lineIdx ?? `${i}-${line.raw}`} className={`bot-mem-row${line.protected ? ' is-protected' : ''}`}>
                      <div className="bot-mem-row-top">
                        <div className="bot-mem-tags">
                          <span className={`bot-mem-tag kind-${line.kind || 'fact'}`}>
                            {line.protected ? `${t('botMemProtectedTag')} · ` : ''}
                            {kindBadgeLabel(line.kind)}
                          </span>
                          {line.date && <span className="muted small">{line.date}</span>}
                          {line.source && <span className="bot-mem-tag is-src">{t('botMemFrom', { src: line.source })}</span>}
                        </div>
                        <button
                          type="button"
                          className="link-btn small"
                          disabled={busy}
                          onClick={() => void forgetLine(line)}
                        >
                          {t('botMemForgetBtn')}
                        </button>
                      </div>
                      <div className="bot-mem-row-text">{line.text}</div>
                    </div>
                  ))
                )}
              </div>
            )
          ) : tab === 'history' ? (
            <div className="bot-mem-list">
              <p className="muted small">{t('botMemHistoryHint')}</p>
              {data.history.length === 0 ? (
                <div className="bot-drawer-empty muted small">{t('botMemHistoryEmpty')}</div>
              ) : (
                data.history.map((h) => (
                  <div key={h.undoId} className="bot-mem-row">
                    <div className="bot-mem-row-top">
                      <div className="bot-mem-tags">
                        <span className="bot-mem-tag">{h.file}</span>
                        <span className="bot-mem-tag">{originLabel(h.origin)}</span>
                        <span className="muted small">{timeAgo(h.at)}</span>
                      </div>
                      {h.undoable && !h.undone ? (
                        <button type="button" className="link-btn small" disabled={busy} onClick={() => void undoEntry(h.undoId)}>
                          {t('botMemUndo')}
                        </button>
                      ) : h.undone ? (
                        <span className="muted small">{t('botMemUndoneTag')}</span>
                      ) : null}
                    </div>
                    <div className="bot-mem-row-text">{h.summary}</div>
                  </div>
                ))
              )}
            </div>
          ) : (
            <div className="bot-mem-list">
              <p className="muted small">{t('botMemJournalHint')}</p>
              {data.journals.length === 0 ? (
                <div className="bot-drawer-empty muted small">{t('botMemJournalEmpty')}</div>
              ) : (
                data.journals.map((j) => (
                  <div key={j.name} className="bot-mem-row">
                    <div className="bot-mem-row-top">
                      <strong className="mono small">{j.name}</strong>
                      <span className="muted small">{t('botMemJournalCount', { n: j.lines })}</span>
                    </div>
                    <pre className="bot-mem-journal-pre">{j.preview}</pre>
                  </div>
                ))
              )}
            </div>
          )}
        </div>

        <div className="bot-drawer-foot">
          <div className="bot-drawer-foot-info">
            <label className="bot-drawer-toggle">
              <input type="checkbox" checked={tidyEnabled} disabled={busy} onChange={() => void toggleTidyUp()} />
              <strong>{t('botMemTidyTitle')}</strong>
            </label>
            <span className="muted small">
              {data?.tidyUp.lastRunAt
                ? t('botMemTidyLast', { when: timeAgo(data.tidyUp.lastRunAt) })
                : t('botMemTidyWindow')}
            </span>
          </div>
          <div className="bot-drawer-foot-acts">
            {canUndoLast && (
              <button
                type="button"
                className="btn small ghost"
                disabled={busy}
                onClick={() => lastUndoId && void undoEntry(lastUndoId)}
              >
                {t('botMemUndoLast')}
              </button>
            )}
            <button type="button" className="btn small primary" disabled={busy} onClick={() => void tidyNow()}>
              {t('botMemTidyNow')}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
