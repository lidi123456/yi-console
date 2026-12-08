import { type MouseEvent, useEffect, useState } from 'react';
import { bgTasksHeaderKind, formatActivityDetail, isSubagentBgTask, oneLine } from '../bgTaskFormat';
import { getT, useLang } from '../i18n';
import { errorToast } from '../store';
import {
  fmtCompactTokens,
  fmtSubagentElapsed,
  isSubagentViewing,
  openSubagentInspector,
  useSessionSubagentUi,
} from '../subagentTab';
import { rpc } from '../transport';
import type { BackgroundTask, SessionInfo } from '../types';
import { Icon } from './Icon';

const tx = getT('bgTasks');
const tChat = getT('chatView');
const tUtil = getT('util');

function kindLabel(k: string) {
  switch (k) {
    case 'local_bash':
      return tx('bashCommand');
    case 'local_agent':
      return tx('subagent');
    case 'remote_agent':
      return tx('remoteAgent');
    case 'workflow':
      return tx('workflow');
    case 'timer':
      return tx('timer');
    default:
      return k;
  }
}

function activityLabel(raw: string): string {
  switch (raw.toLowerCase()) {
    case 'bash':
    case 'run_command':
    case 'command_execution':
    case 'commandexecution':
    case 'shell':
      return tChat('toolBash');
    case 'read':
    case 'read_file':
    case 'view_file':
      return tChat('toolRead');
    case 'edit':
    case 'multiedit':
    case 'edit_file':
    case 'replace_file_content':
    case 'multi_replace_file_content':
    case 'update':
    case 'file_change':
    case 'filechange':
      return tChat('toolUpdate');
    case 'write':
    case 'write_file':
    case 'write_to_file':
      return tChat('toolWrite');
    case 'grep':
    case 'grep_search':
    case 'search':
      return tChat('toolGrep');
    case 'glob':
    case 'find_by_name':
      return tChat('toolGlob');
    case 'ls':
    case 'list_dir':
      return tChat('toolLS');
    case 'webfetch':
    case 'read_url_content':
      return tChat('toolFetch');
    case 'websearch':
    case 'web_search':
    case 'search_web':
      return tChat('toolWebSearch');
    case 'agent':
    case 'task':
    case 'spawn_agent':
    case 'invoke_subagent':
      return tChat('toolTask');
    case 'todowrite':
    case 'update_steps':
      return tChat('todo');
    default:
      return raw;
  }
}

/** Background task output: read the tail of the output file, refreshing every 2 s while open */
function TaskOutput({ hostId, path }: { hostId: string; path: string }) {
  const [text, setText] = useState<string | null>(null);
  useEffect(() => {
    let alive = true;
    const load = () =>
      rpc<{ content: string; truncated: boolean }>(hostId, 'fs.read', { path, tail: true })
        .then((r) => alive && setText(r.content.split('\n').slice(-200).join('\n')))
        .catch(() => alive && setText(''));
    load();
    const t = setInterval(load, 2000);
    return () => {
      alive = false;
      clearInterval(t);
    };
  }, [hostId, path]);
  return <pre className="mono bg-output">{text === null ? tx('loading') : text || tx('noOutputYet')}</pre>;
}

function buildTaskTooltip(t: BackgroundTask, isSub: boolean, detailText: string): string {
  const lines: string[] = [];
  const desc = t.description?.trim();
  if (desc) lines.push(desc);
  if (isSub) {
    const stepParts: string[] = [];
    if (t.activity) stepParts.push(activityLabel(t.activity));
    if (detailText) stepParts.push(detailText);
    if (stepParts.length) {
      lines.push(stepParts.join(' · '));
    } else {
      lines.push(t.toolUses && t.toolUses > 0 ? tx('runningInBackground') : tx('thinking'));
    }
    const statParts: string[] = [];
    if (t.toolUses != null && t.toolUses > 0) statParts.push(tx('stepsCount', { count: t.toolUses }));
    if (t.totalTokens != null && t.totalTokens > 0) {
      statParts.push(tx('tokensCompact', { value: fmtCompactTokens(t.totalTokens) }));
    }
    if (statParts.length) lines.push(statParts.join(' · '));
  } else {
    lines.push(`${kindLabel(t.kind)} · ${tx('runningInBackground')}`);
  }
  if (!desc || desc !== t.id) lines.push(t.id);
  return lines.join('\n');
}

