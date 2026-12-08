// Full-screen lazy-loaded Excalidraw vector whiteboard modal for Yi Console Notes.
// Exports `.excalidraw.png` (standard PNG with embedded Excalidraw scene metadata via `exportEmbedScene: true`)
// into the vault's attachment folder, and restores the full vector scene via `loadFromBlob` when clicked again.

import '@excalidraw/excalidraw/index.css';
import {
  Excalidraw,
  MainMenu,
  THEME,
  convertToExcalidrawElements,
  exportToBlob,
  getNonDeletedElements,
  getSceneVersion,
  loadFromBlob,
} from '@excalidraw/excalidraw';
import { useCallback, useEffect, useRef, useState, type ComponentProps } from 'react';
import { useBack } from '../../back';
import { getT, useLang } from '../../i18n';
import { invalidateNoteAsset, loadNoteAssetBlob, notesCall } from '../../notes';
import { errorToast, toast } from '../../store';
import { isAppDark } from '../../theme';
import { Icon } from '../Icon';
import { askConfirm } from '../Overlay';
import {
  buildDiagramPresetSkeletons,
  mermaidToExcalidrawSkeletonsAsync,
  type DiagramPresetLabels,
  type WhiteboardPreset,
} from './diagramTemplates';

// Point Excalidraw at local bundled core fonts (`dist/excalidraw-assets/fonts`) to satisfy strict CSP (`font-src 'self' data:`)
if (typeof window !== 'undefined') {
  (window as Window & { EXCALIDRAW_ASSET_PATH?: string }).EXCALIDRAW_ASSET_PATH = './excalidraw-assets/';
}

const t = getT('notes');

type ExcalidrawComponentProps = ComponentProps<typeof Excalidraw>;
type ExcalidrawApi = Parameters<NonNullable<ExcalidrawComponentProps['excalidrawAPI']>>[0];
type ExcalidrawInitialData = ExcalidrawComponentProps['initialData'];

export interface WhiteboardSaveResult {
  relPath: string;
  markdown: string;
  overwritten: boolean;
}

export interface ExcalidrawModalProps {
  src?: string;
  vaultId: string;
  notePath: string;
  /** When set, restores the embedded vector scene from this `.excalidraw.png` and overwrites it in place on save. */
  editSrc?: string | null;
  /** Optional starting template (`blank`, `flowchart`, or `sequence`) when creating a new diagram. */
  preset?: WhiteboardPreset;
  /** Optional Mermaid diagram source to convert into editable draggable Excalidraw elements. */
  initialMermaidCode?: string | null;
  onSaved: (res: WhiteboardSaveResult) => void;
  /** Called when the user empties an existing whiteboard and confirms deleting it from the note. */
  onDelete?: () => void;
  onClose: () => void;
}

function localizedPresetLabels(): DiagramPresetLabels {
  return {
    flowStart: t('diagFlowStart'),
    flowCondition: t('diagFlowCondition'),
    flowExecute: t('diagFlowExecute'),
    flowError: t('diagFlowError'),
    flowDone: t('diagFlowDone'),
    flowYes: t('diagFlowYes'),
    flowNo: t('diagFlowNo'),
    seqClient: t('diagSeqClient'),
    seqGateway: t('diagSeqGateway'),
    seqService: t('diagSeqService'),
    seqMsg1: t('diagSeqMsg1'),
    seqMsg2: t('diagSeqMsg2'),
    seqMsg3: t('diagSeqMsg3'),
    seqMsg4: t('diagSeqMsg4'),
  };
}

function blobToBase64(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const s = typeof reader.result === 'string' ? reader.result : '';
      const comma = s.indexOf(',');
      if (comma < 0) reject(new Error('Failed to encode PNG blob'));
      else resolve(s.slice(comma + 1));
    };
    reader.onerror = () => reject(reader.error ?? new Error('FileReader error'));
    reader.readAsDataURL(blob);
  });
}

