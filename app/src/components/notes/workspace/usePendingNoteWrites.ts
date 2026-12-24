import { useRef, useState } from 'react';
import { getT } from '../../../i18n';
import {
  dismissNoteActivity,
  invalidateNoteAsset,
  notesCall,
  refreshNotesBootstrap,
  type NoteDetail,
  type PendingWrite,
} from '../../../notes';
import { errorToast, toast } from '../../../store';
import { applySingleDiffHunk, computeNoteDiff, rejectSingleDiffHunk } from '../noteDiff';
import { getPendingWriteForDetail, isConflictRpcError } from './workspaceState';

const t = getT('notes');

export function usePendingNoteWrites(opts: {
  src: string;
  pendingWrites: PendingWrite[];
  reloadPanes: (force: boolean) => void;
}) {
  const [pendingOverrides, setPendingOverrides] = useState<Record<string, string>>({});
  const partialPendingEtagsRef = useRef<Record<string, string>>({});

  const getPendingFor = (det: NoteDetail | null) => getPendingWriteForDetail(opts.pendingWrites, det);

  const getPendingProposedFor = (pw: PendingWrite | null): string | null =>
    pw ? pendingOverrides[pw.pendingId] ?? pw.proposedRaw ?? null : null;

  const clearPendingOverride = (pid: string) => {
    delete partialPendingEtagsRef.current[pid];
    setPendingOverrides((cur) => {
      if (!(pid in cur)) return cur;
      const next = { ...cur };
      delete next[pid];
      return next;
    });
  };

  const handleAcceptAllPendingFor = async (det: NoteDetail | null) => {
    const pw = getPendingFor(det);
    if (!pw) return;
    const proposed = pendingOverrides[pw.pendingId] ?? pw.proposedRaw ?? undefined;
    const expectedEtag = partialPendingEtagsRef.current[pw.pendingId] ?? pw.baseEtag ?? undefined;
    try {
      await notesCall(
        'notes.resolvePending',
        { pendingId: pw.pendingId, approve: true, editedRaw: proposed, expectedEtag },
        opts.src,
      );
      clearPendingOverride(pw.pendingId);
      if (pw.assetRelPath) {
        invalidateNoteAsset(pw.vaultId, pw.assetRelPath, opts.src);
      }
      await refreshNotesBootstrap(opts.src || undefined);
      opts.reloadPanes(true);
      toast(t('saved'));
    } catch (e) {
      errorToast(e);
    }
  };

  const handleRejectAllPendingFor = async (det: NoteDetail | null) => {
    const pw = getPendingFor(det);
    if (!pw) return;
    try {
      await notesCall('notes.resolvePending', { pendingId: pw.pendingId, approve: false }, opts.src);
      clearPendingOverride(pw.pendingId);
      await refreshNotesBootstrap(opts.src || undefined);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleAcceptHunkFor = async (det: NoteDetail | null, hunkId: string) => {
    const pw = getPendingFor(det);
    const proposed = getPendingProposedFor(pw);
    if (!det || !pw || !proposed) return;
    const nextRaw = applySingleDiffHunk(det.raw, proposed, hunkId);
    const remaining = computeNoteDiff(nextRaw, proposed);
    const expectedEtag = partialPendingEtagsRef.current[pw.pendingId] ?? pw.baseEtag ?? det.meta.etag;
    if (remaining.hunks.length === 0) {
      try {
        await notesCall(
          'notes.resolvePending',
          { pendingId: pw.pendingId, approve: true, editedRaw: nextRaw, expectedEtag },
          opts.src,
        );
        clearPendingOverride(pw.pendingId);
        if (pw.assetRelPath) {
          invalidateNoteAsset(pw.vaultId, pw.assetRelPath, opts.src);
        }
        await refreshNotesBootstrap(opts.src || undefined);
        opts.reloadPanes(true);
        toast(t('saved'));
      } catch (e) {
        errorToast(e);
      }
    } else {
      try {
        const res = await notesCall<{ note: NoteDetail }>(
          'notes.save',
          { vaultId: det.meta.vaultId, path: det.meta.path, raw: nextRaw, expectedEtag },
          opts.src,
        );
        partialPendingEtagsRef.current[pw.pendingId] = res.note.meta.etag;
        opts.reloadPanes(true);
      } catch (e) {
        if (!isConflictRpcError(e)) errorToast(e);
      }
    }
  };

  const handleRejectHunkFor = async (det: NoteDetail | null, hunkId: string) => {
    const pw = getPendingFor(det);
    const proposed = getPendingProposedFor(pw);
    if (!det || !pw || !proposed) return;
    const nextProposed = rejectSingleDiffHunk(det.raw, proposed, hunkId);
    const remaining = computeNoteDiff(det.raw, nextProposed);
    if (remaining.hunks.length === 0) {
      const assetBase = pw.assetRelPath?.split('/').pop() ?? '';
      const boardAlreadyInserted = Boolean(
        pw.op === 'create_board' && pw.assetRelPath && assetBase && det.raw.includes(assetBase),
      );
      if (boardAlreadyInserted) {
        const expectedEtag = partialPendingEtagsRef.current[pw.pendingId] ?? pw.baseEtag ?? det.meta.etag;
        try {
          await notesCall(
            'notes.resolvePending',
            { pendingId: pw.pendingId, approve: true, editedRaw: det.raw, expectedEtag },
            opts.src,
          );
          clearPendingOverride(pw.pendingId);
          invalidateNoteAsset(pw.vaultId, pw.assetRelPath!, opts.src);
          await refreshNotesBootstrap(opts.src || undefined);
          opts.reloadPanes(true);
          toast(t('saved'));
        } catch (e) {
          errorToast(e);
        }
      } else {
        await handleRejectAllPendingFor(det);
      }
    } else {
      setPendingOverrides((cur) => ({ ...cur, [pw.pendingId]: nextProposed }));
    }
  };

  const handleUndoActivity = async (undoId: string, actId: string) => {
    try {
      await notesCall('notes.undo', { undoId }, opts.src);
      dismissNoteActivity(actId);
      opts.reloadPanes(true);
      toast(t('undone'));
    } catch (e) {
      errorToast(e);
    }
  };

  return {
    getPendingFor,
    getPendingProposedFor,
    handleAcceptAllPendingFor,
    handleRejectAllPendingFor,
    handleAcceptHunkFor,
    handleRejectHunkFor,
    handleUndoActivity,
  };
}
