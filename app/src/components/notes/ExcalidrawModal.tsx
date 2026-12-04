// Full-screen lazy-loaded Excalidraw vector whiteboard modal for Yi Console Notes.
// Exports `.excalidraw.png` (standard PNG with embedded Excalidraw scene metadata via `exportEmbedScene: true`)
// into the vault's attachment folder, and restores the full vector scene via `loadFromBlob` when clicked again.

import '@excalidraw/excalidraw/index.css';
import {
  Excalidraw,
  MainMenu,
  THEME,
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
  onSaved: (res: WhiteboardSaveResult) => void;
  onClose: () => void;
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
  onSaved,
  onClose,
}: ExcalidrawModalProps) {
  const [, lang] = useLang();
  const dark = isAppDark();
  const darkRef = useRef(dark);
  darkRef.current = dark;
  const apiRef = useRef<ExcalidrawApi | null>(null);
  const initialVersionRef = useRef<number>(0);
  const dirtyRef = useRef(false);

  const [ready, setReady] = useState(!editSrc);
  const [canOverwrite, setCanOverwrite] = useState(Boolean(editSrc));
  const [initialData, setInitialData] = useState<ExcalidrawInitialData>(() =>
    editSrc
      ? null
      : {
          appState: {
            theme: dark ? THEME.DARK : THEME.LIGHT,
            viewBackgroundColor: dark ? '#121212' : '#ffffff',
          },
        },
  );
  const [saving, setSaving] = useState(false);

  // Load existing embedded scene when editing an `.excalidraw.png` (do NOT depend on `dark` so theme switches never clear unsaved drawings)
  useEffect(() => {
    if (!editSrc) {
      setCanOverwrite(false);
      setReady(true);
      return;
    }
    let alive = true;
    setReady(false);
    setCanOverwrite(true);
    void (async () => {
      try {
        const blob = await loadNoteAssetBlob(vaultId, editSrc, notePath, src);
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
  }, [src, vaultId, notePath, editSrc]);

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
      toast(t('whiteboardEmpty'), 'info');
      return;
    }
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
  }, [canOverwrite, editSrc, notePath, onSaved, saving, src, vaultId]);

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

  return (
    <div className="excalidraw-modal-bg" role="dialog" aria-modal="true" aria-label={t('whiteboardTitle')}>
      <div className="excalidraw-modal">
        <div className="excalidraw-modal-hd">
          <div className="excalidraw-modal-title">
            <Icon name="edit" size={14} />
            <strong>{isInPlaceEdit ? t('whiteboardEditTitle') : t('whiteboardTitle')}</strong>
            <span className="excalidraw-modal-pill hide-mobile">
              {fileLabel ?? t('whiteboardEditableHint')}
            </span>
          </div>
          <div className="excalidraw-modal-acts">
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
              }}
              initialData={initialData}
              theme={dark ? THEME.DARK : THEME.LIGHT}
              langCode={lang === 'zh' ? 'zh-CN' : 'en'}
              onChange={(elements) => {
                if (getSceneVersion(elements) !== initialVersionRef.current) {
                  dirtyRef.current = true;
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
