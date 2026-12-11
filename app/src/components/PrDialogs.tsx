import { useEffect, useRef, useState } from 'react';
import { useBack } from '../back';
import { insertOrAppendComposerText, focusComposerAtEnd } from '../composerState';
import { getT, useLang } from '../i18n';
import { skey as sessionKey, toast } from '../store';
import { rpc } from '../transport';
import { Icon } from './Icon';
import { openUrl } from './PortsView';

const tx = getT('filePanel');

export interface ForgeStatusResult {
  available: boolean;
  forge?: 'github' | 'gitlab' | string | null;
  cli?: string | null;
  authenticated?: boolean;
  branch?: string | null;
  pr?: {
    number: number;
    title: string;
    state: string;
    url: string;
    isDraft?: boolean;
    baseBranch?: string | null;
    reviewDecision?: string | null;
    checksSummary?: { total: number; passed: number; failed: number; pending: number } | null;
  } | null;
}

export interface PrCheckItem {
  name: string;
  state: string;
  bucket?: string;
  url?: string | null;
  link?: string | null;
  runId?: string | null;
  jobId?: string | null;
  summary?: string | null;
  description?: string | null;
}

export interface PrCommentItem {
  author: string;
  body: string;
  path?: string | null;
  line?: number | null;
  createdAt?: string | null;
}

/**
 * Compact PR & CI Checks chip for the FilePanel context bar (`PR #128 · CI 1 fail / 4 pass ▾`),
 * expanding into a popover that inspects failing CI logs and review comments and sends them to AI in 1 click.
 */
