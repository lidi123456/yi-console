import { createCompactTracker } from '../../compactTimeline';
import { applyGatewayEvent, claimEarlyGatewayForTool, type PendingGateway } from '../../gatewayFold';
import { getT, trErr } from '../../i18n';
import { PlanTracker } from '../../plan';
import { SCHEDULE_ORIGIN } from '../../scheduleMessage';
import { liveIdMatches } from '../../sessionStream';
import type { HubEvent, Usage } from '../../types';
import { ENGINE_ORIGIN } from '../EngineNote';
import type { AsyncAsk, Item } from './contexts';
import { desktopControlText, NORMAL_END, reasonText } from './toolMeta';

const t = getT('chatView');

/** hideCompactCmd: when the tool reports compaction progress (Claude, Codex, Cursor's emulated one, Antigravity), don't show the user's "/compact" bubble */
export function buildItems(events: HubEvent[], hideCompactCmd = false, allowPostTurnCompact = false): { items: Item[]; activeCompactKey: string | null } {
  const items: Item[] = [];
  const compact = createCompactTracker(allowPostTurnCompact);
  const tools = new Map<string, Item & { k: 'tool' }>();
  const desktopTools = new Map<string, Item & { k: 'tool' }>();
  // Gateway actions that started or settled before their tool row arrived (preserving first-seen order within a turn)
  const earlyGateways: PendingGateway[] = [];
  const perms = new Map<string, Item & { k: 'perm' }>();
  const consoleActions = new Map<string, Item & { k: 'console_action' }>();
  const botInteractions = new Map<string, Item & { k: 'bot_interaction' }>();
  let planIdx = -1;
  const adjustPlanIdx = (removedIdx: number) => {
    if (planIdx > removedIdx) planIdx--;
    else if (planIdx === removedIdx) planIdx = -1;
  };
  const planner = new PlanTracker();
  // The current turn: starts at the first user message after the previous turn ended
  let turnStart: number | null = null;
  let turnUsage: Usage | null = null;
  let turnTools = 0;
  let turnTexts: string[] = [];
  let exitNote: Extract<Item, { k: 'note' }> | null = null;
  let openAsk: AsyncAsk | null = null;
  for (const e of events) {
    const key = `e${e.seq}`;
    // Keep only the latest task list, positioned at its last update; if the list is cleared, keep the previous one
    if (planner.feed(e) && planner.plan) {
      if (planIdx >= 0) items.splice(planIdx, 1);
      items.push({ k: 'plan', key: `p${e.seq}`, seq: e.seq, plan: planner.plan });
      planIdx = items.length - 1;
    }
    switch (e.kind) {
      case 'computer_use':
      case 'browser_use': {
        if (e.status === 'control') {
          items.push({ k: 'note', key: `desktop-${e.actionId}`, seq: e.seq, tone: 'muted', text: desktopControlText(e) });
          break;
        }
        // A desktop action is the AI tool's own MCP call seen from the gateway: fold it into that tool row
        // as an ordinary tool step. Match by server and tool name first; otherwise take the
        // latest call of this turn still waiting for its result, since the gateway action runs inside it
        // (CodeBuddy calls MCP tools through a DeferExecuteTool wrapper whose name and input don't say which).
        // Unmatched ones wait in earlyGateways (and render standalone once settled/with screenshots) until a matching tool_call arrives.
        applyGatewayEvent<Item & { k: 'tool' }>(items, earlyGateways, desktopTools, e, adjustPlanIdx);
        break;
      }
      case 'user_message':
        // The first human message after an async question is its answer (never engine or unattended schedule triggers)
        if (openAsk && e.origin !== ENGINE_ORIGIN && e.origin !== SCHEDULE_ORIGIN) {
          openAsk.answer = e.text;
          openAsk = null;
        }
        if (!(hideCompactCmd && e.text.trim() === '/compact')) {
          items.push({ k: 'user', key, seq: e.seq, text: e.text, ts: e.ts, images: e.images ?? [], origin: e.origin });
        }
        turnStart ??= e.ts;
        break;
      case 'assistant_text':
        items.push({ k: 'text', key, seq: e.seq, ts: e.ts, text: e.text, id: e.id });
        turnTexts.push(e.text);
        break;
      case 'async_question': {
        // Attach to the reply it came with: the answered card replaces that reply in the timeline.
        // Parameter order matters: `e.id` is the base itemId, while `x.id` may carry a `:sealN` suffix.
        let it: (Item & { k: 'text' }) | undefined;
        for (let i = items.length - 1; i >= 0 && !it; i--) {
          const x = items[i];
          if (x.k === 'text' && !!e.id && !!x.id && liveIdMatches(e.id, x.id)) it = x;
        }
        const ask: AsyncAsk = { id: e.id, questions: e.questions };
        if (it) it.ask = ask;
        else items.push({ k: 'text', key, seq: e.seq, ts: e.ts, text: e.questions.map((q) => q.question).join('\n\n'), id: e.id, ask });
        openAsk = ask;
        break;
      }
      case 'thinking':
        items.push({ k: 'thinking', key, seq: e.seq, ts: e.ts, text: e.text });
        break;
      case 'tool_call': {
        const old = tools.get(e.id);
        if (old) {
          old.title = e.title || old.title;
          old.input = e.input ?? old.input;
          if (e.diffs?.length) old.diffs = e.diffs;
          if (!old.desktop) claimEarlyGatewayForTool(items, earlyGateways, desktopTools, old, adjustPlanIdx);
        } else {
          const it: Item & { k: 'tool' } = {
            k: 'tool',
            key,
            seq: e.seq,
            id: e.id,
            ts: e.ts,
            name: e.name,
            title: e.title,
            input: e.input,
            diffs: e.diffs ?? [],
          };
          tools.set(e.id, it);
          items.push(it);
          turnTools++;
          claimEarlyGatewayForTool(items, earlyGateways, desktopTools, it, adjustPlanIdx);
        }
        break;
      }
      case 'tool_result': {
        const t = tools.get(e.id);
        if (t) t.result = { output: e.output, isError: e.isError };
        break;
      }
      case 'permission_request': {
        const it: Item & { k: 'perm' } = {
          k: 'perm',
          key,
          seq: e.seq,
          requestId: e.requestId,
          title: e.title,
          titleDetail: e.titleDetail,
          toolName: e.toolName,
          input: e.input,
          options: e.options,
          questions: e.questions,
        };
        perms.set(e.requestId, it);
        items.push(it);
        break;
      }
      case 'permission_resolved': {
        const p = perms.get(e.requestId);
        if (p) {
          p.resolved = e.optionId;
          p.answers = e.answers;
        }
        break;
      }
      case 'error':
        items.push({ k: 'note', key, seq: e.seq, text: trErr(e.message, e.detail), tone: 'err' });
        break;
      case 'system': {
        const d = e.detail;
        if (
          d &&
          (d.key === 'bgTask.completed' ||
            d.key === 'bgTask.failed' ||
            d.key === 'bgTask.stopped' ||
            d.key === 'bgTask.other')
        ) {
          const s =
            d.key === 'bgTask.completed'
              ? 'done'
              : d.key === 'bgTask.failed'
                ? 'failed'
                : d.key === 'bgTask.stopped'
                  ? 'stopped'
                  : 'other';
          const sub = Boolean(d.params?.subagent);
          const rawStatus = typeof d.params?.status === 'string' ? d.params.status.trim() : '';
          const label =
            s === 'done'
              ? t(sub ? 'subagentTaskDone' : 'backgroundTaskDone')
              : s === 'failed'
                ? t(sub ? 'subagentTaskFailed' : 'backgroundTaskFailed')
                : s === 'stopped'
                  ? t(sub ? 'subagentTaskStopped' : 'backgroundTaskStopped')
                  : t('backgroundTask', { v: rawStatus });
          const rawWhat = typeof d.params?.what === 'string' ? d.params.what : e.text;
          const what = rawWhat.replace(/\s+/g, ' ').trim();
          const taskId = typeof d.params?.taskId === 'string' && d.params.taskId.trim() ? d.params.taskId.trim() : undefined;
          items.push({ k: 'bgdone', key, seq: e.seq, status: s, label, what, subagent: sub, taskId });
        } else {
          // Fallback for events without structured detail (English format)
          const bg = /^Background task\s+(completed|failed|stopped|\S+?):\s*([\s\S]*)$/.exec(e.text.trim());
          if (bg) {
            const s =
              bg[1] === 'completed'
                ? 'done'
                : bg[1] === 'failed'
                  ? 'failed'
                  : bg[1] === 'stopped'
                    ? 'stopped'
                    : 'other';
            const sub = /^subagent /.test(bg[2]);
            const label =
              s === 'done'
                ? t(sub ? 'subagentTaskDone' : 'backgroundTaskDone')
                : s === 'failed'
                  ? t(sub ? 'subagentTaskFailed' : 'backgroundTaskFailed')
                  : s === 'stopped'
                    ? t(sub ? 'subagentTaskStopped' : 'backgroundTaskStopped')
                    : t('backgroundTask', { v: bg[1].trim() });
            const what = (sub ? bg[2].replace(/^subagent /, '') : bg[2]).replace(/\s+/g, ' ').trim();
            items.push({ k: 'bgdone', key, seq: e.seq, status: s, label, what });
          } else if (d?.key === 'session.retrying' || d?.key === 'session.retryingGeneric') {
            const text = trErr(e.text, d);
            const prev = items[items.length - 1];
            if (prev && prev.k === 'note' && prev.retry) {
              prev.text = text;
            } else {
              items.push({ k: 'note', key, seq: e.seq, text, tone: 'muted', retry: true });
            }
          } else if (e.text.trim() || d) {
            items.push({ k: 'note', key, seq: e.seq, text: trErr(e.text, d), tone: 'muted' });
          }
        }
        break;
      }
      case 'rate_limit': {
        // Later phases update the line of the last hit in place
        let last: (Item & { k: 'limit' }) | undefined;
        for (let i = items.length - 1; i >= 0 && !last; i--) {
          const x = items[i];
          if (x.k === 'limit') last = x;
          else if (x.k === 'user') break;
        }
        if (e.phase === 'hit' || !last) items.push({ k: 'limit', key, seq: e.seq, hit: e.phase === 'hit' ? e : undefined, last: e });
        else last.last = e;
        break;
      }
      case 'handoff':
        compact.close();
        items.push({ k: 'handoff', key, ev: e });
        break;
      case 'account_switched':
        compact.close();
        items.push({ k: 'account_switched', key, ev: e });
        break;
      case 'memory':
        items.push({ k: 'memory', key, ev: e });
        break;
      case 'connector_offer':
        items.push({ k: 'connector_offer', key, ev: e });
        break;
      case 'bot_memory_receipt':
        items.push({ k: 'bot_memory_receipt', key, ev: e });
        break;
      case 'bot_interaction': {
        const existing = botInteractions.get(e.interactionId);
        if (existing) {
          existing.ev = {
            ...e,
            createdAt: existing.ev.createdAt ?? e.createdAt,
          };
        } else {
          const item: Item & { k: 'bot_interaction' } = { k: 'bot_interaction', key, seq: e.seq, ev: e };
          botInteractions.set(e.interactionId, item);
          items.push(item);
        }
        break;
      }
      case 'console_action': {
        const existing = consoleActions.get(e.confirmId);
        if (existing) {
          existing.ev = e;
        } else {
          const item: Item & { k: 'console_action' } = { k: 'console_action', key, seq: e.seq, ev: e };
          consoleActions.set(e.confirmId, item);
          items.push(item);
        }
        break;
      }
      case 'interrupted':
        compact.close();
        items.push({ k: 'note', key, seq: e.seq, text: t('turnCutOffByRestart'), tone: 'muted' });
        break;
      case 'rewound':
        compact.close();
        items.push({
          k: 'note',
          key,
          seq: e.seq,
          text: e.filesRestored ? t('rewoundTurnWithFiles', { turn: e.turn }) : t('rewoundTurnChatOnly', { turn: e.turn }),
          tone: 'muted',
        });
        break;
      case 'compact': {
        const item = compact.onCompact(key, e);
        if (item) items.push(item);
        break;
      }
      case 'status':
        if (e.status === 'starting' || e.status === 'error' || e.status === 'exited') {
          compact.close();
        }
        // The error for an abnormal process exit: if the process was started again afterwards (session resumed, or auto-restarted on send), turn it into a grey "recovered" line instead of red
        if (e.status === 'error') {
          const last = items[items.length - 1];
          exitNote = last?.k === 'note' && last.tone === 'err' ? last : null;
        } else if (exitNote && e.status !== 'exited') {
          exitNote.tone = 'muted';
          exitNote.text = `${exitNote.text.split('\n')[0]}${t('resumed')}`;
          exitNote = null;
        }
        if (e.status === 'exited') {
          items.push({ k: 'note', key, seq: e.seq, text: t('sessionProcessEndedSendingA'), tone: 'muted' });
        }
        break;
      case 'usage': {
        const u = e.usage;
        const t = (turnUsage ??= { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 });
        t.inputTokens += u.inputTokens;
        t.outputTokens += u.outputTokens;
        t.cacheReadTokens += u.cacheReadTokens;
        t.cacheWriteTokens += u.cacheWriteTokens;
        t.costUsd += u.costUsd;
        t.credits += u.credits;
        break;
      }
      case 'turn_end':
        compact.onTurnEnd(e.stopReason);
        items.push({
          k: 'turn',
          key,
          seq: e.seq,
          ms: turnStart != null ? e.ts - turnStart : null,
          ts: e.ts,
          usage: turnUsage,
          tools: turnTools,
          model: e.model,
          reason: e.stopReason && !NORMAL_END.includes(e.stopReason) ? reasonText(e.stopReason) : undefined,
          text: turnTexts.join('\n\n'),
        });
        turnStart = null;
        turnUsage = null;
        turnTools = 0;
        turnTexts = [];
        break;
    }
  }
  return { items, activeCompactKey: compact.active?.key ?? null };
}

/** The latest async question with no user message after it */
export function openAsyncAsk(events: HubEvent[]): AsyncAsk | null {
  let open: AsyncAsk | null = null;
  for (const e of events) {
    if (e.kind === 'async_question') open = { id: e.id, questions: e.questions };
    else if (e.kind === 'user_message' && e.origin !== ENGINE_ORIGIN && e.origin !== SCHEDULE_ORIGIN) open = null;
  }
  return open;
}
