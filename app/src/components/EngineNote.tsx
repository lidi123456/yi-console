// What the desktop app's Bot engine sends to a Bot or task session (`UserMessage.origin === 'bot-engine'`): event
// cards, task reports, routine starts, approval outcomes, notices. The AI reads the tagged text; the chat shows each
// block as a one-line note, with the original text behind a toggle.

import { useMemo, useState } from 'react';
import { getT, useLang } from '../i18n';
import {
  ENGINE_ORIGIN,
  OWNER_SYNC_ORIGIN,
  SYNC_BLOCK_TAGS,
  parseEngine,
  splitLeadingEngineBlocks,
  type EngineBlock,
} from '../engineNote';
import { Icon, type IconName } from './Icon';

const t = getT('bots');

export { ENGINE_ORIGIN, OWNER_SYNC_ORIGIN, parseEngine, splitLeadingEngineBlocks, type EngineBlock };

type Block = EngineBlock;

const firstLine = (s: string) => s.split('\n').map((l) => l.trim()).find((l) => l) ?? '';

/** Remove internal parenthesized connector/sender IDs like " (ext_feishu_work)" or " (bot_sentry)" for clean UI display. */
function cleanDisplayLabel(s: string): string {
  return s
    .replace(/\s*\((?:ext_|bi_|bot_|ou_|oc_|cli_|int_)[A-Za-z0-9_-]*\)/g, '')
    .replace(/\s{2,}/g, ' ')
    .trim();
}

const REPORT_STATES: Record<
  string,
  'noteReportReady' | 'noteReportReviewing' | 'noteReportProgress' | 'noteReportBlocked' | 'noteReportFailed' | 'noteReportDropped' | 'noteReportWaiting'
> = {
  ready: 'noteReportReady',
  reviewing: 'noteReportReviewing',
  progress: 'noteReportProgress',
  blocked: 'noteReportBlocked',
  failed: 'noteReportFailed',
  dropped: 'noteReportDropped',
  waiting: 'noteReportWaiting',
};

