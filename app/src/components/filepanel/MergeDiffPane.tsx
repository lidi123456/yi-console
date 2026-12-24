import type { MutableRefObject, RefObject } from 'react';
import { setComposerRefs } from '../../composerState';
import type { ContextRef } from '../../contextRefs';
import type { DiffRulerStats } from '../../diffOverviewModel';
import { hasTextBuffer, type OpenFile } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import {
  getFindingDisposition,
  normalizeReviewPath,
  type FindingDisposition,
  type FindingThreadMessage,
  type ReviewIssue,
} from '../../reviewState';
import { hostStatus, toast } from '../../store';
import { resolveSessionBadge, sessionToolLabel, type HubEvent, type QuestionAnswer, type SessionInfo } from '../../types';
import type { EditorMenuCtx, GotoTarget } from '../CodeEditor';
import type { NavTrigger } from '../EditorCodeNav';
import { Icon, ToolBadge } from '../Icon';
import { MergeDiff, type MergeDiffHandle } from '../MergeDiff';
import { askText, type MenuItem } from '../Overlay';
import { ReviewInlineWidget } from '../ReviewInlineWidget';
import { adoptReviewFindings } from '../ReviewTab';
import { sideTabPath } from '../SideChatTab';
import { baseName } from './utils';

const tx = getT('filePanel');

export interface MergeDiffPaneProps {
  hostId: string;
  cwd: string;
  sessionId: string;
  sessionKey: string;
  standalone?: boolean;
  connected: boolean;
  file: OpenFile | null;
  comparePath?: string;
  diffBaseRev: string;
  diffEndRev: string;
  f: { a: string; b: string };
  name: string;
  editable?: boolean;
  refPath: string;
  pathA: string;
  pathB: string;
  revA?: string;
  revB?: string;
  navComparePath?: string;
  commitHash?: string;
  layout: 'split' | 'unified';
  diffCollapse: boolean;
  wrap: boolean;
  goto: GotoTarget | null;
  mergeRef: RefObject<MergeDiffHandle | null>;
  curPosRef: MutableRefObject<{ path: string; line: number; col: number; side?: 'a' | 'b' | 'del-file' }>;
  activeReviewId: string | null;
  activeReviewInfo: SessionInfo | undefined;
  activeReviewIssues: ReviewIssue[];
  activeReviewThreads: Map<string, FindingThreadMessage[]>;
  activeReviewStream: { findingId: string; liveText: string } | null;
  activeReviewBusy: boolean;
  activeReviewPendingPerms: Extract<HubEvent, { kind: 'permission_request' }>[];
  activeDispositions: Record<string, FindingDisposition>;
  knownReviewFiles: Set<string>;
  humanReviewRefs: ContextRef[];
  showInlineReviews: boolean;
  highlightedFindingId: string | null;
  diffIssueCursor: number;
  reviewRelOf: (p: string) => string;
  displayRefPath: (targetPath: string, commitHash?: string) => string;
  rel: (p: string) => string;
  editorMenu: (path: string, commitHash?: string) => (c: EditorMenuCtx) => (MenuItem | '-')[];
  onUpdateDraft: (targetPath: string, targetRev: number, draft: string) => void;
  onSave: () => void;
  onToggleWrap: () => void;
  onCodeNav: (
    t: NavTrigger,
    navPath: string,
    tabPath: string,
    origin: 'diff',
    rev?: string,
    comparePath?: string,
  ) => void;
  onAddContext?: (
    targetPath: string,
    snip: { kind: 'diff' | 'code'; fromLine: number; toLine: number; added?: number; deleted?: number; content: string },
    commitHash?: string,
  ) => void;
  onAddReview?: (
    targetPath: string,
    snip: {
      kind: 'diff' | 'code';
      fromLine: number;
      toLine: number;
      side?: 'a' | 'b' | 'del-file';
      added?: number;
      deleted?: number;
      content: string;
    },
    comment: string,
    commitHash?: string,
  ) => void;
  onCopyHunk: (content: string) => void;
  onChunksChange: (stats: DiffRulerStats) => void;
  onAnswerReviewPerm: (requestId: string, optionId: string, answers?: QuestionAnswer[]) => void;
  onOpenSideChat: (path: string) => void;
  onSetDiffIssueCursor: (idx: number) => void;
  onSetShowInlineReviews: (v: boolean | ((cur: boolean) => boolean)) => void;
  onSetHighlightedFindingId: (id: string | null) => void;
  onSetGoto: (g: GotoTarget) => void;
}

