import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { parseContextMessage, nextContextRefId } from '../contextRefs';
import { beginComposerReedit, finishReeditImages, focusComposerAtEnd } from '../composerState';
import { getT, useLang } from '../i18n';
import { errorToast, skey as sessionKey, toast } from '../store';
import { rpc } from '../transport';
import type { TurnCheckpoint } from '../types';
import { Icon } from './Icon';

const t = getT('composer');

export interface RewindTarget {
  seq: number;
  preview: string;
  checkpoint?: TurnCheckpoint;
  /** All checkpoints at or after `seq` so cross-turn file edits are accounted for. */
  checkpoints?: TurnCheckpoint[];
  anchorRect: DOMRect;
}

function summarizeCheckpoints(target: RewindTarget | null) {
  if (!target) return { hasSnapshot: false, filesChanged: 0, added: 0, deleted: 0 };
  const list =
    target.checkpoints && target.checkpoints.length > 0
      ? target.checkpoints
      : target.checkpoint
        ? [target.checkpoint]
        : [];
  const hasSnapshot = list.some((c) => !!c.baseRef);
  const pathSet = new Set<string>();
  let unpathedFiles = 0;
  let added = 0;
  let deleted = 0;
  for (const c of list) {
    added += c.added ?? 0;
    deleted += c.deleted ?? 0;
    if (c.paths && c.paths.length > 0) {
      for (const p of c.paths) pathSet.add(p);
    } else {
      unpathedFiles += c.filesChanged ?? 0;
    }
  }
  const filesChanged = pathSet.size + unpathedFiles;
  return { hasSnapshot, filesChanged, added, deleted };
}

/**
 * Anchored confirmation card for atomic conversation + optional workspace file rewind (`session.rewind`),
 * offering a 30-second Undo snapshot toast via `session.rewindUndo`.
 */
export function RewindPopover({
  hostId,
  sessionId,
  target,
  onClose,
}: {
  hostId: string;
  sessionId: string;
  target: RewindTarget | null;
  onClose: () => void;
}) {
  useLang();
  const summary = useMemo(() => summarizeCheckpoints(target), [target]);
  const [restoreFiles, setRestoreFiles] = useState(true);
  const [busy, setBusy] = useState(false);
  const cardRef = useRef<HTMLDivElement>(null);

  useBack(!!target, onClose);

  useEffect(() => {
    if (target) {
      setRestoreFiles(summary.hasSnapshot && summary.filesChanged > 0);
      setBusy(false);
    }
  }, [target, summary.hasSnapshot, summary.filesChanged]);

  useEffect(() => {
    if (!target) return;
    const onDown = (e: MouseEvent) => {
      if (cardRef.current?.contains(e.target as Node)) return;
      onClose();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('mousedown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('mousedown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [target, onClose]);

  if (!target) return null;

  const hasSnapshot = summary.hasSnapshot;
  const left = Math.min(Math.max(12, target.anchorRect.left), Math.max(12, window.innerWidth - 400));
  const preferBelow = target.anchorRect.bottom + 240 < window.innerHeight;
  const top = preferBelow ? target.anchorRect.bottom + 8 : Math.max(12, target.anchorRect.top - 220);

  const runRewind = async (doRestoreFiles: boolean) => {
    if (busy) return;
    setBusy(true);
    try {
      const res = await rpc<{
        restoredPrompt?: { text?: string; images?: Array<{ mimeType: string; data: string }> };
        filesRestored?: boolean;
        restoredFileCount?: number;
        undoRef?: string | null;
      }>(hostId, 'session.rewind', {
        sessionId,
        targetSeq: target.seq,
        restoreFiles: doRestoreFiles,
      });
      const key = sessionKey(hostId, sessionId);
      const rawText = res?.restoredPrompt?.text ?? '';
      const parsed = rawText ? parseContextMessage(rawText) : { text: '', refs: [] };
      const restoredImgs = (res?.restoredPrompt?.images ?? []).map((im, i) => ({
        mimeType: im.mimeType,
        data: im.data,
        url: `data:${im.mimeType};base64,${im.data}`,
        name: `rewound-${i + 1}`,
      }));
      // Stash any unsent draft and cleanly replace text, refs, and images so stale attachments never leak.
      const { nonce } = beginComposerReedit(key, {
        text: parsed.text,
        refs: parsed.refs.map((r) => ({ ...r, id: nextContextRefId() })),
        loadingImages: restoredImgs.length,
      });
      if (restoredImgs.length) {
        finishReeditImages(key, nonce, restoredImgs);
      }
      focusComposerAtEnd(key);
      onClose();
      if (res?.filesRestored && res.undoRef) {
        const undoRef = res.undoRef;
        toast(
          t('rewindDoneWithFiles', { n: res.restoredFileCount ?? 0 }),
          'info',
          {
            label: t('undoFileRestore'),
            run: () => {
              void rpc(hostId, 'session.rewindUndo', { sessionId, undoRef })
                .then(() => toast(t('rewindUndoDone')))
                .catch(errorToast);
            },
          },
          30_000,
        );
      } else {
        toast(t('rewindDoneChatOnly'));
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div ref={cardRef} className="rewind-pop" style={{ left, top }} role="dialog" aria-label={t('rewindToHereTitle')}>
      <div className="rewind-pop-head">
        <Icon name="undo" size={15} />
        <span className="rewind-pop-title">{t('rewindToHereTitle')}</span>
        <button type="button" className="icon-btn" onClick={onClose} disabled={busy}>
          <Icon name="x" size={13} />
        </button>
      </div>
      <div className="rewind-pop-desc">{t('rewindConfirmDesc')}</div>
      {target.preview && <div className="rewind-pop-quote truncate">{target.preview}</div>}
      {hasSnapshot && (
        <label className="rewind-pop-check">
          <input type="checkbox" checked={restoreFiles} onChange={(e) => setRestoreFiles(e.target.checked)} disabled={busy} />
          <div>
            <div className="rewind-pop-check-main">
              {summary.filesChanged > 0
                ? t('rewindRestoreFilesLabel', {
                    n: summary.filesChanged,
                    add: summary.added,
                    del: summary.deleted,
                  })
                : t('rewindRestoreFilesGeneric')}
            </div>
            <div className="rewind-pop-check-sub muted small">{t('rewindRestoreFilesSub')}</div>
          </div>
        </label>
      )}
      <div className="rewind-pop-actions">
        {hasSnapshot && restoreFiles ? (
          <>
            <button type="button" className="btn small ghost" disabled={busy} onClick={onClose}>
              {t('cancel')}
            </button>
            <button type="button" className="btn small" disabled={busy} onClick={() => void runRewind(false)}>
              {t('rewindChatOnly')}
            </button>
            <button type="button" className="btn primary small" disabled={busy} onClick={() => void runRewind(true)}>
              {t('rewindChatAndFiles')}
            </button>
          </>
        ) : (
          <>
            <button type="button" className="btn small" disabled={busy} onClick={onClose}>
              {t('cancel')}
            </button>
            <button type="button" className="btn primary small" disabled={busy} onClick={() => void runRewind(false)}>
              {t('rewindConfirmAction')}
            </button>
          </>
        )}
      </div>
    </div>
  );
}