export function PrStatusBadge({
  hostId,
  cwd,
  sessionId,
  branch,
  onRefreshTrigger,
}: {
  hostId: string;
  cwd: string;
  sessionId?: string;
  branch?: string | null;
  onRefreshTrigger?: number;
}) {
  useLang();
  const [status, setStatus] = useState<ForgeStatusResult | null>(null);
  const [popOpen, setPopOpen] = useState(false);
  const [checks, setChecks] = useState<PrCheckItem[]>([]);
  const [comments, setComments] = useState<PrCommentItem[]>([]);
  const [loadingDetails, setLoadingDetails] = useState(false);
  const [fixingCheck, setFixingCheck] = useState<string | null>(null);
  const wrapRef = useRef<HTMLDivElement>(null);

  useBack(popOpen, () => setPopOpen(false));

  const loadStatus = () => {
    if (!hostId || !cwd) return;
    rpc<ForgeStatusResult>(hostId, 'git.forgeStatus', { cwd })
      .then((res) => setStatus(res))
      .catch(() => setStatus(null));
  };

  useEffect(() => {
    loadStatus();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, cwd, branch, onRefreshTrigger]);

  useEffect(() => {
    if (!popOpen) return;
    const onDown = (e: MouseEvent) => {
      if (wrapRef.current?.contains(e.target as Node)) return;
      setPopOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        if (document.querySelector('.dlg-bg')) return;
        e.preventDefault();
        setPopOpen(false);
      }
    };
    window.addEventListener('mousedown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('mousedown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [popOpen]);

  const openPopover = async () => {
    const next = !popOpen;
    setPopOpen(next);
    if (!next || !status?.pr) return;
    setLoadingDetails(true);
    try {
      const [ck, cm] = await Promise.all([
        rpc<{ checks?: PrCheckItem[] }>(hostId, 'git.prChecks', { cwd, number: status.pr.number }).catch(() => ({ checks: [] })),
        rpc<{ comments?: PrCommentItem[] }>(hostId, 'git.prComments', { cwd, number: status.pr.number }).catch(() => ({ comments: [] })),
      ]);
      setChecks(ck?.checks ?? []);
      setComments(cm?.comments ?? []);
    } finally {
      setLoadingDetails(false);
    }
  };

  const sendToAi = (text: string) => {
    if (!sessionId) return;
    const key = sessionKey(hostId, sessionId);
    insertOrAppendComposerText(key, text);
    focusComposerAtEnd(key);
    setPopOpen(false);
    toast(tx('sentToComposerToast'));
  };

  const fixCiWithAi = async (check: PrCheckItem) => {
    if (!sessionId || fixingCheck) return;
    setFixingCheck(check.name);
    try {
      const logRes = await rpc<{ log?: string }>(hostId, 'git.prCheckLog', {
        cwd,
        runId: check.runId ?? undefined,
        jobId: check.jobId ?? undefined,
      }).catch(() => ({ log: '' }));
      const detail = (check.summary || check.description || '').trim();
      const linkLine = (check.url || check.link || '').trim();
      const excerpt = (logRes?.log || (detail && linkLine ? `${detail}\n${linkLine}` : detail || linkLine)).trim().slice(0, 6000);
      const prompt = tx('fixCiPrompt', {
        pr: status?.pr?.number ?? '',
        check: check.name,
        log: excerpt || check.state,
      });
      sendToAi(prompt);
    } finally {
      setFixingCheck(null);
    }
  };

  const addressCommentsWithAi = () => {
    if (!sessionId || !comments.length) return;
    const formatted = comments
      .slice(0, 12)
      .map((c, i) => `${i + 1}. @${c.author}${c.path ? ` (${c.path}${c.line ? `:${c.line}` : ''})` : ''}: ${c.body}`)
      .join('\n\n');
    sendToAi(tx('addressPrCommentsPrompt', { pr: status?.pr?.number ?? '', comments: formatted }));
  };

  if (!status?.available || !status.authenticated || !status.pr) return null;

  const pr = status.pr;

  const cs = pr.checksSummary;
  const hasFail = (cs?.failed ?? 0) > 0;
  const hasPending = (cs?.pending ?? 0) > 0;

  return (
    <div className="pr-badge-wrap" ref={wrapRef}>
      <button
        type="button"
        className={`pr-chip ${hasFail ? 'fail' : hasPending ? 'pending' : 'ok'}`}
        onClick={() => void openPopover()}
        title={pr.title}
      >
        <Icon name="git-pull" size={12} />
        <span className="mono">#{pr.number}</span>
        {cs && cs.total > 0 && (
          <span className="pr-chip-ci">
            {hasFail
              ? tx('ciFailedCount', { failed: cs.failed, passed: cs.passed })
              : hasPending
                ? tx('ciPendingCount', { pending: cs.pending, total: cs.total })
                : tx('ciAllPassed', { passed: cs.passed })}
          </span>
        )}
        <Icon name="down" size={10} />
      </button>
      {popOpen && (
        <div className="pr-pop" role="dialog" aria-label={`PR #${pr.number}`}>
          <div className="pr-pop-head">
            <div className="pr-pop-title-col">
              <strong className="truncate">
                #{pr.number} {pr.title}
              </strong>
              <span className="muted small">{pr.state}</span>
            </div>
            <button type="button" className="btn small ghost" onClick={() => openUrl(pr.url)}>
              <Icon name="external" size={12} />
              <span>{tx('openInBrowser')}</span>
            </button>
          </div>
          {loadingDetails ? (
            <div className="muted small pad">{tx('loadingPrDetails')}</div>
          ) : (
            <>
              {checks.length > 0 && (
                <div className="pr-pop-section">
                  <div className="pr-pop-sec-title">{tx('prChecksHeader')}</div>
                  {checks.map((ck) => {
                    const failed = ck.bucket === 'fail' || /fail|error/i.test(ck.state);
                    return (
                      <div key={ck.name} className={`pr-check-item ${failed ? 'fail' : ''}`}>
                        <Icon name={failed ? 'alert' : 'check'} size={12} />
                        <span className="truncate">{ck.name}</span>
                        {failed && sessionId && (
                          <button
                            type="button"
                            className="btn small primary"
                            disabled={fixingCheck === ck.name}
                            onClick={() => void fixCiWithAi(ck)}
                          >
                            <Icon name="sparkles" size={11} />
                            <span>{fixingCheck === ck.name ? tx('fetchingLog') : tx('fixCiWithAi')}</span>
                          </button>
                        )}
                      </div>
                    );
                  })}
                </div>
              )}
              {comments.length > 0 && (
                <div className="pr-pop-section">
                  <div className="pr-pop-sec-head">
                    <span className="pr-pop-sec-title">{tx('prCommentsHeader', { count: comments.length })}</span>
                    {sessionId && (
                      <button type="button" className="btn small" onClick={addressCommentsWithAi}>
                        <Icon name="sparkles" size={11} />
                        <span>{tx('addressCommentsWithAi')}</span>
                      </button>
                    )}
                  </div>
                  <div className="pr-comments-preview">
                    {comments.slice(0, 4).map((c, idx) => (
                      <div key={idx} className="pr-comment-row small">
                        <strong>@{c.author}</strong>
                        {c.path && <span className="mono muted"> {c.path}{c.line ? `:${c.line}` : ''}</span>}
                        <div className="truncate">{c.body}</div>
                      </div>
                    ))}
                  </div>
                </div>
              )}
            </>
          )}
        </div>
      )}
    </div>
  );
}
