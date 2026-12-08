import { useEffect, useState } from 'react';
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
      return tChat('toolRead');
    case 'edit':
    case 'multiedit':
    case 'edit_file':
    case 'update':
    case 'file_change':
    case 'filechange':
      return tChat('toolUpdate');
    case 'write':
    case 'write_file':
      return tChat('toolWrite');
    case 'grep':
    case 'search':
      return tChat('toolGrep');
    case 'glob':
      return tChat('toolGlob');
    case 'webfetch':
    case 'websearch':
    case 'web_search':
      return tChat('toolWebSearch');
    case 'agent':
    case 'task':
    case 'spawn_agent':
    case 'invoke_subagent':
      return tChat('toolTask');
    default:
      return raw;
  }
}

/** Collapse multi-line commands (heredocs etc.) into one line for display; the full text goes in the title */
function oneLine(s: string) {
  return s.replace(/\s+/g, ' ').trim();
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

/** Background task bar above the input box: one line normally, expands to list each task, with live summary, inspect/output and stop */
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

  return (
    <div className={`bg-tasks ${open ? 'open' : ''}`}>
      <button className="bg-tasks-head" onClick={() => setOpen(!open)}>
        <span className="spinner" />
        <span className="bg-tasks-count">{tx('backgroundTaskS', { length: tasks.length })}</span>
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
          const isSub = t.inspectable || t.kind === 'local_agent';
          const activeView = isSub && isSubagentViewing(subUi, t.id);
          const hasLiveSummary = isSub && !!(t.activity || t.activityDetail || t.toolUses || t.totalTokens);
          return (
            <div key={t.id} className={`bg-task ${activeView ? 'viewing' : ''}`}>
              <div className="bg-task-row">
                <Icon name={t.kind === 'local_bash' ? 'terminal' : t.kind === 'timer' ? 'clock' : 'chat'} size={14} />
                <span className="bg-task-kind">{kindLabel(t.kind)}</span>
                <div className="bg-task-main">
                  <span className="bg-task-desc truncate" title={`${t.description}\n${t.id}`}>
                    {oneLine(t.description || t.id)}
                  </span>
                  {hasLiveSummary && (
                    <div className="bg-task-live">
                      {t.activity && (
                        <span className="bg-live-pill">
                          <span className="spinner mini" />
                          <span>{activityLabel(t.activity)}</span>
                        </span>
                      )}
                      {t.activityDetail && (
                        <span className="bg-live-detail truncate" title={t.activityDetail}>
                          {oneLine(t.activityDetail)}
                        </span>
                      )}
                      {t.toolUses != null && t.toolUses > 0 && (
                        <span className="bg-live-stat">{tx('stepsCount', { count: t.toolUses })}</span>
                      )}
                      {t.totalTokens != null && t.totalTokens > 0 && (
                        <span className="bg-live-stat">{fmtCompactTokens(t.totalTokens)}</span>
                      )}
                    </div>
                  )}
                </div>
                <span className="muted small bg-task-elapsed">{fmtSubagentElapsed(now - t.startedAt)}</span>
                {isSub ? (
                  <button
                    type="button"
                    className={`btn small bg-inspect-btn ${activeView ? 'active' : ''}`}
                    onClick={() =>
                      openSubagentInspector(hostId, info.id, {
                        taskId: t.id,
                        title: oneLine(t.description || t.id),
                        tool: info.tool,
                        status: 'running',
                      })
                    }
                  >
                    <Icon name="eye" size={12} />
                    <span>{activeView ? tx('viewing') : tx('inspect')}</span>
                  </button>
                ) : (
                  t.outputFile && (
                    <button
                      type="button"
                      className="btn small"
                      onClick={() => setViewingOutput(viewingOutput === t.id ? null : t.id)}
                    >
                      {viewingOutput === t.id ? tx('hide') : tx('output')}
                    </button>
                  )
                )}
                {!t.unstoppable && (
                  <button type="button" className="btn small danger-ghost" onClick={() => void stop(t)}>
                    {tx('stop')}
                  </button>
                )}
              </div>
              {!isSub && viewingOutput === t.id && t.outputFile && <TaskOutput hostId={hostId} path={t.outputFile} />}
            </div>
          );
        })}
    </div>
  );
}