/** Icon, one-line title and an optional detail line for a block */
function describe(b: Block): { icon: IconName; title: string; detail?: string; tone?: string } {
  const a = b.attrs;
  switch (b.tag) {
    case 'event': {
      // Clean human-readable source & sender (raw IDs stay visible under "Show raw")
      const source = cleanDisplayLabel(a.source ?? '');
      const sender = cleanDisplayLabel((a.sender ?? '').replace(/\s*\([^)]*\)$/, ''));
      return {
        icon: 'bell',
        title: a.kind === 'ambient' ? t('noteEventAmbient', { source }) : t('noteEvent', { source }),
        detail: [sender, firstLine(b.body)].filter(Boolean).join(t('noteSep')),
      };
    }
    case 'report': {
      if (a.auto === 'true') {
        const rest = b.body.split('\n').slice(1).join('\n');
        return { icon: 'bot', title: t('noteReportAuto', { title: a.title ?? '' }), detail: firstLine(rest) || undefined, tone: 'warn' };
      }
      const key = REPORT_STATES[a.state ?? ''] ?? 'noteReportProgress';
      const tone = a.state === 'failed' || a.state === 'blocked' ? 'warn' : a.state === 'ready' ? 'ok' : undefined;
      return { icon: 'bot', title: t('noteReport', { title: a.title ?? '', state: t(key) }), detail: firstLine(b.body), tone };
    }
    case 'routine':
      return { icon: 'clock', title: a.manual === 'true' ? t('noteRoutineManual', { name: a.name ?? '' }) : t('noteRoutine', { name: a.name ?? '' }) };
    case 'interaction': {
      const ok = a.state === 'resolved';
      const rejected = a.state === 'rejected';
      const rawTitle = cleanDisplayLabel(a.title ?? a.kind ?? '');
      if (a.kind === 'claim_owner') {
        const m = /^Confirm owner on (.+?):\s*(.+)$/i.exec(rawTitle);
        const conn = m ? cleanDisplayLabel(m[1]) : '';
        const who = m ? m[2].trim() : rawTitle;
        const title = ok
          ? t('noteClaimOwnerResolved', { who, conn: conn || t('appGroupFeishuName') })
          : rejected
            ? t('noteClaimOwnerRejected', { who })
            : t('noteClaimOwnerExpired', { who });
        return { icon: 'key', title, tone: ok ? 'ok' : undefined };
      }
      if (a.kind === 'task_ready' && ok) {
        return { icon: 'check', title: t('noteTaskReadyAccepted', { title: rawTitle }), tone: 'ok' };
      }
      const title = ok
        ? t('noteInteractionResolved', { title: rawTitle })
        : rejected
          ? t('noteInteractionRejected', { title: rawTitle })
          : t('noteInteractionExpired', { title: rawTitle });
      // Avoid echoing redundant raw English boilerplate like `Owner (owner (app)) resolved "..."`
      const line = firstLine(b.body);
      const isBoilerplate = /^Owner\s*\([^)]*\)\s*(?:resolved|rejected)\b/i.test(line);
      return { icon: 'shield', title, detail: isBoilerplate ? undefined : line || undefined, tone: ok ? 'ok' : undefined };
    }
    case 'approval': {
      const tool = a.kind === 'tool';
      const key =
        a.state === 'approved'
          ? tool
            ? 'noteApprovedTool'
            : a.edited === 'true'
              ? 'noteApprovedReplyEdited'
              : 'noteApprovedReply'
          : a.state === 'rejected'
            ? tool
              ? 'noteRejectedTool'
              : 'noteRejectedReply'
            : tool
              ? 'noteExpiredTool'
              : 'noteExpiredReply';
      return { icon: 'shield', title: t(key), detail: a.text, tone: a.state === 'approved' ? 'ok' : undefined };
    }
    case 'owner':
      switch (a.event) {
        case 'change-approved':
          return { icon: 'settings', title: t('noteChangeApproved'), detail: a.summary, tone: 'ok' };
        case 'change-declined':
          return { icon: 'settings', title: t('noteChangeDeclined'), detail: a.summary };
        case 'secret-filled':
          return { icon: 'key', title: t('noteSecretFilled', { name: a.name ?? '' }), tone: 'ok' };
        case 'secret-dismissed':
          return { icon: 'key', title: t('noteSecretDismissed') };
        case 'task-continued':
          return { icon: 'play', title: t('noteTaskContinued'), detail: a.summary, tone: 'ok' };
        case 'task-answered':
          return { icon: 'check', title: t('noteTaskAnswered'), detail: a.summary || firstLine(b.body), tone: 'ok' };
        case 'memory-updated':
          return { icon: 'file', title: t('noteMemoryUpdated'), detail: a.summary };
        default:
          return { icon: 'bot', title: t('noteOwner') };
      }
    case 'handback':
      return a.event
        ? { icon: 'back', title: t('noteHandbackEvent'), detail: firstLine(b.body) }
        : { icon: 'back', title: t('noteHandback') };
    case 'follow-up':
      return { icon: 'forward', title: t('noteFollowUp') };
    case 'notes':
      return { icon: 'file', title: t('noteNotes') };
    case 'soul-updated':
      return { icon: 'book', title: t('noteSoulUpdated') };
    case 'memories':
      return { icon: 'file', title: t('noteMemories') };
    case 'connectors':
      return { icon: 'plug', title: t('noteConnectors') };
    case 'connectors-updated':
      return { icon: 'plug', title: t('noteConnectorsUpdated') };
    case 'sops':
      return { icon: 'outline', title: t('noteSops') };
    case 'sops-updated':
      return { icon: 'outline', title: t('noteSopsUpdated'), detail: firstLine(b.body) || undefined, tone: 'warn' };
    case 'sop-updated':
      return {
        icon: 'outline',
        title: t('noteSopUpdated', { id: a.id ?? '', from: a.from ?? '', to: a.to ?? '' }),
        detail: a.name || firstLine(b.body) || undefined,
        tone: 'warn',
      };
    case 'previous-phase':
      return { icon: 'play', title: t('notePreviousPhase', { mode: a.mode ?? 'repo' }), detail: firstLine(b.body), tone: 'ok' };
    case 'bot-message':
      return { icon: 'bot', title: t('noteBotMessage'), detail: b.body };
    case 'onboarding':
      return { icon: 'check-sq', title: t('noteOnboarding'), tone: 'ok' };
    case 'adopted': {
      const title = a.title || a.cwd || '';
      const detail = a.branch || (a.title ? a.cwd : '') || undefined;
      return { icon: 'bot', title: t('noteAdopted', { title }), detail, tone: 'ok' };
    }
    case 'connector-connected':
      return {
        icon: 'plug',
        title: t('noteConnectorConnected', { name: cleanDisplayLabel(a.name || a.id || '') }),
        tone: 'ok',
      };
    case 'look-around': {
      const focusLine = b.body
        .split('\n')
        .map((l) => l.trim())
        .find((l) => /^Focus:\s*/i.test(l));
      const focus = focusLine ? focusLine.replace(/^Focus:\s*/i, '').trim() : undefined;
      return { icon: 'eye', title: t('noteLookAround'), detail: focus || undefined };
    }
    default:
      return { icon: 'bot', title: b.tag };
  }
}