/** Background task bar above the input box: one line normally, expands to a compact single-line row per task */
export function BgTasks({ hostId, info }: { hostId: string; info: SessionInfo }) {
  useLang();
  const tasks = info.backgroundTasks ?? [];
  const subUi = useSessionSubagentUi(hostId, info.id);
  const [open, setOpen] = useState(false);
  const [viewingOutput, setViewingOutput] = useState<string | null>(null);
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!tasks.length) return;
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [tasks.length]);
  if (!tasks.length) return null;

  const stop = async (t: BackgroundTask) => {
    try {
      await rpc(hostId, 'session.stopTask', { sessionId: info.id, taskId: t.id });
    } catch (e) {
      errorToast(e);
    }
  };

  const headerKind = bgTasksHeaderKind(tasks);
  const headerLabel =
    headerKind === 'subagents'
      ? tx('runningSubagents', { count: tasks.length })
      : headerKind === 'commands'
        ? tx('backgroundTaskS', { length: tasks.length })
        : tx('runningTasks', { count: tasks.length });

  return (
    <div className={`bg-tasks ${open ? 'open' : ''}`}>
      <button type="button" className="bg-tasks-head" onClick={() => setOpen(!open)} aria-expanded={open}>
        <span className="spinner" />
        <span className="bg-tasks-count">{headerLabel}</span>
        {!open && (
          <span className="bg-tasks-sum truncate" title={tasks.map((t) => t.description || t.id).join('\n')}>
            {tasks.map((t) => oneLine(t.description || t.id)).join(tUtil('listSep'))}
          </span>
        )}
        {!open && tasks.length === 1 && <span className="bg-tasks-time">{fmtSubagentElapsed(now - tasks[0].startedAt)}</span>}
        <span className={`chev ${open ? 'open' : ''}`}>
          <Icon name="chevron" size={12} />
        </span>
      </button>
      {open &&
        tasks.map((t) => {
          const isSub = isSubagentBgTask(t);
          const isBash = t.kind === 'local_bash';
          const activeView = isSub && isSubagentViewing(subUi, t.id);
          const detailText = isSub ? formatActivityDetail(t.activityDetail, info.cwd) : '';
          const tooltip = buildTaskTooltip(t, isSub, detailText);
          const hasSteps = isSub && t.toolUses != null && t.toolUses > 0;
          const elapsed = fmtSubagentElapsed(now - t.startedAt);
          const canToggleOutput = !isSub && !!t.outputFile;
          const rowClickable = isSub || canToggleOutput;
          const inspectLabel = activeView ? tx('viewing') : tx('inspect');
          const outputLabel = viewingOutput === t.id ? tx('hide') : tx('output');

          const openSub = () =>
            openSubagentInspector(hostId, info.id, {
              taskId: t.id,
              title: oneLine(t.description || t.id),
              tool: info.tool,
              status: 'running',
            });
          const toggleOutput = () => setViewingOutput((cur) => (cur === t.id ? null : t.id));
          const onRowClick = (e: MouseEvent<HTMLDivElement>) => {
            if (!rowClickable) return;
            if ((e.target as HTMLElement | null)?.closest('button')) return;
            if (window.getSelection()?.toString()) return;
            if (isSub) openSub();
            else toggleOutput();
          };

          return (
            <div key={t.id} className={`bg-task ${activeView ? 'viewing' : ''}`}>
              <div
                className={`bg-task-row ${rowClickable ? 'clickable' : ''}`}
                title={tooltip}
                onClick={onRowClick}
              >
                <span className={`bg-task-ico ${isSub ? 'is-sub' : 'is-kind'}`} aria-hidden="true">
                  {isSub ? (
                    <span className="bg-live-dot" />
                  ) : (
                    <Icon
                      name={isBash ? 'terminal' : t.kind === 'timer' ? 'clock' : t.kind === 'workflow' ? 'play' : 'chat'}
                      size={12}
                    />
                  )}
                </span>
                <span className={`bg-task-title truncate ${isBash ? 'mono' : ''}`}>
                  {oneLine(t.description || t.id)}
                </span>
                <span className="bg-task-meta">
                  {hasSteps && (
                    <>
                      <span className="bg-task-steps">{tx('stepsCount', { count: t.toolUses! })}</span>
                      <span className="bg-task-sep" aria-hidden="true"> · </span>
                    </>
                  )}
                  <span className="bg-task-elapsed">{elapsed}</span>
                </span>
                <div className="bg-task-acts">
                  {isSub ? (
                    <button
                      type="button"
                      className={`btn xs bg-inspect-btn ${activeView ? 'active' : ''}`}
                      aria-label={inspectLabel}
                      onClick={(e) => {
                        e.stopPropagation();
                        openSub();
                      }}
                    >
                      <Icon name="eye" size={12} />
                      <span className="bg-btn-label">{inspectLabel}</span>
                    </button>
                  ) : (
                    canToggleOutput && (
                      <button
                        type="button"
                        className={`btn xs bg-inspect-btn ${viewingOutput === t.id ? 'active' : ''}`}
                        aria-label={outputLabel}
                        onClick={(e) => {
                          e.stopPropagation();
                          toggleOutput();
                        }}
                      >
                        <Icon name="eye" size={12} />
                        <span className="bg-btn-label">{outputLabel}</span>
                      </button>
                    )
                  )}
                  {!t.unstoppable && (
                    <button
                      type="button"
                      className="btn xs danger-ghost bg-stop-btn"
                      onClick={(e) => {
                        e.stopPropagation();
                        void stop(t);
                      }}
                    >
                      {tx('stop')}
                    </button>
                  )}
                </div>
              </div>
              {canToggleOutput && viewingOutput === t.id && t.outputFile && <TaskOutput hostId={hostId} path={t.outputFile} />}
            </div>
          );
        })}
    </div>
  );
}
