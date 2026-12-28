import { memo, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { extractNoteArtifactMeta, type NoteArtifactCardMeta } from '../../chatNoteParse';
import { writeClipboard } from '../../clipboard';
import { countDiffLines } from '../../diffLines';
import { getT, useLang } from '../../i18n';
import { effectiveNotesSrc } from '../../notes';
import { noteTabPath } from '../../noteTabPath';
import { serverTsToLocal } from '../../sessionStream';
import { navigate, openFileInPanel, toast, useStore } from '../../store';
import { openSubagentInspector } from '../../subagentTab';
import { isSendMessageTool, resolveToolSubagentId } from '../../subagentTaskId';
import { isToolFailed } from '../../toolOutput';
import type { SessionInfo, TurnCheckpoint } from '../../types';
import { isMobile } from '../../util';
import { DiffView } from '../DiffView';
import { ENGINE_ORIGIN, EngineNote, OWNER_SYNC_ORIGIN, splitLeadingEngineBlocks, summarizeEngineText } from '../EngineNote';
import { Icon } from '../Icon';
import { openMenu } from '../Overlay';
import { BgTaskNote, DesktopAction, DesktopShots, Plan, fmtDur, useNow } from './cards';
import { SubagentCtx, type Item, type RunItem } from './contexts';
import { InlineCopyBtn, Markdown } from './markdown';
import { KIND_ICON, baseName, desktopStatus, formatToolInput, isSubagentTool, shownToolName, toolView } from './toolMeta';

const t = getT('chatView');
const tBots = getT('bots');

type SubagentInspectTarget = {
  hostId: string;
  sessionId: string;
  taskId: string;
  tool?: SessionInfo['tool'];
  live: boolean;
};

/** 3A wrapper mounted ONLY for parent Task/Agent/spawn_agent/invoke_subagent rows (outside SubagentView) so ordinary tools never subscribe to backgroundTasks. */
function ModernTaskTool({ it, active, cwd }: { it: Item & { k: 'tool' }; active: boolean; cwd?: string }) {
  const { hostId, sessionId, tool } = useContext(SubagentCtx);
  const agents = useStore((st) => (hostId ? st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents : undefined));
  const staticId = resolveToolSubagentId(it, null, tool, agents);
  const liveMatchId = useStore((st) => {
    if (!hostId || !sessionId) return '';
    const bg = st.sessions[hostId]?.find((s) => s.id === sessionId)?.backgroundTasks;
    if (!bg?.length) return '';
    const matches = bg.filter(
      (b) => (b.inspectable || b.kind === 'local_agent') && (b.toolUseId === it.id || (staticId && b.id === staticId)),
    );
    return matches.length === 1 ? matches[0].id : '';
  });
  const subTaskId = resolveToolSubagentId(it, liveMatchId || null, tool, agents);
  const subInspect: SubagentInspectTarget | null =
    subTaskId && hostId && sessionId ? { hostId, sessionId, taskId: subTaskId, tool, live: !!liveMatchId } : null;
  return <ModernToolBody it={it} active={active} cwd={cwd} subInspect={subInspect} />;
}

/** One tool call in a group: icon + localized name + key argument; bound subagent rows click directly to inspect, others toggle inline detail */
const ModernTool = memo(function ModernTool({ it, active, cwd }: { it: Item & { k: 'tool' }; active: boolean; cwd?: string }) {
  const { inSubagentView } = useContext(SubagentCtx);
  if (!inSubagentView && shownToolName(it) === 'Task' && !isSendMessageTool(it)) {
    return <ModernTaskTool it={it} active={active} cwd={cwd} />;
  }
  return <ModernToolBody it={it} active={active} cwd={cwd} />;
});

function ModernToolBody({
  it,
  active,
  cwd,
  subInspect,
}: {
  it: Item & { k: 'tool' };
  active: boolean;
  cwd?: string;
  subInspect?: SubagentInspectTarget | null;
}) {
  const [lang] = useLang();
  const { inSubagentView } = useContext(SubagentCtx);
  const [open, setOpen] = useState(false);
  const v = useMemo(() => toolView(it, cwd), [it, it.result, it.title, it.input, it.diffs, it.desktop, cwd, lang]);
  const running = !it.result && active;
  const desc = v.kind === 'read' || v.kind === 'edit' ? baseName(v.arg) : v.arg;
  const stat = useMemo(() => {
    if (v.kind !== 'edit' || !it.diffs.length) return null;
    let add = 0;
    let del = 0;
    for (const d of it.diffs) {
      const c = countDiffLines(d);
      add += c.add;
      del += c.del;
    }
    return { add, del };
  }, [v.kind, it.diffs]);
  const out = v.parsed.text;
  // Format pretty-printed tool input only when expanded so collapsed rows skip expensive `JSON.stringify`.
  const input = useMemo(() => (open ? formatToolInput(it, v.kind, v.shown) : ''), [open, it, v.kind, v.shown]);
  const baseTitle = v.arg || it.title || it.name;
  const openSubagent = () => {
    if (!subInspect) return;
    const subStatus = subInspect.live
      ? 'running'
      : it.result?.isError
        ? 'failed'
        : it.result
          ? 'completed'
          : running
            ? 'running'
            : 'completed';
    const fallbackInput = open ? input : formatToolInput(it, v.kind, v.shown);
    openSubagentInspector(subInspect.hostId, subInspect.sessionId, {
      taskId: subInspect.taskId,
      title: desc || it.title || v.label,
      tool: subInspect.tool,
      status: subStatus,
      fallbackInput: fallbackInput || undefined,
      fallbackOutput: out || undefined,
      fallbackError: v.err || undefined,
    });
  };
  const handleHeadClick = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (subInspect && !e.altKey) {
      openSubagent();
      return;
    }
    setOpen((prev) => !prev);
  };
  const handleHeadContextMenu = subInspect
    ? (e: React.MouseEvent<HTMLButtonElement>) => {
        e.stopPropagation();
        openMenu(e, [
          { label: t('inspectSubagent'), icon: 'eye', run: openSubagent },
          {
            label: open ? t('hideRawInputOutput') : t('showRawInputOutput'),
            icon: 'code',
            run: () => setOpen((prev) => !prev),
          },
        ]);
      }
    : undefined;
  return (
    <div className={`mt-row ${v.err ? 'err' : ''}`}>
      <button
        type="button"
        className={`mt-head ${subInspect ? 'mt-head-inspect' : ''}`}
        onClick={handleHeadClick}
        onContextMenu={handleHeadContextMenu}
        title={subInspect ? (baseTitle ? `${baseTitle} · ${t('inspectSubagent')}` : t('inspectSubagent')) : baseTitle}
        aria-expanded={subInspect ? (open || undefined) : open}
      >
        <span className="mt-icon">{running ? <span className="spinner mini" /> : <Icon name={v.err ? 'x' : KIND_ICON[v.kind]} size={13} />}</span>
        {!inSubagentView && isSubagentTool(it) && <span className="mt-tag">{t('subagentTag')}</span>}
        <span className="mt-name">{v.label}</span>
        {desc && <span className="mt-desc">{desc}</span>}
        {stat && (stat.add > 0 || stat.del > 0) && (
          <span className="mt-stat">
            {stat.add > 0 && <span className="add">+{stat.add}</span>}
            {stat.del > 0 && <span className="del">-{stat.del}</span>}
          </span>
        )}
        {v.err && <span className="mt-fail">{v.parsed.exitCode ? t('exit', { exitCode: v.parsed.exitCode }) : t('failed')}</span>}
        {!v.err && desktopStatus(it.desktop) && <span className="mt-desc">· {desktopStatus(it.desktop)}</span>}
        {subInspect && (
          <span className="mt-inspect-chev" aria-hidden="true">
            <Icon name="chevron" size={12} />
          </span>
        )}
      </button>
      {open && it.desktop && <DesktopShots ev={it.desktop} />}
      {open && (
        <div className="mt-detail">
          {v.kind === 'edit' && it.diffs.length > 0 ? (
            it.diffs.map((d, i) => <DiffView key={i} diff={d} />)
          ) : (
            <div className="mt-box mono">
              {input && (
                <div className="mt-sec">
                  <div className="mt-box-head">
                    <span className="mt-box-label">{t('input')}</span>
                    <InlineCopyBtn text={input} label={v.kind === 'bash' ? t('copyCommand') : t('copyInput')} size={12} />
                  </div>
                  <pre>{input}</pre>
                </div>
              )}
              {it.result ? (() => {
                const outCopy = v.parsed.tasks ? v.parsed.tasks.map((x) => `${x.done ? '☑' : '☐'} ${x.text}`).join('\n') : out;
                const outShown = v.parsed.tasks ? outCopy : out.split('\n').slice(0, 400).join('\n');
                return (
                  <div className="mt-sec">
                    <div className="mt-box-head">
                      <span className="mt-box-label">{t('output')}</span>
                      {outCopy ? <InlineCopyBtn text={outCopy} label={t('copyOutput')} size={12} /> : null}
                    </div>
                    <pre className={v.err ? 'err' : ''}>{outShown || t('noOutput')}</pre>
                  </div>
                );
              })() : (
                <div className="mt-box-label">{running ? t('running') : t('noResult2')}</div>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** One thinking block in a group: spinner or check + "thought" · first sentence; click to see it all */
function ModernThinking({ text, live, truncated }: { text: string; live?: boolean; truncated?: boolean }) {
  useLang();
  const [open, setOpen] = useState(false);
  const has = !!text.trim();
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (live && box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [live, text]);
  return (
    <div className="mt-row mt-think">
      <button className="mt-head" disabled={!has} onClick={() => setOpen(!open)} aria-expanded={open}>
        <span className="mt-icon">{live ? <span className="spinner mini" /> : <span className="ok-icon"><Icon name="check" size={12} /></span>}</span>
        <span className="mt-name">{live ? t('thinking2') : t('thought2')}</span>
        {has && <span className="mt-desc">· {text.replace(/\s+/g, ' ').slice(0, 120)}</span>}
      </button>
      {has && (open || live) && (
        <div className="mt-box mono mt-think-box" ref={box}>
          {truncated && <div className="muted small">… {t('streamTruncatedNotice')}</div>}
          <pre>{text}</pre>
        </div>
      )}
    </div>
  );
}

function isNotesCallTool(it: Item & { k: 'tool' }): boolean {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const norm = (s ?? '').trim().replace(/^Running:\s*/, '');
    if (
      /^(?:mcp__yi_notes__|yi_notes[./]|mcp_yi_notes_|@yi_notes\/)?notes_call$/.test(norm) ||
      /^notes_call \(yi_notes\)$/.test(norm)
    ) {
      return true;
    }
  }
  return false;
}

function collectArtifactCards(tools: (Item & { k: 'tool' })[]): NoteArtifactCardMeta[] {
  const byKey = new Map<string, NoteArtifactCardMeta>();
  for (const tool of tools) {
    if (!isNotesCallTool(tool)) continue;
    if (!tool.result || isToolFailed(tool)) continue;
    const meta = extractNoteArtifactMeta(tool.input, tool.result.output);
    if (!meta) continue;
    byKey.set(`${meta.vaultId}::${meta.path}`, meta);
  }
  return Array.from(byKey.values());
}

function formatArtifactCardBadge(raw: string): string | null {
  const clean = raw.trim();
  if (!clean) return null;
  return clean
    .split(/[_-\s]+/)
    .filter(Boolean)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1).toLowerCase())
    .join(' ');
}

function ChatArtifactCard({
  meta,
  hostId,
  sessionId,
}: {
  meta: NoteArtifactCardMeta;
  hostId?: string;
  sessionId?: string;
}) {
  useLang();
  const isNb = meta.docKind === 'notebook';
  const isHtml = meta.docKind === 'html';
  const isCanvas = meta.docKind === 'canvas';
  const badgeText = meta.pendingId
    ? t('artifactCardPending')
    : meta.artifactType
      ? formatArtifactCardBadge(meta.artifactType)
      : isNb
        ? t('artifactCardNotebook')
        : isHtml
          ? t('artifactCardHtml')
          : isCanvas
            ? t('artifactCardCanvas')
            : null;
  const openRight = (e: React.MouseEvent) => {
    e.preventDefault();
    if ((e.metaKey || e.ctrlKey) || !hostId || !sessionId) {
      navigate({ kind: 'notes', vaultId: meta.vaultId, path: meta.path, src: effectiveNotesSrc() || undefined });
      return;
    }
    openFileInPanel(hostId, sessionId, noteTabPath(meta.vaultId, meta.path));
  };
  const openFull = (e: React.MouseEvent) => {
    e.stopPropagation();
    navigate({ kind: 'notes', vaultId: meta.vaultId, path: meta.path, src: effectiveNotesSrc() || undefined });
  };
  return (
    <div
      className={`chat-artifact-card${isNb ? ' is-notebook' : ''}${isHtml ? ' is-html' : ''}${isCanvas ? ' is-canvas' : ''}${meta.pendingId ? ' is-pending' : ''}`}
      role="button"
      tabIndex={0}
      title={hostId && sessionId ? `${meta.path} · ${t('artifactCardOpenSplit')}` : meta.path}
      onClick={openRight}
      onKeyDown={(e) => {
        if (e.target !== e.currentTarget) return;
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          if ((e.metaKey || e.ctrlKey) || !hostId || !sessionId) {
            navigate({ kind: 'notes', vaultId: meta.vaultId, path: meta.path, src: effectiveNotesSrc() || undefined });
          } else {
            openFileInPanel(hostId, sessionId, noteTabPath(meta.vaultId, meta.path));
          }
        }
      }}
    >
      <span className="chat-artifact-ic" aria-hidden="true">
        <Icon name={isNb ? 'code' : isHtml ? 'globe' : isCanvas ? 'layers' : 'note'} size={15} />
      </span>
      <span className="chat-artifact-body">
        <span className="chat-artifact-head">
          <span className="chat-artifact-title truncate">{meta.title}</span>
          {badgeText && <span className={`chat-artifact-badge${meta.pendingId ? ' is-pending' : ''}`}>{badgeText}</span>}
        </span>
        <span className="chat-artifact-path truncate">{meta.path}</span>
      </span>
      <button
        type="button"
        className="btn xs chat-artifact-open-btn"
        title={t('artifactCardOpenNotes')}
        onClick={openFull}
      >
        <Icon name="external" size={12} />
        <span>{t('artifactCardOpenNotes')}</span>
      </button>
    </div>
  );
}

/** A group of steps: one title line (step-count box + summary + duration); expands automatically while running, collapses when done */
export function ActGroup({
  items,
  running,
  end,
  liveThought,
  liveThoughtTruncated,
  liveStartLocal,
  clockOffsetMs,
  cwd,
  hostId,
  sessionId,
}: {
  items: RunItem[];
  running: boolean;
  /** Time of the first item after this group, used to compute the duration */
  end: number | null;
  liveThought?: string;
  liveThoughtTruncated?: boolean;
  /** Local-clock start timestamp for a pure live-thinking group (when `items` is empty) */
  liveStartLocal?: number | null;
  clockOffsetMs?: number;
  cwd?: string;
  hostId?: string;
  sessionId?: string;
}) {
  useLang();
  const { inSubagentView } = useContext(SubagentCtx);
  const [toggled, setToggled] = useState<boolean | null>(null);
  const open = toggled ?? running;
  const tools = useMemo(() => items.filter((x): x is Item & { k: 'tool' } => x.k === 'tool'), [items]);
  const artifactCards = useMemo(() => collectArtifactCards(tools), [tools]);
  const failed = useMemo(() => {
    let n = 0;
    for (const tool of tools) if (isToolFailed(tool)) n++;
    return n;
  }, [tools]);
  const allSubagentTools = !inSubagentView && tools.length > 0 && tools.every(isSubagentTool);
  const rawStart = items[0]?.ts;
  const now = useNow(running);
  const durMs = running
    ? (() => {
        const startLocal =
          rawStart != null ? serverTsToLocal(rawStart, clockOffsetMs, now) : (liveStartLocal ?? null);
        return startLocal != null && now > startLocal ? now - startLocal : null;
      })()
    : rawStart != null && end != null && end > rawStart
      ? end - rawStart
      : null;
  let summary: string;
  if (running) {
    const cur = [...tools].reverse().find((t) => !t.result);
    if (cur) {
      const v = toolView(cur, cwd);
      const d = v.kind === 'read' || v.kind === 'edit' ? baseName(v.arg) : v.arg;
      summary = d ? t('activeStepWithDetail', { label: v.label, detail: d }) : t('activeStep', { label: v.label });
    } else summary = liveThought != null || items[items.length - 1]?.k === 'thinking' ? t('thinking3') : t('working');
  } else if (!tools.length) summary = t('thought2');
  else if (allSubagentTools)
    summary = failed
      ? t('subagentToolCallsFailed', { length: tools.length, failed })
      : t('subagentToolCalls', { length: tools.length });
  else
    summary = failed
      ? t('toolCallsFailed', { length: tools.length, failed })
      : t('toolCalls', { length: tools.length });
  return (
    <>
      <div className="act-group">
        <button className="ag-head" onClick={() => setToggled(!open)} aria-expanded={open}>
          <span className={`ag-box ${open ? 'open' : ''}`}>
            <span className="ag-chev">
              <Icon name="chevron" size={12} />
            </span>
          </span>
          <span className="ag-sum">
            {summary}
            {durMs != null && durMs >= 1000 && <span className="ag-dur"> · {fmtDur(durMs)}</span>}
          </span>
        </button>
        {open && (
          <div className="ag-body">
            {items.map((x) =>
              x.k === 'tool' ? (
                <ModernTool key={x.key} it={x} active={running} cwd={cwd} />
              ) : (
                <ModernThinking key={x.key} text={x.text} truncated={x.truncated} />
              ),
            )}
            {liveThought != null && <ModernThinking text={liveThought} live truncated={liveThoughtTruncated} />}
          </div>
        )}
      </div>
      {artifactCards.length > 0 && (
        <div className="chat-artifact-list">
          {artifactCards.map((meta) => (
            <ChatArtifactCard key={`${meta.vaultId}::${meta.path}`} meta={meta} hostId={hostId} sessionId={sessionId} />
          ))}
        </div>
      )}
    </>
  );
}

export type BotProcessBlock = {
  k: 'bot_process';
  key: string;
  items: Item[];
  enginePrefixes: string[];
  startTs: number | null;
  endTs: number | null;
  hasFinalReply: boolean;
  running: boolean;
};

export type MBlock =
  | Exclude<Item, RunItem>
  | { k: 'group'; key: string; items: RunItem[]; end: number | null }
  | BotProcessBlock;

/** Compact style: merge adjacent thinking and tool calls into groups; a group ends at the time of the next item that has a timestamp */
export function groupRuns(items: Item[]): MBlock[] {
  const out: MBlock[] = [];
  let run: RunItem[] = [];
  const flush = (next?: Item) => {
    if (!run.length) return;
    const end = next && 'ts' in next && typeof next.ts === 'number' ? next.ts : null;
    out.push({ k: 'group', key: `g${run[0].key}`, items: run, end });
    run = [];
  };
  for (const it of items) {
    if (it.k === 'tool' || it.k === 'thinking') run.push(it);
    else {
      flush(it);
      out.push(it);
    }
  }
  flush();
  return out;
}

/**
 * Bot chat style ("results only, process collapsed"):
 * Folds engine triggers, thinking, tool calls, intermediate narration before tools, and auxiliary
 * cards into one collapsed-by-default single-line disclosure per turn, leaving only human messages
 * and each turn's final assistant reply visible cleanly in the conversation.
 */
export function groupBotTurns(items: Item[], hasLiveText: boolean, hasLiveThought: boolean, busy: boolean): MBlock[] {
  // Split timeline into logical turns
  const turns: Item[][] = [];
  let cur: Item[] = [];
  for (const it of items) {
    if (it.k === 'user' && cur.length > 0) {
      turns.push(cur);
      cur = [];
    }
    cur.push(it);
    if (it.k === 'turn') {
      turns.push(cur);
      cur = [];
    }
  }
  if (cur.length > 0) turns.push(cur);

  const out: MBlock[] = [];
  for (let ti = 0; ti < turns.length; ti++) {
    const turn = turns[ti];
    const hasTurnEnd = turn.some((x) => x.k === 'turn');
    const isRunningTurn = ti === turns.length - 1 && busy && !hasTurnEnd;

    // Decide which `text` item (if any) is the visible final reply of this turn
    let finalTextIdx = -1;
    if (!(isRunningTurn && hasLiveText)) {
      for (let i = turn.length - 1; i >= 0; i--) {
        if (turn[i].k === 'text') {
          // If the turn is still running and thinking/tools happened after this text, treat it as intermediate narration
          const hasWorkAfter =
            isRunningTurn &&
            (hasLiveThought ||
              turn.slice(i + 1).some((x) => x.k === 'tool' || x.k === 'thinking'));
          if (!hasWorkAfter) finalTextIdx = i;
          break;
        }
      }
    }

    const humanHeads: MBlock[] = [];
    const procItems: Item[] = [];
    const enginePrefixes: string[] = [];
    const visibleTail: MBlock[] = [];
    const turnInteractions: MBlock[] = [];
    let startTs: number | null = null;
    let endTs: number | null = null;

    for (let i = 0; i < turn.length; i++) {
      const it = turn[i];
      if ('ts' in it && typeof it.ts === 'number') {
        if (startTs === null) startTs = it.ts;
        endTs = it.ts;
      }

      if (it.k === 'user') {
        if (it.origin === ENGINE_ORIGIN) {
          procItems.push(it);
        } else {
          if (it.origin === OWNER_SYNC_ORIGIN) {
            const sp = splitLeadingEngineBlocks(it.text);
            if (sp?.prefix) enginePrefixes.push(sp.prefix);
          }
          humanHeads.push(it);
        }
        continue;
      }

      if (i === finalTextIdx) {
        visibleTail.push(it as Exclude<Item, RunItem>);
        continue;
      }

      if (it.k === 'turn') {
        // Keep turn footer only when there is a visible final reply or an abnormal stop reason
        if (finalTextIdx >= 0 || it.reason) {
          visibleTail.push(it);
        }
        continue;
      }

      // Unresolved interactive prompts and errors stay visible so user never misses required actions
      if (it.k === 'perm' && !it.resolved) {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'text' && it.ask && it.ask.answer === undefined) {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'note' && it.tone === 'err') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'handoff' || it.k === 'account_switched' || it.k === 'limit') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'memory' && (it.ev.action === 'pending_save' || it.ev.action === 'pending_delete')) {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'console_action' && it.ev.status === 'pending') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'connector_offer' || it.k === 'bot_memory_receipt') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'bot_interaction') {
        turnInteractions.push(it);
        continue;
      }

      // Everything else (thinking, tools, intermediate text, engine triggers, plan, bgdone, desktop, compact, resolved cards) folds into process
      procItems.push(it);
    }

    for (const h of humanHeads) out.push(h);

    // Hide pure `<onboarding>` trigger when no actual thinking/tools occurred, so new Bot greets cleanly with zero chrome
    const onboardingOnly =
      enginePrefixes.length === 0 &&
      procItems.length === 1 &&
      procItems[0].k === 'user' &&
      procItems[0].origin === ENGINE_ORIGIN &&
      summarizeEngineText(procItems[0].text).onboardingOnly;

    const hasFinalReply = finalTextIdx >= 0 || (isRunningTurn && hasLiveText);
    const needsFold =
      (!onboardingOnly && (procItems.length > 0 || enginePrefixes.length > 0)) ||
      (isRunningTurn && hasLiveThought);

    if (needsFold) {
      out.push({
        k: 'bot_process',
        key: `bp-${turn[0]?.key ?? ti}`,
        items: procItems,
        enginePrefixes,
        startTs,
        endTs,
        hasFinalReply,
        running: isRunningTurn && !hasLiveText,
      });
    }

    for (const v of visibleTail) out.push(v);
    for (const inter of turnInteractions) out.push(inter);
  }
  return out;
}

