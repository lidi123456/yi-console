import { useEffect, useRef, useState } from 'react';
import { getLocaleResource, getT, trErr, trKey, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import { getActivePaneOwner, initPaneFocusTracking, isSecondaryPaneEl } from '../paneFocus';
import type { ErrorDetail } from '../rpcError';
import type { Question, QuestionAnswer, QuestionOption } from '../types';
import { Icon } from './Icon';

const t = getT('questionCard');

// Card for questions from the AI: one or more questions, each answered by clicking options (single / multiple choice), with free text if allowed; submit or skip.
// Used for question requests from Claude, Codex, Cursor and Antigravity, and Codex's async questions

function displayTitle(title: string, titleDetail?: ErrorDetail | null) {
  if (titleDetail) return trErr(title, titleDetail);
  const m = /^(.+) has a question for you$/i.exec(title);
  return m ? t('hasAQuestion', { name: m[1] }) : title;
}

function stripLeadingIndex(text: string, idx: number, total: number) {
  if (total <= 1) return text;
  const re = new RegExp(`^${idx + 1}[.\\u3001)]\\s*`);
  return text.replace(re, '') || text;
}

function optionText(o: QuestionOption): string {
  return o.labelKey ? trKey(o.labelKey, o.label) : o.label;
}

function questionMentionsMultiSelect(text: string): boolean {
  const lower = text.toLowerCase();
  const hints = [
    ...getLocaleResource('en', 'questionCard', 'multiSelectHints').split(','),
    ...getLocaleResource('zh', 'questionCard', 'multiSelectHints').split(','),
  ]
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);
  return hints.some((h) => lower.includes(h));
}

type Draft = Record<string, { selected: string[]; text: string }>;