export default function ExcalidrawModal({
  src,
  vaultId,
  notePath,
  editSrc,
  preset = 'blank',
  initialMermaidCode,
  onSaved,
  onDelete,
  onClose,
}: ExcalidrawModalProps) {
  const [, lang] = useLang();
  const dark = isAppDark();
  const darkRef = useRef(dark);
  darkRef.current = dark;
  const modalRef = useRef<HTMLDivElement | null>(null);
  const apiRef = useRef<ExcalidrawApi | null>(null);
  const initialVersionRef = useRef<number>(0);
  const dirtyRef = useRef(false);

  // Pull keyboard focus out of the underlying note editor immediately on open
  useEffect(() => {
    modalRef.current?.focus({ preventScroll: true });
  }, []);

  // Acquire a leased advisory edit lock while editing an existing `.excalidraw.png` so AI `patch_board` / `undo`
  // cannot overwrite the whiteboard concurrently while open, while automatically expiring if the tab crashes.
  useEffect(() => {
    if (!editSrc) return;
    const lockId = `modal-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
    const acquireArgs = { vaultId, relPath: editSrc, notePath, lockId, locked: true };
    const releaseArgs = { lockId, locked: false };
    void notesCall('notes.boardLock', acquireArgs, src).catch(() => {});
    const renewTimer = window.setInterval(() => {
      void notesCall('notes.boardLock', acquireArgs, src).catch(() => {});
    }, 25_000);
    const onUnload = () => {
      void notesCall('notes.boardLock', releaseArgs, src).catch(() => {});
    };
    window.addEventListener('beforeunload', onUnload);
    return () => {
      window.clearInterval(renewTimer);
      window.removeEventListener('beforeunload', onUnload);
      void notesCall('notes.boardLock', releaseArgs, src).catch(() => {});
    };
  }, [src, vaultId, notePath, editSrc]);

  const isEngineeringDiagram = Boolean(initialMermaidCode) || preset === 'flowchart' || preset === 'sequence';
  const [ready, setReady] = useState(!editSrc && !initialMermaidCode);
  const [canOverwrite, setCanOverwrite] = useState(Boolean(editSrc));
  const autoFitPendingRef = useRef(Boolean(editSrc || initialMermaidCode || preset !== 'blank'));
  const [initialData, setInitialData] = useState<ExcalidrawInitialData>(() => {
    if (editSrc || initialMermaidCode) return null;
    const baseAppState = {
      theme: dark ? THEME.DARK : THEME.LIGHT,
      viewBackgroundColor: dark ? '#121212' : '#ffffff',
      ...(isEngineeringDiagram
        ? {
            currentItemRoughness: 0,
            currentItemFontFamily: 2,
            currentItemStrokeWidth: 1.5,
          }
        : {}),
    };
    const skeletons =
      preset !== 'blank'
        ? buildDiagramPresetSkeletons(preset, { dark, labels: localizedPresetLabels() })
        : [];
    if (skeletons.length > 0) {
      const elements = convertToExcalidrawElements(
        skeletons as Parameters<typeof convertToExcalidrawElements>[0],
        { regenerateIds: false },
      );
      initialVersionRef.current = getSceneVersion(elements);
      return {
        elements,
        appState: baseAppState,
        scrollToContent: true,
      };
    }
    return { appState: baseAppState };
  });
  const [saving, setSaving] = useState(false);
  const [emptyNotice, setEmptyNotice] = useState<string | null>(null);

  const autoFitRafRef = useRef<number | null>(null);
  const fitViewportSoon = useCallback((api: ExcalidrawApi) => {
    if (!autoFitPendingRef.current) return;
    autoFitPendingRef.current = false;
    if (autoFitRafRef.current !== null) {
      cancelAnimationFrame(autoFitRafRef.current);
      autoFitRafRef.current = null;
    }
    autoFitRafRef.current = requestAnimationFrame(() => {
      autoFitRafRef.current = requestAnimationFrame(() => {
        autoFitRafRef.current = null;
        if (apiRef.current !== api) return;
        const els = getNonDeletedElements(api.getSceneElements());
        if (els.length === 0) return;
        api.scrollToContent(els, {
          fitToViewport: true,
          viewportZoomFactor: 0.86,
          maxZoom: 1,
          animate: false,
        });
      });
    });
  }, []);

  useEffect(() => {
    return () => {
      if (autoFitRafRef.current !== null) {
        cancelAnimationFrame(autoFitRafRef.current);
        autoFitRafRef.current = null;
      }
      apiRef.current = null;
    };
  }, []);

  // Load existing embedded scene (`editSrc`) OR convert Mermaid diagram via exact rendered SVG geometry (`initialMermaidCode`)
  useEffect(() => {
    if (!editSrc && !initialMermaidCode) {
      setCanOverwrite(false);
      setReady(true);
      return;
    }
    let alive = true;
    setReady(false);
    autoFitPendingRef.current = true;

    if (!editSrc && initialMermaidCode) {
      setCanOverwrite(false);
      void (async () => {
        try {
          const skeletons = await mermaidToExcalidrawSkeletonsAsync(initialMermaidCode, {
            dark: darkRef.current,
            labels: localizedPresetLabels(),
          });
          if (!alive) return;
          const elements = convertToExcalidrawElements(
            skeletons as Parameters<typeof convertToExcalidrawElements>[0],
            { regenerateIds: false },
          );
          initialVersionRef.current = getSceneVersion(elements);
          dirtyRef.current = false;
          setInitialData({
            elements,
            appState: {
              theme: darkRef.current ? THEME.DARK : THEME.LIGHT,
              viewBackgroundColor: darkRef.current ? '#121212' : '#ffffff',
              currentItemRoughness: 0,
              currentItemFontFamily: 2,
              currentItemStrokeWidth: 1.5,
            },
            scrollToContent: true,
          });
        } catch {
          if (!alive) return;
          initialVersionRef.current = 0;
          dirtyRef.current = false;
          setInitialData({
            appState: {
              theme: darkRef.current ? THEME.DARK : THEME.LIGHT,
              viewBackgroundColor: darkRef.current ? '#121212' : '#ffffff',
            },
          });
        } finally {
          if (alive) setReady(true);
        }
      })();
      return () => {
        alive = false;
      };
    }

    setCanOverwrite(true);
    void (async () => {
      try {
        const blob = await loadNoteAssetBlob(vaultId, editSrc!, notePath, src);
        if (!alive) return;
        if (!blob) throw new Error('Asset not found');
        const restored = await loadFromBlob(blob, null, null);
        if (!alive) return;
        const elements = restored.elements ?? [];
        initialVersionRef.current = getSceneVersion(elements);
        dirtyRef.current = false;
        setCanOverwrite(true);
        setInitialData({
          elements,
          appState: {
            ...restored.appState,
            theme: darkRef.current ? THEME.DARK : THEME.LIGHT,
          },
          files: restored.files,
          scrollToContent: true,
        });
      } catch {
        if (!alive) return;
        // Loading embedded vector scene failed: fall back to a new file so saving never destroys the original image
        setCanOverwrite(false);
        toast(t('whiteboardLoadFailed'), 'info');
        initialVersionRef.current = 0;
        dirtyRef.current = false;
        setInitialData({
          appState: {
            theme: darkRef.current ? THEME.DARK : THEME.LIGHT,
            viewBackgroundColor: darkRef.current ? '#121212' : '#ffffff',
          },
        });
      } finally {
        if (alive) setReady(true);
      }
    })();
    return () => {
      alive = false;
    };
  }, [src, vaultId, notePath, editSrc, initialMermaidCode]);

  const handleRequestClose = useCallback(async () => {
    if (saving) return;
    if (dirtyRef.current) {
      const ok = await askConfirm({ title: t('whiteboardDiscardConfirm'), danger: true });
      if (!ok) return;
    }
    onClose();
  }, [onClose, saving]);

  useBack(true, () => {
    void handleRequestClose();
  });

  const handleSave = useCallback(async () => {
    const api = apiRef.current;
    if (!api || saving) return;
    const nonDeleted = getNonDeletedElements(api.getSceneElements());
    if (nonDeleted.length === 0) {
      if (canOverwrite && editSrc && onDelete) {
        const ok = await askConfirm({ title: t('whiteboardEmptyDeleteConfirm'), danger: true });
        if (ok) {
          dirtyRef.current = false;
          setEmptyNotice(null);
          onDelete();
          toast(t('whiteboardDeleted'));
        }
        return;
      }
      const msg = t('whiteboardEmpty');
      setEmptyNotice(msg);
      toast(msg, 'info');
      return;
    }
    setEmptyNotice(null);
    setSaving(true);
    try {
      const appState = api.getAppState();
      const files = api.getFiles();
      const blob = await exportToBlob({
        elements: nonDeleted,
        appState: {
          ...appState,
          exportBackground: true,
          exportEmbedScene: true,
          exportWithDarkMode: appState.theme === 'dark',
        },
        files,
        mimeType: 'image/png',
        exportPadding: 24,
      });
      const b64 = await blobToBase64(blob);
      const overwriteTarget = canOverwrite && editSrc ? editSrc : undefined;
      const up = await notesCall<{ relPath: string; markdown: string; overwritten?: boolean }>(
        'notes.uploadAsset',
        {
          vaultId,
          notePath,
          filename: overwriteTarget ? undefined : 'whiteboard.excalidraw.png',
          overwritePath: overwriteTarget,
          alt: t('whiteboardAlt'),
          dataBase64: b64,
          mimeType: 'image/png',
        },
        src,
      );
      invalidateNoteAsset(vaultId, up.relPath, src);
      if (overwriteTarget && overwriteTarget !== up.relPath) {
        invalidateNoteAsset(vaultId, overwriteTarget, src);
      }
      dirtyRef.current = false;
      toast(t(up.overwritten ? 'whiteboardUpdated' : 'whiteboardInserted'));
      onSaved({ relPath: up.relPath, markdown: up.markdown, overwritten: Boolean(up.overwritten) });
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  }, [canOverwrite, editSrc, notePath, onDelete, onSaved, saving, src, vaultId]);

  // Support Ctrl/Cmd+S inside the whiteboard modal
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 's') {
        e.preventDefault();
        e.stopPropagation();
        void handleSave();
      }
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [handleSave]);

  const isInPlaceEdit = Boolean(canOverwrite && editSrc);
  const fileLabel = isInPlaceEdit && editSrc ? editSrc.split('/').pop() ?? editSrc : null;
  const modalTitle = isInPlaceEdit
    ? t('whiteboardEditTitle')
    : initialMermaidCode
      ? t('whiteboardConvertTitle')
      : preset === 'flowchart'
        ? t('whiteboardFlowTitle')
        : preset === 'sequence'
          ? t('whiteboardSeqTitle')
          : t('whiteboardTitle');

  return (
    <div
      ref={modalRef}
      tabIndex={-1}
      className="excalidraw-modal-bg"
      role="dialog"
      aria-modal="true"
      aria-label={modalTitle}
    >
      <div className="excalidraw-modal">
        <div className="excalidraw-modal-hd">
          <div className="excalidraw-modal-title">
            <Icon name="edit" size={14} />
            <strong>{modalTitle}</strong>
            <span className="excalidraw-modal-pill hide-mobile">
              {fileLabel ?? t('whiteboardEditableHint')}
            </span>
          </div>
          <div className="excalidraw-modal-acts">
            {emptyNotice && (
              <span className="excalidraw-empty-hint" role="status">
                {emptyNotice}
              </span>
            )}
            <button
              type="button"
              className="btn small"
              disabled={saving}
              onClick={() => void handleRequestClose()}
            >
              {t('cancel')}
            </button>
            <button
              type="button"
              className="btn primary small"
              disabled={saving || !ready}
              onClick={() => void handleSave()}
            >
              <Icon name="check" size={13} />
              <span>
                {saving
                  ? t('whiteboardSaving')
                  : isInPlaceEdit
                    ? t('whiteboardSaveUpdate')
                    : t('whiteboardSaveInsert')}
              </span>
            </button>
          </div>
        </div>

        <div className="excalidraw-stage">
          {!ready ? (
            <div className="excalidraw-loading">{t('whiteboardLoading')}</div>
          ) : (
            <Excalidraw
              excalidrawAPI={(api) => {
                apiRef.current = api;
                fitViewportSoon(api);
              }}
              initialData={initialData}
              theme={dark ? THEME.DARK : THEME.LIGHT}
              langCode={lang === 'zh' ? 'zh-CN' : 'en'}
              onChange={(elements) => {
                if (getSceneVersion(elements) !== initialVersionRef.current) {
                  dirtyRef.current = true;
                }
                if (getNonDeletedElements(elements).length > 0) {
                  setEmptyNotice((prev) => (prev ? null : prev));
                }
              }}
              UIOptions={{
                canvasActions: {
                  loadScene: false,
                  saveToActiveFile: false,
                  export: false,
                  saveAsImage: true,
                  toggleTheme: true,
                  clearCanvas: true,
                },
              }}
            >
              <MainMenu>
                <MainMenu.DefaultItems.SaveAsImage />
                <MainMenu.DefaultItems.ClearCanvas />
                <MainMenu.Separator />
                <MainMenu.DefaultItems.ToggleTheme />
                <MainMenu.DefaultItems.ChangeCanvasBackground />
              </MainMenu>
            </Excalidraw>
          )}
        </div>
      </div>
    </div>
  );
}