/** Single collapsed-by-default process line in Bot chat; expands on demand to inspect engine notes, thinking, tools & intermediate text. */
export function BotProcessFold({
  block,
  liveThought,
  liveThoughtTruncated,
  clockOffsetMs,
  startTsIsLocal,
  cwd,
  hostId,
  sessionId,
}: {
  block: BotProcessBlock;
  liveThought?: string;
  liveThoughtTruncated?: boolean;
  clockOffsetMs?: number;
  startTsIsLocal?: boolean;
  cwd?: string;
  hostId?: string;
  sessionId?: string;
}) {
  useLang();
  const [open, setOpen] = useState(false);
  const now = useNow(block.running);
  const tools = useMemo(
    () => block.items.filter((x): x is Item & { k: 'tool' } => x.k === 'tool'),
    [block.items],
  );
  const artifactCards = useMemo(() => collectArtifactCards(tools), [tools]);
  const thoughts = block.items.filter((x) => x.k === 'thinking').length + (liveThought?.trim() ? 1 : 0);
  const engineUser = block.items.find((x): x is Item & { k: 'user' } => x.k === 'user' && x.origin === ENGINE_ORIGIN);
  const engineInfo = engineUser ? summarizeEngineText(engineUser.text) : null;
  const stepCount =
    tools.length +
    thoughts +
    block.items.filter((x) => x.k === 'text' || x.k === 'bgdone' || x.k === 'desktop').length;
  const durMs = (() => {
    if (block.startTs == null) return 0;
    if (!block.running) return Math.max(0, (block.endTs ?? block.startTs) - block.startTs);
    const startLocal = startTsIsLocal ? block.startTs : serverTsToLocal(block.startTs, clockOffsetMs, now);
    return startLocal != null ? Math.max(0, now - startLocal) : 0;
  })();

  let label: string;
  if (block.running) {
    const activeTool = [...tools].reverse().find((x) => !x.result);
    if (activeTool) {
      const v = toolView(activeTool, cwd);
      label = tBots('botProcessRunningTool', { tool: v.label });
    } else if (stepCount > 0) {
      label = tBots('botProcessRunningSteps', { n: stepCount });
    } else {
      label = tBots('botProcessRunning');
    }
  } else if (!block.hasFinalReply && engineInfo && !engineInfo.onboardingOnly) {
    label =
      stepCount > 0
        ? tBots('botProcessBgSummarySteps', { summary: engineInfo.summary, n: stepCount })
        : tBots('botProcessBgSummary', { summary: engineInfo.summary });
  } else if (stepCount > 0) {
    label = tBots('botProcessSteps', { n: stepCount });
  } else if (engineInfo && !engineInfo.onboardingOnly) {
    label = engineInfo.summary;
  } else {
    label = tBots('botProcessGeneric');
  }

  return (
    <>
      <div className={`bot-proc ${open ? 'open' : ''} ${block.running ? 'running' : ''}`}>
      <button type="button" className="bot-proc-head" onClick={() => setOpen((v) => !v)} aria-expanded={open}>
        <span className="bot-proc-icon">
          {block.running ? <span className="spinner mini" /> : <Icon name="chevron" size={11} />}
        </span>
        <span className="bot-proc-label truncate">{label}</span>
        {durMs >= 1000 && <span className="bot-proc-dur">· {fmtDur(durMs)}</span>}
      </button>
      {open && (
        <div className="bot-proc-body">
          {block.enginePrefixes.map((p, i) => (
            <EngineNote key={`ep-${i}`} text={p} compact />
          ))}
          {block.items.map((x) => {
            if (x.k === 'user' && x.origin === ENGINE_ORIGIN) return <EngineNote key={x.key} text={x.text} compact />;
            if (x.k === 'tool') return <ModernTool key={x.key} it={x} active={block.running} cwd={cwd} />;
            if (x.k === 'thinking') return <ModernThinking key={x.key} text={x.text} truncated={x.truncated} />;
            if (x.k === 'text')
              return (
                <div key={x.key} className="bot-proc-mid-text">
                  <Markdown text={x.text} streaming={x.streaming} />
                </div>
              );
            if (x.k === 'bgdone') return <BgTaskNote key={x.key} it={x} />;
            if (x.k === 'desktop') return <DesktopAction key={x.key} ev={x.ev} hostId={hostId} sessionId={sessionId} />;
            if (x.k === 'plan') return <Plan key={x.key} plan={x.plan} busy={block.running} />;
            if (x.k === 'note') return <div key={x.key} className="muted small">{x.text}</div>;
            return null;
          })}
          {block.running && liveThought?.trim() && <ModernThinking text={liveThought} live truncated={liveThoughtTruncated} />}
        </div>
      )}
      </div>
      {artifactCards.length > 0 && (
        <div className="chat-artifact-list">
          {artifactCards.map((meta) => (
            <ChatArtifactCard key={`${meta.vaultId}::${meta.path}`} meta={meta} hostId={hostId} sessionId={sessionId} />
          ))}
        </div>
      )}
    </>
  );
}