export function QuestionCard({
  title,
  titleDetail,
  questions,
  resolved,
  onSubmit,
  onSkip,
  compact,
  submitLabel,
}: {
  title: string;
  titleDetail?: ErrorDetail | null;
  questions: Question[];
  /** Answered: optionId is answer / skip / cancelled */
  resolved?: { optionId: string; answers: QuestionAnswer[] };
  onSubmit?: (answers: QuestionAnswer[]) => Promise<void> | void;
  onSkip?: () => Promise<void> | void;
  compact?: boolean;
  submitLabel?: string;
}) {
  useLang();
  const [draft, setDraft] = useState<Draft>({});
  const [busy, setBusy] = useState(false);
  const [folded, setFolded] = useState(false);
  const cardRef = useRef<HTMLDivElement>(null);
  const shownTitle = displayTitle(title, titleDetail);

  if (resolved) return <Resolved title={shownTitle} questions={questions} resolved={resolved} />;

  const get = (q: Question) => draft[q.id] ?? { selected: [], text: '' };
  const set = (q: Question, v: { selected: string[]; text: string }) => setDraft((d) => ({ ...d, [q.id]: v }));
  const pick = (q: Question, id: string) => {
    const cur = get(q);
    if (q.multiSelect) set(q, { ...cur, selected: cur.selected.includes(id) ? cur.selected.filter((x) => x !== id) : [...cur.selected, id] });
    // Single choice: either an option or free text
    else set(q, { selected: cur.selected[0] === id ? [] : [id], text: '' });
  };
  const answered = (q: Question) => get(q).selected.length > 0 || !!get(q).text.trim();
  const ready = questions.every(answered);

  const run = async (f?: () => Promise<void> | void) => {
    if (!f || busy) return;
    setBusy(true);
    try {
      await f();
    } finally {
      setBusy(false);
    }
  };
  const submit = () =>
    run(() => onSubmit?.(questions.map((q) => ({ questionId: q.id, selected: get(q).selected, text: get(q).text.trim() || undefined }))));

  const keyStateRef = useRef({ questions, answered, pick, ready, submit });
  keyStateRef.current = { questions, answered, pick, ready, submit };

  // Keyboard 1..9 quick option selection & Enter submit when focus is outside modals, editors, and other interactive controls
  useEffect(() => {
    if (resolved || folded || busy) return;
    initPaneFocusTracking();
    const onKey = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey || isImeComposing(e)) return;
      if (e.key !== 'Enter' && (e.key < '1' || e.key > '9')) return;
      const card = cardRef.current;
      if (!card || card.offsetParent === null) return;
      if (document.querySelector('.modal-bg, .dlg-bg, .ctx-menu, .palette-scrim, .qo-scrim, .rewind-pop, .lightbox, [role="dialog"]')) return;
      const tgt = e.target as HTMLElement | null;
      if (tgt) {
        if (tgt.tagName === 'INPUT' || tgt.tagName === 'TEXTAREA' || tgt.tagName === 'SELECT' || tgt.isContentEditable) return;
        const inCard = card.contains(tgt);
        if (!inCard && tgt.closest('.term-panel, .sidebar, .notes-shell, button, a')) return;
        if (!inCard && tgt.closest('.file-panel') && !tgt.closest('.wp-side-pane')) return;
        if (e.key === 'Enter' && (tgt.tagName === 'BUTTON' || tgt.tagName === 'A')) return;
      }
      // Scope shortcuts strictly to the pane owning focus (main vs .wp-side-pane)
      const myPane = isSecondaryPaneEl(card);
      const ownerPane = getActivePaneOwner(tgt);
      if (myPane) {
        if (ownerPane !== myPane && !(tgt && card.contains(tgt))) return;
      } else if (ownerPane) {
        return;
      }
      // If multiple visible pending question cards coexist in the same pane, only the last one handles shortcuts
      const scopeRoot = myPane ?? card.closest<HTMLElement>('.chat, .session-view') ?? document.body;
      const visiblePending = Array.from(scopeRoot.querySelectorAll<HTMLElement>('[data-pending-question="1"]')).filter(
        (el) => el.offsetParent !== null && isSecondaryPaneEl(el) === myPane,
      );
      if (visiblePending.length > 0 && visiblePending[visiblePending.length - 1] !== card) return;
      const cur = keyStateRef.current;
      if (e.key >= '1' && e.key <= '9') {
        const idx = Number(e.key) - 1;
        const targetQ =
          cur.questions.find((q) => !cur.answered(q) && q.options.length > 0) ??
          cur.questions.find((q) => q.options.length > 0);
        if (targetQ && idx < targetQ.options.length) {
          e.preventDefault();
          cur.pick(targetQ, targetQ.options[idx].id);
        }
      } else if (e.key === 'Enter' && !e.shiftKey && cur.ready) {
        e.preventDefault();
        void cur.submit();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [resolved, folded, busy]);

  return (
    <div ref={cardRef} data-pending-question="1" className={`q-card ${compact ? 'compact' : ''} ${folded ? 'folded' : ''}`} role="group" aria-label={shownTitle}>
      <div className="q-head" onClick={compact ? () => setFolded(!folded) : undefined}>
        <Icon name="chat" size={15} />
        <span className="q-title">{shownTitle}</span>
        {questions.length > 1 && <span className="muted small">{t('questions', { length: questions.length })}</span>}
        {compact && (
          <button
            type="button"
            className="icon-btn card-fold-btn"
            title={folded ? t('expand') : t('collapse')}
            onClick={(e) => {
              e.stopPropagation();
              setFolded(!folded);
            }}
          >
            <Icon name={folded ? 'up' : 'down'} size={14} />
          </button>
        )}
      </div>
      {!folded && (
        <>
      <div className="q-list">
        {questions.map((q, qi) => {
          const cur = get(q);
          return (
            <div key={q.id} className="q-item">
              <div className="q-question">
                {questions.length > 1 && <span className="q-num">{qi + 1}</span>}
                {q.header && <span className="q-header">{q.header}</span>}
                <span>{stripLeadingIndex(q.question, qi, questions.length)}</span>
                {q.multiSelect && !questionMentionsMultiSelect(q.question) && <span className="muted small">{t('multiSelect')}</span>}
              </div>
              {q.options.length > 0 && (
                <div className="q-options" role={q.multiSelect ? 'group' : 'radiogroup'}>
                  {q.options.map((o, oi) => {
                    const on = cur.selected.includes(o.id);
                    return (
                      <button
                        key={o.id}
                        type="button"
                        role={q.multiSelect ? 'checkbox' : 'radio'}
                        aria-checked={on}
                        className={`q-opt ${on ? 'on' : ''}`}
                        onClick={() => pick(q, o.id)}
                      >
                        <span className={`q-mark ${q.multiSelect ? 'is-box' : 'is-radio'}`}>{on && <Icon name="check" size={11} />}</span>
                        <span className="q-opt-body">
                          <span className="q-opt-label">{optionText(o)}</span>
                          {o.description && <span className="q-opt-desc">{o.description}</span>}
                        </span>
                        {oi < 9 && <kbd className="q-opt-kbd hide-mobile">{oi + 1}</kbd>}
                      </button>
                    );
                  })}
                </div>
              )}
              {q.allowOther && (
                <input
                  className="q-other"
                  type={q.secret ? 'password' : 'text'}
                  value={cur.text}
                  placeholder={q.options.length ? t('otherTypeYourAnswer') : t('typeYourAnswer')}
                  onChange={(e) => set(q, { selected: q.multiSelect ? cur.selected : [], text: e.target.value })}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !e.nativeEvent.isComposing && e.nativeEvent.keyCode !== 229 && ready) submit();
                  }}
                />
              )}
            </div>
          );
        })}
      </div>
      <div className="q-actions">
        {questions.some((q) => q.options.length > 0) && (
          <span className="q-kbd-hint muted small hide-mobile">
            {t('kbdSelectHint', { max: Math.min(9, Math.max(...questions.map((q) => q.options.length))) })}
          </span>
        )}
        {onSkip && (
          <button className="btn small" disabled={busy} onClick={() => run(onSkip)}>
            {t('skip')}
          </button>
        )}
        <button
          className="btn primary small"
          disabled={busy || !ready}
          onClick={submit}
          title={ready ? '' : t('pleaseAnswerAllQuestions')}
        >
          {submitLabel ?? t('submit')}
        </button>
      </div>
        </>
      )}
    </div>
  );
}