/** Short summary for folded Bot process rows; also identifies invisible onboarding-only triggers. */
export function summarizeEngineText(text: string): { summary: string; onboardingOnly: boolean } {
  const blocks = parseEngine(text);
  if (blocks.length === 0) return { summary: t('noteOwner'), onboardingOnly: false };
  const primary = blocks.filter((b) => !SYNC_BLOCK_TAGS.has(b.tag));
  const onboardingOnly = primary.length > 0 && primary.every((b) => b.tag === 'onboarding');
  if (onboardingOnly) return { summary: t('noteOnboarding'), onboardingOnly: true };
  const first = describe(primary[0] ?? blocks[0]);
  const summary = first.detail ? `${first.title} · ${first.detail}` : first.title;
  return { summary, onboardingOnly: false };
}

/** An engine message in the chat: a note per block, the original text on demand */
export function EngineNote({ text, compact }: { text: string; compact?: boolean }) {
  const [, lang] = useLang();
  const [raw, setRaw] = useState(false);
  const rows = useMemo(() => parseEngine(text).map(describe), [text, lang]);
  return (
    <div className={`engine-note ${compact ? 'compact' : ''}`}>
      {!compact && (
        /* Says outright that no person typed this, even though it sits where a sent message would */
        <div className="engine-note-head">
          <span className="engine-note-tag">
            <Icon name="bot" size={12} />
            {t('noteSentBy')}
          </span>
          <button className="link-btn small engine-note-raw" onClick={() => setRaw(!raw)}>
            {raw ? t('noteHideRaw') : t('noteShowRaw')}
          </button>
        </div>
      )}
      {rows.length === 0 && (
        <div className="engine-note-row">
          <Icon name="bot" size={13} />
          <span className="engine-note-title">{t('noteOwner')}</span>
        </div>
      )}
      {rows.map((r, i) => (
        <div key={i} className={`engine-note-row ${r.tone ?? ''}`}>
          <Icon name={r.icon} size={13} />
          <span className="engine-note-title">{r.title}</span>
          {r.detail && <span className="engine-note-detail">{r.detail}</span>}
          {compact && i === 0 && (
            <button className="link-btn small engine-note-raw" onClick={() => setRaw(!raw)}>
              {raw ? t('noteHideRaw') : t('noteShowRaw')}
            </button>
          )}
        </div>
      ))}
      {raw && <pre className="engine-note-pre">{text}</pre>}
    </div>
  );
}