const WAITING_PHRASE_KEYS = [
  'waitingPhrase0',
  'waitingPhrase1',
  'waitingPhrase2',
  'waitingPhrase3',
  'waitingPhrase4',
  'waitingPhrase5',
  'waitingPhrase6',
  'waitingPhrase7',
] as const;

/** Compact-style waiting indicator: dot animation + rotating short phrases + seconds waited */
export function ModernWaiting({ since, starting }: { since: number; starting?: boolean }) {
  const now = useNow(true);
  const [i, setI] = useState(() => Math.floor(Math.random() * WAITING_PHRASE_KEYS.length));
  useEffect(() => {
    const timer = setInterval(
      () => setI((x) => (x + 1 + Math.floor(Math.random() * (WAITING_PHRASE_KEYS.length - 1))) % WAITING_PHRASE_KEYS.length),
      10_000,
    );
    return () => clearInterval(timer);
  }, []);
  const sec = Math.floor((now - since) / 1000);
  return (
    <div className="m-waiting" role="status">
      <span className="dot-matrix" aria-hidden>
        {Array.from({ length: 9 }, (_, k) => (
          <i key={k} style={{ animationDelay: `${[0, 1, 2, 1, 2, 3, 2, 3, 4][k] * 0.14}s` }} />
        ))}
      </span>
      <span>{starting ? t('startingTool') : t(WAITING_PHRASE_KEYS[i % WAITING_PHRASE_KEYS.length])}</span>
      {sec >= 1 && (
        <span className="m-waiting-sec">
          {sec >= 60 ? t('durMinSec', { m: Math.floor(sec / 60), s: sec % 60 }) : t('durSec', { s: sec })}
        </span>
      )}
      {sec >= 60 && (
        <span className="m-waiting-sec">
          {isMobile()
            ? t('slowResponseTapStopTo')
            : t('slowResponsePressEscTo')}
        </span>
      )}
    </div>
  );
}