/** Write one question's answer as text */
export function answerLabel(q: Question, a?: QuestionAnswer) {
  if (!a) return '';
  return [
    ...a.selected.map((id) => {
      const opt = q.options.find((o) => o.id === id);
      return opt ? optionText(opt) : id;
    }),
    a.text?.trim() ?? '',
  ]
    .filter(Boolean)
    .join(t('listSep'));
}

function Resolved({ title, questions, resolved }: { title: string; questions: Question[]; resolved: { optionId: string; answers: QuestionAnswer[] } }) {
  const how = resolved.optionId === 'answer' ? '' : resolved.optionId === 'cancelled' ? t('cancelled') : t('skipped');
  return (
    <div className="q-card resolved">
      <div className="q-head">
        <Icon name="chat" size={15} />
        <span className="q-title">{title}</span>
        {how && <span className="pill">{how}</span>}
      </div>
      {!how && (
        <div className="q-summary">
          {questions.map((q) => (
            <div key={q.id} className="q-sum-row">
              <span className="muted">{q.header || q.question}</span>
              <span>{q.secret ? '••••' : answerLabel(q, resolved.answers.find((a) => a.questionId === q.id)) || t('unanswered')}</span>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/** Answers to Codex's async questions as a plain message: just the answer for one question, else one "title: answer" line each */
export function asyncAnswer(questions: Question[], answers: QuestionAnswer[]) {
  const one = (q: Question) => answerLabel(q, answers.find((a) => a.questionId === q.id));
  if (questions.length === 1) return one(questions[0]);
  return questions
    .map((q) => [q, one(q)] as const)
    .filter(([, v]) => v)
    .map(([q, v]) => `${q.question}: ${v}`)
    .join('\n');
}

/** Read an async question's answer back from the message that answered it (the reverse of asyncAnswer) */
export function asyncAnswers(questions: Question[], text: string): QuestionAnswer[] {
  const pick = (q: Question, v: string): QuestionAnswer => {
    const opt = q.options.find((o) => o.label === v.trim());
    return opt ? { questionId: q.id, selected: [opt.id] } : { questionId: q.id, selected: [], text: v.trim() };
  };
  if (questions.length === 1) return [pick(questions[0], text)];
  const out: QuestionAnswer[] = [];
  for (const line of text.split('\n')) {
    const q = questions.find((q) => line.startsWith(`${q.question}: `));
    if (q) out.push(pick(q, line.slice(q.question.length + 2)));
  }
  // Typed by hand rather than through the card: show it under the first question
  return out.length || !questions.length ? out : [pick(questions[0], text)];
}
