// Bot details page: Needs You (Unified Interactions & Tasks) -> L1 Ingress Rules & Dry-Run Tester
// -> Action Policy & Owners -> SOPs & Prompt -> Memories & Notes -> Connectors, Routines, Stats & Events.

import { useEffect, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { requestChatScrollToBottom } from '../chatScrollState';
import { errorToast, navigate, skey, toast, useStore } from '../store';
import { selectableTools } from '../newSessionTools';
import { resolveAgentDisplay, type AgentInfo } from '../types';
import { permLabel } from '../perm';
import {
  CONNECTORS_CHANGED_EVENT,
  normSrc,
  requestConnectApp,
  requestEditBotAvatar,
  resolveBotAttentionManual,
  switchBotTool,
  useBotCall,
  useBotList,
  useBotSource,
  type ActionPolicy,
  type BotConfig,
  type BotEntry,
  type ConnectorsOverview,
  type EventRow,
  type IngressRule,
  type MemoryItem,
  type OutboxRow,
  type PolicyDecision,
  type RoutineRun,
  type Sop,
  type SopRef,
} from '../bots';
import {
  TaskAnsweredBanner,
  TaskQuestionCard,
  answeredWaitingTasks,
  botMenu,
  botStateLabel,
  deleteBotWithConfirm,
  openOn,
  pendingInteractions,
  questionTasks,
  visibleAttention,
} from './BotsSection';
import { EventLine, fmtTime, PromptDiff, StatsCard } from './BotActivity';
import { askConfirm, openMenu } from './Overlay';
import { showChanges } from './SessionActions';
import { Icon } from './Icon';
import { BotAvatar } from './BotAvatar';

const t = getT('bots');

interface BotRowFull {
  config: BotConfig;
  notes: string;
  session: { host: string; sessionId: string } | null;
}

interface PromptRevision {
  revision: number;
  baseRevision: number;
  sections: BotConfig['prompt'];
  sops?: Sop[];
  origin: string;
  at: number;
}

interface PreviewGuide {
  topic: string;
  title: string;
  summary: string;
  chars: number;
  content: string;
}

interface PreviewData {
  bot: string;
  task: string;
  sopsL0?: string;
  guides?: PreviewGuide[];
  taskGuides?: PreviewGuide[];
  stats?: { botStubChars: number; onDemandChars: number; savedPercent: number };
}

interface RuleTestResult {
  tested: number;
  counts: { route: number; record: number; drop: number };
  results: {
    eventId: string;
    connectorId: string;
    channel: string;
    sender: string;
    senderRole: string;
    text: string;
    action: string;
    matchedRuleId?: string | null;
    reason: string;
    policy?: string | null;
    hintSop?: string | null;
  }[];
}

function originLabel(o: string) {
  return o === 'create' ? t('originCreate') : o === 'ai' || o === 'bot' ? t('originBot') : o === 'restore' ? t('originRestore') : t('originForm');
}

function memorySourceLabel(s: string) {
  switch (s) {
    case 'owner':
      return t('memSourceOwner');
    case 'review':
      return t('memSourceReview');
    case 'task':
      return t('memSourceTask');
    default:
      return t('memSourceBot');
  }
}

function outboxStateLabel(s: string) {
  switch (s) {
    case 'sent':
      return t('outboxSent');
    case 'leased':
      return t('outboxLeased');
    case 'gone':
      return t('outboxGone');
    case 'failed':
      return t('outboxFailed');
    default:
      return t('outboxPending');
  }
}

function policyBadge(d?: PolicyDecision) {
  const val = d ?? 'confirm';
  const label = val === 'auto' ? t('policyAuto') : val === 'deny' ? t('policyDeny') : t('policyConfirm');
  const cls = val === 'auto' ? 'bot-sop-on' : val === 'deny' ? 'pill-err' : 'pill-warn';
  return <span className={`pill ${cls}`}>{label}</span>;
}

function EventsCard({ botId }: { botId: string }) {
  const botCall = useBotCall();
  const [list, setList] = useState<EventRow[] | null>(null);
  const src = useBotSource();
  const reqIdRef = useRef(0);
  const load = () => {
    const reqId = ++reqIdRef.current;
    return botCall<{ events: EventRow[] }>('bots.events', { id: botId, limit: 20 })
      .then((r) => {
        if (reqId !== reqIdRef.current) return;
        setList(r.events ?? []);
      })
      .catch((e) => {
        if (reqId !== reqIdRef.current) return;
        errorToast(e);
      });
  };
  useEffect(() => {
    setList(null);
    void load();
    return () => {
      reqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [botId, src]);
  return (
    <div className="card">
      <div className="card-title">
        {t('recentEvents')}
        <span className="row">
          <button className="link-btn small" onClick={() => navigate({ kind: 'botEvents', botId, src })}>
            {t('allEvents')}
          </button>
          <button className="icon-btn" title={t('refresh')} onClick={load}>
            <Icon name="refresh" size={13} />
          </button>
        </span>
      </div>
      {!list ? (
        <p className="muted small">{t('loading')}</p>
      ) : list.length === 0 ? (
        <p className="muted small">{t('noEvents')}</p>
      ) : (
        <div className="bot-events">
          {list.map((e) => (
            <EventLine key={e.id} e={e} src={src} />
          ))}
        </div>
      )}
    </div>
  );
}

/** L1 Ingress Rules card with one-click Dry-Run tester over recent stored events */
function RulesCard({ botId, rules }: { botId: string; rules: IngressRule[] }) {
  const botCall = useBotCall();
  const src = useBotSource();
  const [testing, setTesting] = useState(false);
  const [result, setResult] = useState<RuleTestResult | null>(null);
  const reqIdRef = useRef(0);

  useEffect(() => {
    reqIdRef.current += 1;
    setResult(null);
    setTesting(false);
    return () => {
      reqIdRef.current += 1;
    };
  }, [botId, src]);

  const runDryTest = async () => {
    const reqId = ++reqIdRef.current;
    setTesting(true);
    try {
      const r = await botCall<RuleTestResult>('bots.testRules', { id: botId, limit: 30 });
      if (reqId !== reqIdRef.current) return;
      setResult(r);
    } catch (e) {
      if (reqId !== reqIdRef.current) return;
      errorToast(e);
    } finally {
      if (reqId === reqIdRef.current) setTesting(false);
    }
  };

  const describeMatch = (r: IngressRule) => {
    const m = r.match;
    const parts: string[] = [];
    if (m.connectors?.length) parts.push(`connector=${m.connectors.join('|')}`);
    if (m.channelTypes?.length) parts.push(`channelType=${m.channelTypes.join('|')}`);
    if (m.channels?.length) parts.push(`channel=${m.channels.join('|')}`);
    if (m.senderRoles?.length) parts.push(`role=${m.senderRoles.join('|')}`);
    if (m.senders?.length) parts.push(`sender=${m.senders.join('|')}`);
    if (m.addressed === true) parts.push('@addressed');
    if (m.addressed === false) parts.push('!addressed');
    if (m.keywords?.length) parts.push(`keywords=[${m.keywords.join(', ')}]`);
    if (m.excludeKeywords?.length) parts.push(`!keywords=[${m.excludeKeywords.join(', ')}]`);
    if (m.regex) parts.push(`/${m.regex}/`);
    return parts.length ? parts.join(' · ') : t('ruleMatchAll');
  };

  return (
    <div className="card">
      <div className="card-title">
        <span>
          {t('rulesTitle')} <span className="muted small">({rules.length})</span>
        </span>
        <button className="btn small" disabled={testing} onClick={runDryTest}>
          <Icon name="play" size={12} /> {t('testRulesBtn')}
        </button>
      </div>
      <p className="muted small">{t('rulesHint')}</p>
      {rules.length === 0 ? (
        <p className="muted small">{t('rulesEmpty')}</p>
      ) : (
        <div className="bot-rules-list">
          {rules.map((r, i) => (
            <div key={r.id} className={`bot-rule-row ${r.enabled ? '' : 'off'}`}>
              <span className="muted small mono">#{i + 1}</span>
              <span className={`pill ${r.action === 'route' ? 'bot-sop-on' : r.action === 'drop' ? 'pill-err' : ''}`}>
                {r.action}
              </span>
              <strong>{r.name || r.id}</strong>
              <span className="mono small muted truncate grow">{describeMatch(r)}</span>
              {r.route?.policy && policyBadge(r.route.policy)}
              {r.route?.hintSop && <span className="pill mono">{r.route.hintSop}</span>}
            </div>
          ))}
        </div>
      )}
      {result && (
        <div className="bot-rule-test">
          <div className="row wrap small">
            <strong>{t('testRulesSummary', { n: result.tested })}</strong>
            <span className="pill bot-sop-on">{t('ruleCountRoute', { n: result.counts.route })}</span>
            <span className="pill">{t('ruleCountRecord', { n: result.counts.record })}</span>
            <span className="pill pill-err">{t('ruleCountDrop', { n: result.counts.drop })}</span>
            <span className="bot-bar-fill" />
            <button className="link-btn small" onClick={() => setResult(null)}>
              {t('close')}
            </button>
          </div>
          {result.results.length === 0 ? (
            <p className="muted small">{t('noEvents')}</p>
          ) : (
            <div className="bot-events">
              {result.results.map((x) => (
                <div key={x.eventId} className="bot-event">
                  <span className={`pill ${x.action === 'route' ? 'bot-sop-on' : x.action === 'drop' ? 'pill-err' : ''}`}>
                    {x.action}
                  </span>
                  <span className="bot-event-text">
                    <b>{x.sender}</b> {t('ruleTestEventSenderRole', { role: x.senderRole })}
                    {x.text}
                  </span>
                  <span className="muted small">{x.matchedRuleId || x.reason}</span>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** Outbox rows filtered to this Bot (`connectors.outbox { botId }`), loaded lazily when opened */
function BotOutboxPanel({ botId, connName }: { botId: string; connName: (id: string) => string }) {
  const botCall = useBotCall();
  const src = useBotSource();
  const [open, setOpen] = useState(false);
  const [rows, setRows] = useState<OutboxRow[] | null>(null);
  const reqIdRef = useRef(0);
  const load = () => {
    const reqId = ++reqIdRef.current;
    return botCall<{ items: OutboxRow[] }>('connectors.outbox', { botId, limit: 30 })
      .then((r) => {
        if (reqId !== reqIdRef.current) return;
        setRows(r.items ?? []);
      })
      .catch((e) => {
        if (reqId !== reqIdRef.current) return;
        errorToast(e);
      });
  };
  useEffect(() => {
    if (open) {
      setRows(null);
      void load();
    }
    return () => {
      reqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, botId, src]);
  return (
    <div className="bot-subpanel">
      <div className="row">
        <button className="link-btn small" onClick={() => setOpen(!open)}>
          <Icon name={open ? 'down' : 'chevron'} size={12} /> {open ? t('hideOutbox') : t('viewOutbox')}
        </button>
        {open && (
          <button className="icon-btn" title={t('refresh')} onClick={load}>
            <Icon name="refresh" size={13} />
          </button>
        )}
      </div>
      {open && (
        <div className="bot-outbox-list">
          {!rows ? (
            <p className="muted small">{t('loading')}</p>
          ) : rows.length === 0 ? (
            <p className="muted small">{t('outboxEmpty')}</p>
          ) : (
            rows.map((o) => (
              <div key={o.id} className="bot-outbox-row">
                <span className="muted small">{fmtTime(o.createdAt)}</span>
                <span className="pill">{connName(o.connectorId)}</span>
                <span className={`pill bot-outbox-${o.state}`}>{outboxStateLabel(o.state)}</span>
                <span className="bot-outbox-text truncate" title={o.payload?.text ?? ''}>
                  {o.payload?.text || o.action}
                </span>
                {o.attempts > 1 && <span className="muted small">{t('outboxRetry', { n: o.attempts })}</span>}
                {o.error && (
                  <span className="muted small truncate" title={o.error}>
                    {o.error}
                  </span>
                )}
              </div>
            ))
          )}
        </div>
      )}
    </div>
  );
}

export function runStateLabel(s: string) {
  switch (s) {
    case 'queued':
      return t('runQueued');
    case 'running':
      return t('runRunning');
    case 'nothing':
      return t('runNothing');
    case 'failed':
      return t('runFailed');
    case 'skipped':
      return t('runSkipped');
    default:
      return t('runDone');
  }
}

function RoutinesCard({ entry }: { entry: BotEntry }) {
  const botCall = useBotCall();
  const src = useBotSource();
  const [open, setOpen] = useState<string | null>(null);
  const [runs, setRuns] = useState<RoutineRun[]>([]);
  const reqIdRef = useRef(0);
  const routines = entry.config.routines ?? [];
  const sops = entry.config.sops ?? [];
  const botId = entry.config.id;
  const last = entry.lastRuns ?? {};
  const stamp = JSON.stringify(last);
  useEffect(() => {
    const reqId = ++reqIdRef.current;
    if (open) {
      botCall<{ runs: RoutineRun[] }>('bots.routineRuns', { id: botId, routineId: open, limit: 20 })
        .then((r) => {
          if (reqId !== reqIdRef.current) return;
          setRuns(r.runs ?? []);
        })
        .catch((e) => {
          if (reqId !== reqIdRef.current) return;
          errorToast(e);
        });
    } else {
      setRuns([]);
    }
    return () => {
      reqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, botId, src, stamp]);
  const runNow = async (id: string, name: string) => {
    try {
      await botCall('bots.runRoutine', { id: botId, routineId: id });
      toast(t('runStarted', { name }), 'info');
    } catch (e) {
      errorToast(e);
    }
  };
  return (
    <div className="card">
      <div className="card-title">{t('routines')}</div>
      {routines.length === 0 ? (
        <p className="muted small">{t('routinesEmpty')}</p>
      ) : (
        routines.map((r) => {
          const l = last[r.id];
          const busy = l && (l.state === 'queued' || l.state === 'running');
          const sop = r.sopId ? sops.find((x) => x.id === r.sopId) : undefined;
          return (
            <div key={r.id} className={`bot-routine ${r.enabled ? '' : 'off'}`}>
              <div className="bot-routine-head">
                <span className="bot-routine-name">{r.name}</span>
                <span className="mono small muted">{r.schedule}</span>
                {sop && (
                  <span className="pill bot-sop-pill">
                    <Icon name="outline" size={11} /> {sop.id} · {sop.name}
                  </span>
                )}
                {!r.enabled && <span className="pill">{t('routinePaused')}</span>}
                <span className="bot-bar-fill" />
                <button className="link-btn small" onClick={() => setOpen(open === r.id ? null : r.id)}>
                  {open === r.id ? t('hideHistory') : t('runHistory')}
                </button>
                <button className="btn small" disabled={!entry.config.enabled || !!busy} onClick={() => runNow(r.id, r.name)}>
                  <Icon name="play" size={12} /> {t('runNow')}
                </button>
              </div>
              <div className="bot-routine-prompt small">{r.prompt}</div>
              <div className="muted small">
                {l ? t('lastRun', { time: fmtTime(l.startedAt), state: runStateLabel(l.state) }) : t('noRuns')}
                {l?.summary && <span> · {l.summary}</span>}
              </div>
              {open === r.id && (
                <div className="bot-runs">
                  {runs.length === 0 ? (
                    <p className="muted small">{t('noRuns')}</p>
                  ) : (
                    runs.map((x) => (
                      <div key={x.id} className="bot-run">
                        <span className="muted small">{fmtTime(x.startedAt)}</span>
                        <span className={`pill bot-run-${x.state}`}>{runStateLabel(x.state)}</span>
                        {x.manual && <span className="muted small">{t('runManual')}</span>}
                        <span className="small">{x.summary}</span>
                      </div>
                    ))
                  )}
                </div>
              )}
            </div>
          );
        })
      )}
    </div>
  );
}

function MemoriesCard({
  botId,
  config,
  memories,
  notes,
  onMemoriesChange,
  onNotesSaved,
}: {
  botId: string;
  config: BotConfig;
  memories: MemoryItem[];
  notes: string;
  onMemoriesChange: () => void;
  onNotesSaved: (next: string) => void;
}) {
  const botCall = useBotCall();
  const [editingMem, setEditingMem] = useState<{ id?: string; scope: string; content: string } | null>(null);
  const [savingMem, setSavingMem] = useState(false);
  const [editingNotes, setEditingNotes] = useState<string | null>(null);
  const [savingNotes, setSavingNotes] = useState(false);

  const wsOptions = config.workspaces.map((w) => ({
    key: `${w.host || 'local'}:${w.cwd}`,
    label: w.name ? `${w.name} (${w.cwd})` : w.cwd,
  }));
  const scopeLabel = (scope: string) => wsOptions.find((x) => x.key === scope)?.label ?? scope;

  const globals = memories.filter((m) => !m.scope);
  const byScope = new Map<string, MemoryItem[]>();
  for (const m of memories) {
    if (!m.scope) continue;
    const arr = byScope.get(m.scope) ?? [];
    arr.push(m);
    byScope.set(m.scope, arr);
  }

  const saveMemory = async () => {
    if (!editingMem || !editingMem.content.trim()) return;
    setSavingMem(true);
    try {
      await botCall('bots.saveMemory', {
        id: botId,
        memoryId: editingMem.id ?? undefined,
        scope: editingMem.scope,
        content: editingMem.content.trim(),
      });
      setEditingMem(null);
      onMemoriesChange();
      toast(t('saved'), 'info');
    } catch (e) {
      errorToast(e);
    } finally {
      setSavingMem(false);
    }
  };

  const deleteMemory = async (m: MemoryItem) => {
    try {
      await botCall('bots.deleteMemory', { id: botId, memoryId: m.id });
      onMemoriesChange();
    } catch (e) {
      errorToast(e);
    }
  };

  const saveNotes = async () => {
    if (editingNotes === null) return;
    setSavingNotes(true);
    try {
      await botCall('bots.saveNotes', { id: botId, notes: editingNotes });
      onNotesSaved(editingNotes);
      setEditingNotes(null);
      toast(t('saved'), 'info');
    } catch (e) {
      errorToast(e);
    } finally {
      setSavingNotes(false);
    }
  };

  const renderRow = (m: MemoryItem) => (
    <div key={m.id} className="bot-mem-row">
      <span className="bot-mem-text">{m.content}</span>
      <span className={`pill bot-mem-src-${m.source}`}>{memorySourceLabel(m.source)}</span>
      <button
        className="icon-btn"
        title={t('edit')}
        onClick={() => setEditingMem({ id: m.id, scope: m.scope, content: m.content })}
      >
        <Icon name="edit" size={12} />
      </button>
      <button className="icon-btn" title={t('delete')} onClick={() => deleteMemory(m)}>
        <Icon name="x" size={12} />
      </button>
    </div>
  );

  return (
    <div className="card">
      <div className="card-title">
        <span>
          {t('memoriesTitle')} <span className="muted small">({memories.length} / 80)</span>
        </span>
        <button className="btn small" onClick={() => setEditingMem({ scope: '', content: '' })}>
          <Icon name="plus" size={12} /> {t('addMemory')}
        </button>
      </div>
      <p className="muted small">{t('memoriesHint')}</p>

      {editingMem && (
        <div className="bot-mem-editor">
          <div className="row wrap">
            <select
              value={editingMem.scope}
              onChange={(e) => setEditingMem({ ...editingMem, scope: e.target.value })}
              disabled={savingMem}
            >
              <option value="">{t('memScopeGlobal')}</option>
              {wsOptions.map((w) => (
                <option key={w.key} value={w.key}>
                  {w.label}
                </option>
              ))}
            </select>
          </div>
          <textarea
            rows={2}
            maxLength={300}
            value={editingMem.content}
            placeholder={t('memContentPlaceholder')}
            onChange={(e) => setEditingMem({ ...editingMem, content: e.target.value })}
            disabled={savingMem}
          />
          <div className="row">
            <span className="muted small">{editingMem.content.length} / 300</span>
            <span className="bot-bar-fill" />
            <button className="btn small" disabled={savingMem} onClick={() => setEditingMem(null)}>
              {t('cancel')}
            </button>
            <button className="btn small primary" disabled={savingMem || !editingMem.content.trim()} onClick={saveMemory}>
              {t('save')}
            </button>
          </div>
        </div>
      )}

      {memories.length === 0 ? (
        <p className="muted small">{t('memoriesEmpty')}</p>
      ) : (
        <div className="bot-mem-groups">
          {globals.length > 0 && (
            <div className="bot-mem-group">
              <div className="bot-mem-group-title">
                <Icon name="globe" size={13} /> {t('memGlobalGroup')} ({globals.length})
              </div>
              {globals.map(renderRow)}
            </div>
          )}
          {[...byScope.entries()].map(([scope, items]) => (
            <div key={scope} className="bot-mem-group">
              <div className="bot-mem-group-title">
                <Icon name="folder" size={13} /> {t('memWorkspaceGroup', { name: scopeLabel(scope) })} ({items.length})
              </div>
              {items.map(renderRow)}
            </div>
          ))}
        </div>
      )}

      <div className="bot-notes-box">
        <div className="bot-notes-head">
          <span className="bot-section-label">{t('notes')}</span>
          {editingNotes === null && (
            <button className="link-btn small" onClick={() => setEditingNotes(notes)}>
              <Icon name="edit" size={12} /> {t('edit')}
            </button>
          )}
        </div>
        <p className="muted small">{t('notesHint')}</p>
        {editingNotes !== null ? (
          <div className="bot-mem-editor">
            <textarea
              rows={4}
              value={editingNotes}
              onChange={(e) => setEditingNotes(e.target.value)}
              disabled={savingNotes}
            />
            <div className="row">
              <span className="bot-bar-fill" />
              <button className="btn small" disabled={savingNotes} onClick={() => setEditingNotes(null)}>
                {t('cancel')}
              </button>
              <button className="btn small primary" disabled={savingNotes} onClick={saveNotes}>
                {t('save')}
              </button>
            </div>
          </div>
        ) : notes.trim() ? (
          <div className="bot-section-text">{notes}</div>
        ) : (
          <div className="muted small">{t('notesEmpty')}</div>
        )}
      </div>
    </div>
  );
}

function Row({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <>
      <dt>{label}</dt>
      <dd>{children}</dd>
    </>
  );
}

function toolLine(tool: string, model?: string | null, effort?: string | null, agents?: readonly AgentInfo[]) {
  return [resolveAgentDisplay(tool, agents).label, model || t('toolDefault'), effort].filter(Boolean).join(' · ');
}

export function BotView({ botId }: { botId: string }) {
  useLang();
  const src = useBotSource();
  const botCall = useBotCall();
  const list = useBotList(src);
  const hostEntry = useStore((s) => s.hosts.find((h) => h.config.id === src));
  const hostAgentsList = hostEntry?.status.status === 'connected' ? hostEntry.status.hello?.agents : undefined;
  const botTools = selectableTools(
    hostEntry?.status.status === 'connected' ? (hostEntry.status.hello?.tools ?? []) : [],
    { isBot: true },
  ).map((item) => item.kind);
  const entry = list?.find((b) => b.config.id === botId);
  const available = list !== null;
  const [row, setRow] = useState<BotRowFull | null>(null);
  const [revisions, setRevisions] = useState<PromptRevision[]>([]);
  const [memories, setMemories] = useState<MemoryItem[]>([]);
  const [showRevs, setShowRevs] = useState(false);
  const [showBasePrompt, setShowBasePrompt] = useState(false);
  const [diffOf, setDiffOf] = useState<number | null>(null);
  const [connOverview, setConnOverview] = useState<ConnectorsOverview | null>(null);
  const [previewData, setPreviewData] = useState<PreviewData | null>(null);
  const [showPreview, setShowPreview] = useState(false);
  const [previewTab, setPreviewTab] = useState<'stub' | 'guides'>('stub');
  const [selectedGuide, setSelectedGuide] = useState<string | null>(null);
  const [openRef, setOpenRef] = useState<{ sopName: string; sopVersion: number; item: SopRef } | null>(null);
  const stamp = entry ? JSON.stringify(entry.config) : '';
  const bindingSig = (entry?.bindings ?? []).map((b) => `${b.connectorId}:${b.enabled ? 1 : 0}`).join(',');

  const mainReqIdRef = useRef(0);
  const previewReqIdRef = useRef(0);
  const memReqIdRef = useRef(0);
  const connReqIdRef = useRef(0);
  const prevTargetRef = useRef(`${src}:${botId}`);

  useBack(!!openRef, () => setOpenRef(null));

  const loadMemories = () => {
    const reqId = ++memReqIdRef.current;
    botCall<{ memories: MemoryItem[] }>('bots.memories', { id: botId })
      .then((r) => {
        if (reqId !== memReqIdRef.current) return;
        setMemories(r.memories ?? []);
      })
      .catch((e) => {
        if (reqId !== memReqIdRef.current) return;
        errorToast(e);
      });
  };

  const loadConnectors = () => {
    const reqId = ++connReqIdRef.current;
    botCall<ConnectorsOverview>('connectors.list')
      .then((res) => {
        if (reqId !== connReqIdRef.current) return;
        setConnOverview(res);
      })
      .catch(() => {});
  };

  useEffect(() => {
    const targetKey = `${src}:${botId}`;
    if (prevTargetRef.current !== targetKey) {
      prevTargetRef.current = targetKey;
      setRow(null);
      setPreviewData(null);
      setRevisions([]);
      setMemories([]);
    }
    if (!available) return;
    const reqId = ++mainReqIdRef.current;
    const previewReqId = ++previewReqIdRef.current;
    botCall<{ config: BotConfig; notes: string; session: { host: string; sessionId: string } | null }>('bots.get', { id: botId })
      .then((r) => {
        if (reqId !== mainReqIdRef.current) return;
        setRow({ config: r.config, notes: r.notes ?? '', session: r.session });
        botCall<PreviewData>('bots.preview', { config: r.config })
          .then((p) => {
            if (previewReqId !== previewReqIdRef.current) return;
            setPreviewData(p);
          })
          .catch(() => {});
      })
      .catch((e) => {
        if (reqId !== mainReqIdRef.current) return;
        errorToast(e);
      });
    botCall<{ revisions: PromptRevision[] }>('bots.prompts', { id: botId })
      .then((r) => {
        if (reqId !== mainReqIdRef.current) return;
        setRevisions(r.revisions ?? []);
      })
      .catch(() => {});
    loadMemories();
    return () => {
      mainReqIdRef.current += 1;
      previewReqIdRef.current += 1;
      memReqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [botId, available, src, stamp]);

  // Reload connector overview on mount, binding updates, or when ConnectAppModalHost connects a new app
  useEffect(() => {
    if (!available) return;
    loadConnectors();
    return () => {
      connReqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [botId, available, src, bindingSig]);

  useEffect(() => {
    if (!available) return;
    const onChanged = (e: Event) => {
      const hid = (e as CustomEvent<{ hostId?: string }>).detail?.hostId;
      if (!hid || normSrc(hid) === normSrc(src)) loadConnectors();
    };
    window.addEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    return () => window.removeEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [available, src]);

  if (!available) return <div className="page muted">{t('loading')}</div>;
  if (!row) return <div className="page muted">{t('loading')}</div>;
  const c = row.config;
  const sops = c.sops ?? [];
  const routines = c.routines ?? [];
  const rules = c.rules ?? [];
  const policy: Partial<ActionPolicy> = c.policy ?? {};

  const connName = (id: string) => {
    if (id === 'app') return t('notifyApp');
    const ext = connOverview?.external.find((e) => e.connector.id === id);
    if (ext) return ext.connector.name;
    const bi = connOverview?.instances.find((i) => i.id === id);
    return bi?.name ?? id;
  };

  const boundExternals = (connOverview?.external ?? []).filter((e) =>
    e.bindings.some((b) => b.botId === botId),
  );

  const weekdays = t('weekdays').split(',');
  const hours = c.activeHours;
  const hoursLine = hours
    ? t('activeHoursLine', {
        days: hours.days.length === 0 ? t('everyDay') : hours.days.map((d) => weekdays[d - 1] ?? d).join(t('listSep')),
        start: hours.start,
        end: hours.end,
      })
    : t('activeHoursAlways');
  const openSession = () => entry?.session && openOn(src, entry.session.host, entry.session.sessionId);

  const setEnabled = async (enabled: boolean) => {
    try {
      await botCall('bots.setEnabled', { id: botId, enabled });
    } catch (e) {
      errorToast(e);
    }
  };

  const toggleDryRun = async () => {
    try {
      await botCall('bots.save', { config: { ...c, dryRun: !c.dryRun } });
      toast(t('saved'), 'info');
    } catch (e) {
      errorToast(e);
    }
  };

  const togglePreview = () => {
    if (showPreview) {
      setShowPreview(false);
      return;
    }
    if (previewData) {
      setShowPreview(true);
      return;
    }
    const reqId = ++previewReqIdRef.current;
    botCall<PreviewData>('bots.preview', { config: c })
      .then((d) => {
        if (reqId !== previewReqIdRef.current) return;
        setPreviewData(d);
        setShowPreview(true);
      })
      .catch((e) => {
        if (reqId !== previewReqIdRef.current) return;
        errorToast(e);
      });
  };

  const sections: [string, string][] = [
    [t('promptRole'), c.prompt.role],
    [t('promptCommunication'), c.prompt.communication],
    [t('promptDelivery'), c.prompt.delivery],
  ];

  const interactions = entry ? pendingInteractions(entry) : [];
  const questions = entry ? questionTasks(entry) : [];
  const answered = entry ? answeredWaitingTasks(entry) : [];
  const attn = entry ? visibleAttention(entry) : [];
  const readyTasks = entry ? entry.tasks.filter((x) => x.state === 'ready') : [];
  const otherNeedsTotal = questions.length + readyTasks.length + attn.length;

  const openTaskDiff = (task: { host: string; sessionId?: string | null }) => {
    if (!task.sessionId) return;
    openOn(src, task.host, task.sessionId);
    window.setTimeout(() => showChanges(src, task.sessionId!), 120);
  };

  const baseVisible = showBasePrompt || sops.length === 0;

  return (
    <div className="page bot-page">
      <div className="page-head">
        <h2>
          <BotAvatar
            avatar={c.avatar}
            botId={botId}
            name={c.name || t('untitledBot')}
            size={36}
            editable
            onClick={() => requestEditBotAvatar(src, botId)}
          />
          {c.name || t('untitledBot')}
          {src !== 'local' && <span className="pill">{hostEntry?.config.name ?? src}</span>}
          {entry && <span className="pill bot-state">{botStateLabel(entry.state)}</span>}
          {c.dryRun && <span className="pill pill-warn">{t('dryRunBadge')}</span>}
        </h2>
        <div className="row">
          {entry?.session && (
            <button className="btn primary" onClick={openSession}>
              <Icon name="chat" size={14} /> {t('openBotSession')}
            </button>
          )}
          <button className="btn" onClick={toggleDryRun}>
            {c.dryRun ? t('disableDryRun') : t('enableDryRun')}
          </button>
          <button className="btn" onClick={() => setEnabled(!c.enabled)}>
            <Icon name={c.enabled ? 'pause' : 'play'} size={14} /> {c.enabled ? t('disable') : t('enable')}
          </button>
          {entry && (
            <button
              className="icon-btn"
              title={t('more')}
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                openMenu({ clientX: r.left, clientY: r.bottom + 2 }, botMenu(entry, src));
              }}
            >
              <Icon name="more" size={16} />
            </button>
          )}
        </div>
      </div>

      <p className="muted small bot-talk-hint">
        <Icon name="chat" size={13} /> {t('changeByTalking')}
      </p>
      {entry?.error && <div className="card bot-error">{entry.error}</div>}

      {/* Lightweight 1-line notice redirecting pending approvals to Bot chat cards */}
      {entry && interactions.length > 0 && (
        <div className="bot-pending-banner">
          <span className="bot-inline-dot" aria-hidden="true" />
          <span className="bot-pending-banner-text">
            {t('pendingApprovalsBanner', { n: interactions.length })}
          </span>
          <span className="bot-bar-fill" />
          {entry.session ? (
            <button
              type="button"
              className="link-btn small bot-pending-banner-cta"
              onClick={() => {
                requestChatScrollToBottom(skey(normSrc(src), entry.session!.sessionId));
                openSession();
              }}
            >
              {t('goToChatApprove')} <Icon name="chevron" size={12} />
            </button>
          ) : (
            <span className="muted small">{t('pendingApprovalsNoSession')}</span>
          )}
        </div>
      )}

      {/* Section 1: Needs You (tasks & reminders outside chat approval cards) */}
      {entry && (otherNeedsTotal > 0 || answered.length > 0) && (
        <div className="card bot-needs-card">
          <div className="card-title">
            <span>
              {t('needsYou')} <span className="pill pill-attn">{otherNeedsTotal}</span>
            </span>
          </div>
          {questions.map((qt) => (
            <TaskQuestionCard key={`${qt.id}:${qt.lastReport?.at ?? 0}`} task={qt} src={src} showTaskLink />
          ))}
          {answered.map((at) => (
            <TaskAnsweredBanner key={at.id} task={at} />
          ))}
          {readyTasks.map((rt) => (
            <div key={rt.id} className="bot-ready-row">
              <div className="bot-ready-main">
                <div className="row wrap">
                  <span className="pill bot-task-ready">{t('stateReady')}</span>
                  {rt.sessionId ? (
                    <button className="link-btn" onClick={() => openOn(src, rt.host, rt.sessionId!)}>
                      {rt.title}
                    </button>
                  ) : (
                    <strong>{rt.title}</strong>
                  )}
                  {rt.worktree?.branch && <span className="muted small mono">{rt.worktree.branch}</span>}
                </div>
                {rt.lastReport?.summary && <div className="muted small">{rt.lastReport.summary}</div>}
              </div>
              <div className="row">
                {rt.sessionId && (
                  <button className="btn small" onClick={() => openTaskDiff(rt)}>
                    <Icon name="diff" size={12} /> {t('viewDiff')}
                  </button>
                )}
                <button className="btn small primary" onClick={() => botCall('tasks.markDone', { id: rt.id }).catch(errorToast)}>
                  <Icon name="check" size={12} /> {t('markDone')}
                </button>
              </div>
            </div>
          ))}
          {attn.map((a) => (
            <div key={a.id} className="bot-attn">
              <span>{a.text}</span>
              <button className="link-btn small" onClick={() => resolveBotAttentionManual(src, botId, { id: a.id }).catch(errorToast)}>
                {t('resolve')}
              </button>
            </div>
          ))}
        </div>
      )}

      {/* Section 2: L1 Ingress Rules & Dry-Run Tester */}
      <RulesCard botId={botId} rules={rules} />

      {/* Section 3: Action Policy Matrix, Connectors & Setup */}
      <div className="card">
        <div className="card-title">
          {t('connectorsAndSetup')}
          <span className="row">
            <button className="btn small" onClick={() => requestConnectApp(src, botId)}>
              <Icon name="plus" size={12} /> {t('connectAppBtn')}
            </button>
            <button className="link-btn small" onClick={() => navigate({ kind: 'botEvents', botId, src })}>
              {t('viewInboxLog')}
            </button>
            <button className="link-btn small" onClick={() => navigate({ kind: 'connectors', src })}>
              {t('managePlugins')}
            </button>
          </span>
        </div>
        <dl className="bot-kv">
          <Row label={t('boundExternalConnectors')}>
            {boundExternals.length === 0 ? (
              <span className="muted">{t('noBoundConnectors')}</span>
            ) : (
              <div className="row wrap">
                {boundExternals.map((e) => (
                  <span key={e.connector.id} className="pill">
                    <span className={`sdot ${e.live?.online ? 'sdot-ok' : 'sdot-idle'}`} /> {e.connector.name}
                  </span>
                ))}
              </div>
            )}
          </Row>
          {c.triggers.length > 0 && (
            <Row label={t('triggersLabel')}>
              <div className="row wrap">
                {c.triggers.map((id) => (
                  <span key={id} className="pill">
                    {connName(id)}
                  </span>
                ))}
              </div>
            </Row>
          )}
          <Row label={t('notify')}>
            <div className="row wrap">
              {c.notify.map((id) => (
                <span key={id} className="pill">
                  {connName(id)}
                </span>
              ))}
            </div>
          </Row>
          <Row label={t('policyMatrixLabel')}>
            <div className="bot-policy-grid">
              <span>{t('policyReplyOwner')}: {policyBadge(policy.replyOwner ?? 'auto')}</span>
              <span>{t('policyReplyExternal')}: {policyBadge(policy.replyExternal)}</span>
              <span>{t('policySendExternal')}: {policyBadge(policy.sendExternal)}</span>
              <span>{t('policySpawnReadonly')}: {policyBadge(policy.spawnReadonlyTask ?? 'auto')}</span>
              <span>{t('policySpawnMutate')}: {policyBadge(policy.spawnMutateTask)}</span>
              <span>{t('policyToolRead')}: {policyBadge(policy.toolRead ?? 'auto')}</span>
              <span>{t('policyToolWrite')}: {policyBadge(policy.toolWrite)}</span>
              <span>{t('policyToolDestructive')}: {policyBadge(policy.toolDestructive)}</span>
            </div>
            {policy.toolOverrides && Object.keys(policy.toolOverrides).length > 0 && (
              <div className="row wrap" style={{ marginTop: 6 }}>
                {Object.entries(policy.toolOverrides).map(([k, dec]) => (
                  <span key={k} className="pill mono small">
                    {k}: {dec === 'auto' ? t('segAuto') : dec === 'deny' ? t('segDeny') : t('segConfirm')}
                  </span>
                ))}
              </div>
            )}
          </Row>
          <Row label={t('ownersLabel')}>
            {!c.owners || c.owners.length === 0 ? (
              <span className="muted">{t('ownersEmpty')}</span>
            ) : (
              c.owners.map((o) => (
                <div key={o.connectorId} className="small">
                  {connName(o.connectorId)}: <span className="mono">{o.ids.join(', ')}</span>
                </div>
              ))
            )}
          </Row>
          <Row label={t('activeHoursLabel')}>
            {hoursLine} {hours && <span className="muted small">{t('activeHoursNote')}</span>}
          </Row>
          <Row label={t('tokenReminderLabel')}>
            {c.budget.tokensPerDay ? t('tokenReminderLine', { n: c.budget.tokensPerDay.toLocaleString() }) : t('tokenReminderOff')}
          </Row>
          <Row label={t('botSession')}>
            <span className="row wrap">
              <span>
                {toolLine(c.bot.tool, c.bot.model, c.bot.effort, hostAgentsList)}
                {c.bot.permissionMode && <span className="muted small"> · {permLabel(c.bot.permissionMode)}</span>}
              </span>
              {botTools.length > 1 && (
                <button
                  type="button"
                  className="link-btn small"
                  onClick={(e) => {
                    const r = e.currentTarget.getBoundingClientRect();
                    openMenu(
                      { clientX: r.left, clientY: r.bottom + 4 },
                      botTools.map((tk) => {
                        const disp = resolveAgentDisplay(tk, hostAgentsList);
                        return {
                          label: disp.label,
                          tool: tk,
                          toolLabel: disp.label,
                          toolColor: disp.color,
                          active: tk === c.bot.tool,
                          run: () => {
                            if (tk === c.bot.tool) return;
                            void switchBotTool(src, botId, tk, 'bot')
                              .then((res) => {
                                setRow((prev) => (prev ? { ...prev, config: res.config, session: res.session ?? prev.session } : prev));
                                toast(t('botToolSwitched', { tool: disp.label }));
                              })
                              .catch(errorToast);
                          },
                        };
                      }),
                    );
                  }}
                >
                  {t('switchTool')}
                </button>
              )}
            </span>
          </Row>
          <Row label={t('workspaces')}>
            {c.workspaces.length === 0 ? (
              <span className="muted">{t('none')}</span>
            ) : (
              c.workspaces.map((w, i) => (
                <div key={i} className="small">
                  {w.name && <strong>{w.name} · </strong>}
                  <span className="mono">{w.cwd}</span>
                  {w.about && <span className="muted"> — {w.about}</span>}
                </div>
              ))
            )}
          </Row>
          <Row label={t('tasks')}>
            <span className="row wrap">
              <span>{toolLine(c.task.tool, c.task.model, c.task.effort, hostAgentsList)}</span>
              {botTools.length > 1 && (
                <button
                  type="button"
                  className="link-btn small"
                  onClick={(e) => {
                    const r = e.currentTarget.getBoundingClientRect();
                    openMenu(
                      { clientX: r.left, clientY: r.bottom + 4 },
                      botTools.map((tk) => {
                        const disp = resolveAgentDisplay(tk, hostAgentsList);
                        return {
                          label: disp.label,
                          tool: tk,
                          toolLabel: disp.label,
                          toolColor: disp.color,
                          active: tk === c.task.tool,
                          run: () => {
                            if (tk === c.task.tool) return;
                            void switchBotTool(src, botId, tk, 'task')
                              .then((res) => {
                                setRow((prev) => (prev ? { ...prev, config: res.config } : prev));
                                toast(t('botToolSwitched', { tool: disp.label }));
                              })
                              .catch(errorToast);
                          },
                        };
                      }),
                    );
                  }}
                >
                  {t('switchTool')}
                </button>
              )}
            </span>
            <div className="muted small">
              {[
                permLabel(c.task.permissionMode),
                c.task.browserUse !== false ? t('browserUseEnabled') : null,
                c.task.computerUse ? t('computerUseOnDemand') : null,
                t('limitsLine', {
                  n: c.task.maxConcurrent,
                  timeout: c.task.timeoutMinutes ? t('minutes', { n: c.task.timeoutMinutes }) : t('never'),
                  perDay: c.budget.tasksPerDay || t('unlimited'),
                }),
                (c.task.keepDays ?? 7) > 0 ? t('keepDays', { n: c.task.keepDays ?? 7 }) : t('keepForever'),
              ]
                .filter(Boolean)
                .join(' · ')}
            </div>
          </Row>
        </dl>
        <BotOutboxPanel botId={botId} connName={connName} />
      </div>

      {/* Section 4: SOPs & Baseline Prompt */}
      <div className="card">
        <div className="card-title">
          <span>
            {t('sopsTitle')} {sops.length > 0 && <span className="muted small">({sops.length})</span>}
          </span>
          <span className="row">
            <button className="link-btn small" onClick={togglePreview}>
              {showPreview ? t('hidePreview') : t('previewPrompt')}
            </button>
            {revisions.length > 1 && (
              <button className="link-btn small" onClick={() => setShowRevs(!showRevs)}>
                {t('revision', { n: c.promptRevision, total: revisions.length })}
              </button>
            )}
          </span>
        </div>

        <div className="bot-stub-banner">
          <span className="pill bot-stub-badge">
            <Icon name="layers" size={12} /> {t('thinStubBadge')}
          </span>
          <span className="bot-stub-text">
            {previewData?.stats
              ? t('thinStubBanner', {
                  stubChars: previewData.stats.botStubChars.toLocaleString(),
                  guideChars: previewData.stats.onDemandChars.toLocaleString(),
                  pct: previewData.stats.savedPercent,
                })
              : t('thinStubBannerSimple')}
          </span>
        </div>

        {sops.length === 0 ? (
          <p className="muted small">{t('sopsEmpty')}</p>
        ) : (
          <div className="bot-sop-grid">
            {sops.map((s) => {
              const linked = routines.filter((r) => r.sopId === s.id);
              const ver = s.version ?? 1;
              const refs = s.references ?? [];
              return (
                <div key={s.id} className={`bot-sop-card ${s.enabled ? '' : 'off'}`}>
                  <div className="bot-sop-head">
                    <span className="pill mono">{s.id}</span>
                    <span className="pill mono bot-sop-ver">v{ver}</span>
                    <strong className="truncate">{s.name}</strong>
                    <span className="bot-bar-fill" />
                    <span className={`pill ${s.enabled ? 'bot-sop-on' : ''}`}>
                      {s.enabled ? t('sopEnabled') : t('sopDisabled')}
                    </span>
                  </div>
                  {linked.length > 0 && (
                    <div className="muted small">
                      <Icon name="clock" size={11} /> {t('sopLinkedRoutines', { names: linked.map((r) => r.name).join(t('listSep')) })}
                    </div>
                  )}
                  <dl className="bot-sop-dl">
                    <dt>{t('sopWhen')}</dt>
                    <dd>{s.when}</dd>
                    <dt>{t('sopHow')}</dt>
                    <dd>{s.how}</dd>
                    {s.askHuman && (
                      <>
                        <dt>{t('sopAskHuman')}</dt>
                        <dd>{s.askHuman}</dd>
                      </>
                    )}
                    {s.delivery && (
                      <>
                        <dt>{t('sopDelivery')}</dt>
                        <dd>{s.delivery}</dd>
                      </>
                    )}
                  </dl>
                  {refs.length > 0 && (
                    <div className="bot-sop-refs">
                      <span className="bot-sop-refs-label muted small">{t('sopRefsLabel')}</span>
                      {refs.map((ref) => (
                        <button
                          key={ref.slug}
                          type="button"
                          className="pill mono bot-sop-ref-pill"
                          title={ref.title || ref.when || ref.slug}
                          onClick={() => setOpenRef({ sopName: s.name || s.id, sopVersion: ver, item: ref })}
                        >
                          <Icon name="file" size={11} /> {ref.slug}
                        </button>
                      ))}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}

        {sops.length > 0 && (
          <button className="link-btn small bot-subtoggle" onClick={() => setShowBasePrompt(!showBasePrompt)}>
            <Icon name={baseVisible ? 'down' : 'chevron'} size={12} /> {baseVisible ? t('hideBasePrompt') : t('showBasePrompt')}
          </button>
        )}

        {baseVisible &&
          sections.map(([label, text]) => (
            <div key={label} className="bot-section">
              <div className="bot-section-label">{label}</div>
              {text.trim() ? (
                <div className="bot-section-text">{text}</div>
              ) : (
                <div className="bot-section-text muted">{t('notSet')}</div>
              )}
            </div>
          ))}

        {showRevs && (
          <div className="bot-revs">
            {revisions.map((r) => {
              const prev = revisions.find((x) => x.revision === r.baseRevision) ?? revisions.find((x) => x.revision < r.revision);
              return (
                <div key={r.revision} className="bot-rev">
                  <span>{t('revisionN', { n: r.revision })}</span>
                  <span className="muted small">
                    {originLabel(r.origin)} · {fmtTime(r.at)}
                  </span>
                  <button className="link-btn small" onClick={() => setDiffOf(diffOf === r.revision ? null : r.revision)}>
                    {t('showChanges')}
                  </button>
                  {r.revision === c.promptRevision ? (
                    <span className="pill">{t('current')}</span>
                  ) : (
                    <button
                      className="link-btn small"
                      onClick={async () => {
                        if (!(await askConfirm({ title: t('restoreTitle', { n: r.revision }), message: t('restoreMessage') }))) return;
                        try {
                          const res = await botCall<{ config: BotConfig }>('bots.promptRestore', { id: botId, revision: r.revision });
                          setRow({ ...row, config: res.config });
                          const pr = await botCall<{ revisions: PromptRevision[] }>('bots.prompts', { id: botId });
                          setRevisions(pr.revisions ?? []);
                          toast(t('restored', { n: res.config.promptRevision }));
                        } catch (e) {
                          errorToast(e);
                        }
                      }}
                    >
                      {t('restoreRevision')}
                    </button>
                  )}
                  {diffOf === r.revision && (
                    <div className="bot-rev-diff">
                      <PromptDiff
                        from={prev?.sections ?? null}
                        to={r.sections}
                        fromSops={prev?.sops ?? null}
                        toSops={r.sops ?? []}
                      />
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}

        {showPreview &&
          previewData &&
          (() => {
            const botGuides = previewData.guides ?? [];
            const taskGuides = previewData.taskGuides ?? [];
            const guideCount = botGuides.length + taskGuides.length;
            const allGuides = [
              ...botGuides.map((g) => ({ key: `bot:${g.topic}`, g })),
              ...taskGuides.map((g) => ({ key: `task:${g.topic}`, g })),
            ];
            const active = allGuides.find((x) => x.key === selectedGuide) ?? allGuides[0] ?? null;
            return (
              <div className="bot-preview-panel">
                <div className="bot-preview-tabs" role="tablist">
                  <button
                    type="button"
                    role="tab"
                    aria-selected={previewTab === 'stub'}
                    className={`bot-preview-tab ${previewTab === 'stub' ? 'active' : ''}`}
                    onClick={() => setPreviewTab('stub')}
                  >
                    {t('previewTabStub')}
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={previewTab === 'guides'}
                    className={`bot-preview-tab ${previewTab === 'guides' ? 'active' : ''}`}
                    onClick={() => setPreviewTab('guides')}
                  >
                    {t('previewTabGuides', { n: guideCount })}
                  </button>
                </div>

                {previewTab === 'stub' ? (
                  <div className="bot-preview-body">
                    <div className="field">
                      {t('previewBot')}
                      <pre className="bot-preview">{previewData.bot}</pre>
                    </div>
                    {previewData.sopsL0 && previewData.sopsL0.trim() && (
                      <div className="field">
                        {t('previewSopsL0')}
                        <pre className="bot-preview">{previewData.sopsL0}</pre>
                      </div>
                    )}
                    <div className="field">
                      {t('previewTask')}
                      <pre className="bot-preview">{previewData.task}</pre>
                    </div>
                  </div>
                ) : (
                  <div className="bot-preview-body">
                    <div className="bot-guide-pills">
                      {allGuides.map(({ key, g }) => (
                        <button
                          key={key}
                          type="button"
                          className={`pill mono bot-guide-pill ${active?.key === key ? 'active' : ''}`}
                          onClick={() => setSelectedGuide(key)}
                          title={g.title}
                        >
                          {g.topic} · {t('previewGuideChars', { n: g.chars })}
                        </button>
                      ))}
                    </div>
                    {active && (
                      <div className="field">
                        <div className="bot-guide-meta">
                          <strong>{active.g.title}</strong>
                          <span className="muted small"> · {active.g.summary}</span>
                        </div>
                        <pre className="bot-preview">{active.g.content}</pre>
                      </div>
                    )}
                  </div>
                )}
              </div>
            );
          })()}
      </div>

      {/* Section 5: Memories & Notes */}
      <MemoriesCard
        botId={botId}
        config={c}
        memories={memories}
        notes={row.notes}
        onMemoriesChange={loadMemories}
        onNotesSaved={(next) => setRow({ ...row, notes: next })}
      />

      {entry && <RoutinesCard entry={entry} />}
      <StatsCard botId={botId} />
      <EventsCard botId={botId} />

      <div className="card bot-danger">
        <div className="grow">
          <div className="card-title">{t('deleteBot')}</div>
          <p className="muted small">{t('deleteBotMessage')}</p>
        </div>
        <button className="btn" onClick={() => deleteBotWithConfirm(entry ?? { config: c, session: row.session }, src)}>
          <Icon name="trash" size={14} /> {t('deleteBot')}
        </button>
      </div>

      {openRef && (
        <div className="modal-bg bot-ref-bg" onClick={() => setOpenRef(null)}>
          <div className="modal bot-ref-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
            <div className="bot-ref-head">
              <div className="row wrap">
                <span className="pill bot-sop-pill">
                  <Icon name="outline" size={12} /> {openRef.sopName}
                </span>
                <span className="pill mono bot-sop-ver">v{openRef.sopVersion}</span>
                <strong>{openRef.item.title || openRef.item.slug}</strong>
                <span className="pill mono">{openRef.item.slug}</span>
              </div>
              <button className="icon-btn" title={t('close')} aria-label={t('close')} onClick={() => setOpenRef(null)}>
                <Icon name="x" size={16} />
              </button>
            </div>
            <div className="bot-ref-meta muted small">
              {openRef.item.when && (
                <div>
                  <strong>{t('sopRefWhen')}</strong>: {openRef.item.when}
                </div>
              )}
              <div>{t('sopRefReadOnlyHint')}</div>
            </div>
            <pre className="bot-ref-body">{openRef.item.content}</pre>
          </div>
        </div>
      )}
    </div>
  );
}