export function fullTime(ms: number) {
  const t = new Date(ms);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${t.getFullYear()}-${p(t.getMonth() + 1)}-${p(t.getDate())} ${p(t.getHours())}:${p(t.getMinutes())}`;
}

/** Compact-style action row under each reply: left-aligned copy, quiet duration/cost metadata, and hover timestamp; detailed tokens live in the tooltip */
export function ModernTurnFooter({
  it,
  latest,
  checkpoint,
  onOpenTurnDiff,
  onBringBack,
  onSelectText,
  onSaveNote,
}: {
  it: Item & { k: 'turn' };
  latest: boolean;
  checkpoint?: TurnCheckpoint;
  onOpenTurnDiff?: (turn: number) => void;
  onBringBack?: (text: string) => void;
  onSelectText?: (text: string) => void;
  onSaveNote?: (text: string) => void;
}) {
  useLang();
  const u = it.usage;
  const parts: string[] = [];
  if (it.ms != null && it.ms >= 0) parts.push(`${t('took')} ${fmtDur(it.ms)}`);
  if (u) {
    if (u.costUsd) parts.push(`$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}`);
    if (u.credits) parts.push(`${u.credits.toFixed(2)} credits`);
  }
  const tipLines: string[] = [];
  if (u) {
    tipLines.push(
      t('inputCacheReadCacheWrite', {
        inputTokens: u.inputTokens,
        cacheReadTokens: u.cacheReadTokens,
        cacheWriteTokens: u.cacheWriteTokens,
        outputTokens: u.outputTokens,
      }),
    );
  }
  if (it.model) tipLines.push(it.model);
  tipLines.push(fullTime(it.ts));
  const tip = tipLines.join('\n');
  return (
    <div className={`m-actions ${latest ? 'latest' : ''}`}>
      {it.reason && <span className="attn-text">{it.reason}</span>}
      {it.text && (
        <>
          {onBringBack && (
            <button
              type="button"
              className="turn-bring-btn"
              title={t('bringBackThisReply')}
              onClick={() => onBringBack(it.text)}
            >
              <Icon name="back" size={12} />
              <span>{t('bringBackThisReply')}</span>
            </button>
          )}
          <button
            className="m-act-btn"
            title={t('copyThisReply')}
            aria-label={t('copyThisReply')}
            onClick={async () => toast((await writeClipboard(it.text)) ? t('copied') : t('copyFailed'))}
          >
            <Icon name="copy" size={14} />
          </button>
          {onSaveNote && (
            <button
              type="button"
              className="m-act-btn"
              title={getT('notes')('saveAsNote')}
              aria-label={getT('notes')('saveAsNote')}
              onClick={() => onSaveNote(it.text)}
            >
              <Icon name="note" size={14} />
            </button>
          )}
          {onSelectText && (
            <button
              type="button"
              className="m-act-btn mobile-select-btn"
              title={t('selectText')}
              aria-label={t('selectText')}
              onClick={() => onSelectText(it.text)}
            >
              <Icon name="text" size={14} />
            </button>
          )}
        </>
      )}
      {parts.length > 0 && (
        <span className="m-act-meta" title={tip}>
          {parts.join(' · ')}
        </span>
      )}
      {checkpoint && checkpoint.filesChanged > 0 && checkpoint.endRef && onOpenTurnDiff && (
        <button type="button" className="turn-ckpt-btn" title={t('viewTurnDiff')} onClick={() => onOpenTurnDiff(checkpoint.turn)}>
          <span>{t('turnFilesChanged', { count: checkpoint.filesChanged })}</span>
          <span className="ls-a">+{checkpoint.added}</span>
          <span className="ls-d">−{checkpoint.deleted}</span>
        </button>
      )}
      <span className="m-act-time">{fullTime(it.ts)}</span>
    </div>
  );
}
