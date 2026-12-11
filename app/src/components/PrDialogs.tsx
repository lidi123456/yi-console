import { useEffect, useRef, useState } from 'react';
import { useBack } from '../back';
import { insertOrAppendComposerText, focusComposerAtEnd } from '../composerState';
import { getT, useLang } from '../i18n';
import { errorToast, skey as sessionKey, toast } from '../store';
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
 * Create PR / MR modal backed by host-local `gh` / `glab` CLI (zero cloud server dependency).
 * Loads the repository's PR template via `git.prTemplate` and submits via `git.prCreate`.
 */
export function CreatePrDialog({
  hostId,
  cwd,
  branch,
  defaultBranch,
  onCreated,
  onClose,
}: {
  hostId: string;
  cwd: string;
  branch: string;
  defaultBranch?: string | null;
  onCreated: () => void;
  onClose: () => void;
}) {
  useLang();
  useBack(true, onClose);
  const [title, setTitle] = useState(() => branch.replace(/[-_/]+/g, ' ').trim());
  const [body, setBody] = useState('');
  const [base, setBase] = useState(defaultBranch || '');
  const [draft, setDraft] = useState(false);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let alive = true;
    rpc<{ template?: string | null; defaultTitle?: string | null }>(hostId, 'git.prTemplate', { cwd })
      .then((res) => {
        if (!alive) return;
        if (res?.template) setBody(res.template);
        if (res?.defaultTitle && !title) setTitle(res.defaultTitle);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, cwd]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        if (document.querySelector('.dlg-bg')) return;
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const submit = async () => {
    if (busy || !title.trim()) return;
    setBusy(true);
    try {
      const res = await rpc<{ url?: string; number?: number }>(hostId, 'git.prCreate', {
        cwd,
        title: title.trim(),
        body,
        base: base.trim() || undefined,
        draft,
      });
      toast(tx('prCreatedToast', { number: res?.number ?? '' }));
      if (res?.url) openUrl(res.url);
      onCreated();
      onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal pr-create-modal" onClick={(e) => e.stopPropagation()} role="dialog" aria-label={tx('createPrTitle')}>
        <div className="modal-head">
          <div className="row">
            <Icon name="git-pull" size={16} />
            <h3>{tx('createPrTitle')}</h3>
            {branch && <span className="wp-commit-branch mono">{branch}</span>}
          </div>
          <button type="button" className="icon-btn" onClick={onClose} title={tx('close')}>
            <Icon name="x" size={15} />
          </button>
        </div>
        <div className="pr-create-body">
          <label className="pr-field">
            <span className="small muted">{tx('prTitleLabel')}</span>
            <input type="text" value={title} onChange={(e) => setTitle(e.target.value)} placeholder={tx('prTitlePh')} />
          </label>
          <label className="pr-field">
            <span className="small muted">{tx('prBaseLabel')}</span>
            <input type="text" className="mono" value={base} onChange={(e) => setBase(e.target.value)} placeholder={defaultBranch || 'main'} />
          </label>
          <label className="pr-field">
            <span className="small muted">{tx('prBodyLabel')}</span>
            <textarea rows={7} value={body} onChange={(e) => setBody(e.target.value)} placeholder={tx('prBodyPh')} />
          </label>
          <label className="pr-check-row">
            <input type="checkbox" checked={draft} onChange={(e) => setDraft(e.target.checked)} />
            <span>{tx('prDraftToggle')}</span>
          </label>
        </div>
        <div className="row end pr-modal-foot">
          <button type="button" className="btn small" disabled={busy} onClick={onClose}>
            {tx('cancel')}
          </button>
          <button type="button" className="btn primary small" disabled={busy || !title.trim()} onClick={() => void submit()}>
            {busy ? tx('creatingPr') : tx('createPrSubmit')}
          </button>
        </div>
      </div>
    </div>
  );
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
  defaultBranch,
  onRefreshTrigger,
}: {
  hostId: string;
  cwd: string;
  sessionId?: string;
  branch?: string | null;
  defaultBranch?: string | null;
  onRefreshTrigger?: number;
}) {
  useLang();
  const [status, setStatus] = useState<ForgeStatusResult | null>(null);
  const [popOpen, setPopOpen] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);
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

  if (!status?.available || !status.authenticated) return null;

  const pr = status.pr;
  if (!pr) {
    if (!branch || branch === defaultBranch || branch === 'main' || branch === 'master') return null;
    return (
      <>
        <button type="button" className="pr-chip create" onClick={() => setCreateOpen(true)} title={tx('createPrTitle')}>
          <Icon name="git-pull" size={12} />
          <span>{tx('createPrBtn')}</span>
        </button>
        {createOpen && (
          <CreatePrDialog
            hostId={hostId}
            cwd={cwd}
            branch={branch}
            defaultBranch={defaultBranch}
            onCreated={loadStatus}
            onClose={() => setCreateOpen(false)}
          />
        )}
      </>
    );
  }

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