export function MergeDiffPane(p: MergeDiffPaneProps) {
  const editable = !!p.editable;
  const diffRelPath = p.activeReviewId
    ? normalizeReviewPath(p.reviewRelOf(p.refPath), p.knownReviewFiles, p.activeReviewInfo?.cwd ?? p.cwd) ??
      p.reviewRelOf(p.refPath)
    : '';
  const fileIssues =
    p.activeReviewId && diffRelPath ? p.activeReviewIssues.filter((it) => it.file && it.file === diffRelPath) : [];
  const fileIssuesById = new Map<string, ReviewIssue>();
  for (const it of fileIssues) fileIssuesById.set(it.id, it);
  const openInFileIssues = fileIssues.filter((it) => (p.activeDispositions[it.id] ?? 'open') === 'open');

  const stepFileIssue = (delta: number) => {
    if (!fileIssues.length) return;
    const idx = (p.diffIssueCursor + delta + fileIssues.length) % fileIssues.length;
    const target = fileIssues[idx];
    p.onSetDiffIssueCursor(idx);
    p.onSetShowInlineReviews(true);
    p.onSetHighlightedFindingId(target.id);
    p.onSetGoto({ line: target.line ?? 1, n: Date.now() });
  };

  const inlineReviews = (() => {
    const targetPaths = new Set([
      normalizeReviewPath(p.displayRefPath(p.refPath, p.commitHash)),
      normalizeReviewPath(p.rel(p.refPath)),
      normalizeReviewPath(p.refPath),
    ]);
    const humanHere = p.standalone
      ? []
      : p.humanReviewRefs
          .filter((r) => targetPaths.has(normalizeReviewPath(r.path)) && (r.commit ?? '') === (p.commitHash ?? ''))
          .map((r) => ({
            id: `human:${r.id}`,
            line: r.fromLine || 1,
            side: r.diffSide,
            severity: 'low' as const,
            title: r.comment || '',
          }));
    const aiHere =
      p.showInlineReviews && p.activeReviewId
        ? fileIssues.map((it) => ({ id: it.id, line: it.line ?? 1, severity: it.severity, title: it.title }))
        : [];
    const merged = [...aiHere, ...humanHere];
    return merged.length > 0 ? merged : undefined;
  })();

  return (
    <div className="wp-diff wp-diff-full">
      {p.activeReviewId && p.activeReviewInfo && fileIssues.length > 0 && (
        <div className="wp-diff-review-bar">
          <div className="wp-diff-review-left">
            {(() => {
              const hello = hostStatus(p.hostId).hello;
              const badge = resolveSessionBadge(p.activeReviewInfo, hello?.agents, hello?.acpAgents);
              return (
                <>
                  <ToolBadge tool={badge.tool} size={13} label={badge.label} color={badge.color} />
                  <span className="wp-diff-review-title">
                    {tx('reviewFileRibbonTitle', {
                      tool: sessionToolLabel(p.activeReviewInfo, hello?.acpAgents, hello?.agents),
                      n: fileIssues.length,
                    })}
                  </span>
                </>
              );
            })()}
            {openInFileIssues.length > 0 && <span className="wp-diff-review-open">{openInFileIssues.length}</span>}
          </div>
          <div className="wp-diff-review-acts">
            {fileIssues.length > 1 && (
              <>
                <button type="button" className="icon-btn" title={tx('reviewPrevIssue')} onClick={() => stepFileIssue(-1)}>
                  <Icon name="up" size={12} />
                </button>
                <button type="button" className="icon-btn" title={tx('reviewNextIssue')} onClick={() => stepFileIssue(1)}>
                  <Icon name="down" size={12} />
                </button>
              </>
            )}
            <button type="button" className="wp-review-link" onClick={() => p.onSetShowInlineReviews((v) => !v)}>
              {p.showInlineReviews ? tx('reviewHideInline') : tx('reviewShowInline')}
            </button>
            {openInFileIssues.length > 0 && (
              <button
                type="button"
                className="btn small primary"
                onClick={() => {
                  const hello = hostStatus(p.hostId).hello;
                  const badge = resolveSessionBadge(p.activeReviewInfo!, hello?.agents, hello?.acpAgents);
                  const count = adoptReviewFindings({
                    hostId: p.hostId,
                    reviewSessionId: p.activeReviewId!,
                    parentSessionId: p.sessionId,
                    tool: badge.tool,
                    toolLabel: badge.label,
                    issues: openInFileIssues,
                    commitHash: p.commitHash,
                  });
                  if (count > 0) toast(tx('reviewAdoptedToast', { n: count }));
                }}
              >
                <Icon name="check" size={11} />
                {tx('reviewAdoptAllOpen', { n: openInFileIssues.length })}
              </button>
            )}
            <button type="button" className="btn small" onClick={() => p.onOpenSideChat(sideTabPath(p.activeReviewId!))}>
              <Icon name="sideChat" size={11} />
              {tx('reviewOpenSideBtn')}
            </button>
          </div>
        </div>
      )}
      <MergeDiff
        ref={p.mergeRef}
        docKey={p.file ? `${p.file.path}#${p.file.rev}#${p.comparePath ?? ''}#${p.diffBaseRev}#${p.diffEndRev}` : p.name}
        a={p.f.a}
        b={p.f.b}
        filename={p.name}
        layout={p.layout}
        collapse={p.diffCollapse}
        wrap={p.wrap}
        readOnly={!editable}
        goto={p.goto}
        onChange={
          editable && p.file && hasTextBuffer(p.file)
            ? (() => {
                const targetPath = p.file.path;
                const targetRev = p.file.rev;
                return (draft) => p.onUpdateDraft(targetPath, targetRev, draft);
              })()
            : undefined
        }
        onSave={editable ? p.onSave : undefined}
        onToggleWrap={p.onToggleWrap}
        sideAFilename={baseName(p.pathA)}
        sideBFilename={baseName(p.pathB)}
        menu={(c) => p.editorMenu(c.oldSide ? p.pathA : p.pathB, p.commitHash)(c)}
        onNav={(t) => {
          const sideIsA = t.side === 'a' || t.side === 'del-file';
          const navPath = sideIsA ? p.pathA : p.pathB;
          const navRev = sideIsA ? p.revA : p.revB;
          p.onCodeNav(t, navPath, p.file?.path ?? p.pathB, 'diff', navRev, p.navComparePath);
        }}
        onCursorPos={(line, col, side) => {
          p.curPosRef.current = { path: p.file?.path ?? p.pathB, line, col, side };
        }}
        onAddContext={p.onAddContext ? (snip) => p.onAddContext!(p.refPath, snip, p.commitHash) : undefined}
        onAddReview={p.onAddReview ? (snip, comment) => p.onAddReview!(p.refPath, snip, comment, p.commitHash) : undefined}
        onCopyHunk={p.onCopyHunk}
        onChunksChange={p.onChunksChange}
        onFocusReview={(id, line) => {
          const idx = fileIssues.findIndex((it) => it.id === id);
          if (idx >= 0) p.onSetDiffIssueCursor(idx);
          p.onSetShowInlineReviews(true);
          p.onSetHighlightedFindingId(id);
          p.onSetGoto({ line, n: Date.now() });
        }}
        inlineReviews={inlineReviews}
        reviewMarkers={
          p.activeReviewId && fileIssues.length > 0
            ? fileIssues.map((it) => ({ id: it.id, line: it.line ?? 1, severity: it.severity, title: it.title }))
            : undefined
        }
        renderInlineReview={(fid) => {
          if (fid.startsWith('human:')) {
            const refId = fid.slice(6);
            const hr = p.humanReviewRefs.find((r) => r.id === refId);
            if (!hr) return null;
            return (
              <div className="human-inline-review">
                <div className="human-inline-review-head">
                  <Icon name="comment" size={12} />
                  <strong>{tx('myInlineReviewLabel')}</strong>
                  <span className="muted small mono">
                    L{hr.fromLine}
                    {hr.toLine > hr.fromLine ? `-${hr.toLine}` : ''}
                  </span>
                  <div className="grow" />
                  <button
                    type="button"
                    className="btn small ghost"
                    onClick={async () => {
                      const next = (
                        await askText({
                          title: tx('editInlineReviewTitle'),
                          label: `${hr.path}:${hr.fromLine}`,
                          value: hr.comment ?? '',
                        })
                      )?.trim();
                      if (next) {
                        setComposerRefs(p.sessionKey, (cur) => cur.map((x) => (x.id === hr.id ? { ...x, comment: next } : x)));
                      }
                    }}
                  >
                    <Icon name="edit" size={11} />
                  </button>
                  <button
                    type="button"
                    className="btn small ghost"
                    onClick={() => setComposerRefs(p.sessionKey, (cur) => cur.filter((x) => x.id !== hr.id))}
                  >
                    <Icon name="x" size={11} />
                  </button>
                </div>
                <div className="human-inline-review-body">{hr.comment}</div>
              </div>
            );
          }
          if (!p.showInlineReviews || !p.activeReviewId) return null;
          const it = fileIssuesById.get(fid);
          if (!it || !p.activeReviewInfo) return null;
          const revHello = hostStatus(p.hostId).hello;
          const revBadge = resolveSessionBadge(p.activeReviewInfo, revHello?.agents, revHello?.acpAgents);
          const revLabel = sessionToolLabel(p.activeReviewInfo, revHello?.acpAgents, revHello?.agents);
          return (
            <ReviewInlineWidget
              hostId={p.hostId}
              parentSessionId={p.sessionId}
              reviewSessionId={p.activeReviewId}
              tool={revBadge.tool}
              toolLabel={revBadge.label ?? revLabel}
              toolColor={revBadge.color}
              issue={it}
              disposition={getFindingDisposition(p.hostId, p.activeReviewId, it.id)}
              thread={p.activeReviewThreads.get(it.id) ?? []}
              streamingText={p.activeReviewStream?.findingId === it.id ? p.activeReviewStream.liveText : undefined}
              busy={p.activeReviewBusy}
              connected={p.connected}
              pendingPerms={p.activeReviewPendingPerms}
              onAnswerPerm={p.onAnswerReviewPerm}
              highlighted={p.highlightedFindingId === it.id}
              commitHash={p.commitHash}
              onOpenSideChat={() => p.onOpenSideChat(sideTabPath(p.activeReviewId!))}
            />
          );
        }}
      />
    </div>
  );
}
