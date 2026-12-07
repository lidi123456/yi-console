// Minimalist Quick Capture Modal (Ctrl/Cmd+Shift+N): borderless writing canvas,
// subtle pill chips for status/project/tags, clipboard screenshot paste, and Save / Save & Send to AI.

import { useEffect, useRef, useState } from 'react';
import { useBack } from '../../back';
import { getT, useLang } from '../../i18n';
import {
  closeQuickCapture,
  notesCall,
  useNotesState,
  type NoteDetail,
  type QuickCapturePrefill,
} from '../../notes';
import { errorToast, openNewSession, toast } from '../../store';
import { Icon } from '../Icon';
import { MOD } from '../Palette';

const t = getT('notes');

export function QuickCaptureHost() {
  const prefill = useNotesState((s) => s.quickCapture);
  if (!prefill) return null;
  return <QuickCaptureModal prefill={prefill} />;
}

function QuickCaptureModal({ prefill }: { prefill: QuickCapturePrefill }) {
  useLang();
  useBack(true, closeQuickCapture);
  const bootstrap = useNotesState((s) => s.bootstrap);
  const activeVault = bootstrap?.vaults.find((v) => v.id === bootstrap.activeVaultId) ?? bootstrap?.vaults[0];
  const [title, setTitle] = useState(prefill.title ?? '');
  const [body, setBody] = useState(prefill.body ?? '');
  const [project, setProject] = useState(prefill.project ?? '');
  const [tagDraft, setTagDraft] = useState((prefill.tags ?? []).join(', '));
  const [asTodo, setAsTodo] = useState(prefill.asTodo ?? false);
  const [pastedImages, setPastedImages] = useState<{ name: string; b64: string; mime: string; markdown?: string }[]>([]);
  const [saving, setSaving] = useState(false);
  const titleRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    titleRef.current?.focus();
  }, []);

  const handlePaste = (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
    const items = e.clipboardData?.items;
    if (!items) return;
    for (const it of items) {
      if (it.kind === 'file' && it.type.startsWith('image/')) {
        const f = it.getAsFile();
        if (!f) continue;
        e.preventDefault();
        const reader = new FileReader();
        reader.onload = () => {
          const res = typeof reader.result === 'string' ? reader.result : '';
          const idx = res.indexOf(',');
          if (idx > 0) {
            setPastedImages((prev) => [...prev, { name: f.name || `capture-${prev.length + 1}.png`, b64: res.slice(idx + 1), mime: f.type }]);
          }
        };
        reader.readAsDataURL(f);
      }
    }
  };

  const handleBodyKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
    if (e.key === 'Enter' && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
      const el = e.currentTarget;
      const pos = el.selectionStart;
      if (pos !== el.selectionEnd) return;
      const before = body.slice(0, pos);
      const lineStart = before.lastIndexOf('\n') + 1;
      const line = before.slice(lineStart);
      const chk = /^(\s*[-*+]\s+\[[ xX]\]\s+)(.*)$/.exec(line);
      if (chk && chk[2].trim()) {
        e.preventDefault();
        const insert = '\n- [ ] ';
        const next = body.slice(0, pos) + insert + body.slice(pos);
        setBody(next);
        requestAnimationFrame(() => el.setSelectionRange(pos + insert.length, pos + insert.length));
      }
    }
  };

  const submit = async (sendToAi: boolean) => {
    if (saving) return;
    const cleanTitle = title.trim() || body.trim().split('\n')[0]?.replace(/^#+\s*/, '').slice(0, 48) || t('quickCaptureTitle');
    setSaving(true);
    try {
      const vaultId = bootstrap?.activeVaultId || 'default';
      const properties: Record<string, unknown> = {};
      if (asTodo) properties.status = 'todo';
      if (project.trim()) properties.project = project.trim();
      const parsedTags = tagDraft
        .split(/[,\s]+/)
        .map((x) => x.trim().replace(/^#/, ''))
        .filter(Boolean);
      if (parsedTags.length) properties.tags = Array.from(new Set(parsedTags));

      // Upload pasted images first so partial upload failure never creates duplicate notes,
      // and so `res.note.body` passed to `openNewSession` includes every uploaded image link.
      const uploadedMarkdowns: string[] = [];
      if (pastedImages.length > 0) {
        const nextImgs = [...pastedImages];
        for (let i = 0; i < nextImgs.length; i++) {
          const img = nextImgs[i];
          if (img.markdown) {
            uploadedMarkdowns.push(img.markdown);
            continue;
          }
          const up = await notesCall<{ markdown: string }>('notes.uploadAsset', {
            vaultId,
            filename: img.name,
            dataBase64: img.b64,
            mimeType: img.mime,
          });
          nextImgs[i] = { ...img, markdown: up.markdown };
          setPastedImages([...nextImgs]);
          uploadedMarkdowns.push(up.markdown);
        }
      }

      const trimmedBody = body.trim();
      const baseBody = trimmedBody ? `${trimmedBody}\n` : '';
      const fullBody = uploadedMarkdowns.length
        ? baseBody
          ? `${baseBody.trimEnd()}\n\n${uploadedMarkdowns.join('\n\n')}\n`
          : `${uploadedMarkdowns.join('\n\n')}\n`
        : baseBody;

      const res = await notesCall<{ note: NoteDetail }>('notes.create', {
        vaultId,
        folder: prefill.folder ?? '',
        title: cleanTitle,
        body: fullBody,
        properties: Object.keys(properties).length ? properties : undefined,
      });

      if (prefill.linkHostId && prefill.linkSessionId) {
        await notesCall('notes.links.add', {
          vaultId: res.note.meta.vaultId,
          path: res.note.meta.path,
          hostId: prefill.linkHostId,
          sessionId: prefill.linkSessionId,
          role: 'ref',
        }).catch(() => {});
      }

      closeQuickCapture();
      toast(t('savedAsNote', { title: res.note.meta.title }));
      if (sendToAi) {
        openNewSession({
          noteRef: {
            vaultId: res.note.meta.vaultId,
            path: res.note.meta.path,
            title: res.note.meta.title,
            body: res.note.body,
            role: 'implement',
          },
        });
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="modal-bg" onClick={closeQuickCapture}>
      <div
        className="modal ui-modal notes-qc-modal"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.nativeEvent.isComposing || e.keyCode === 229) return;
          if (e.key === 'Escape') {
            e.preventDefault();
            closeQuickCapture();
          } else if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
            e.preventDefault();
            void submit(e.shiftKey);
          }
        }}
      >
        <div className="nqc-head">
          <div className="nqc-crumb">
            <Icon name="note" size={13} />
            <span>{activeVault?.name ?? t('defaultVault')}</span>
            {prefill.folder && (
              <>
                <span>{'/'}</span>
                <span>{prefill.folder}</span>
              </>
            )}
          </div>
          <button type="button" className="icon-btn" onClick={closeQuickCapture} aria-label={t('close')}>
            <Icon name="x" size={14} />
          </button>
        </div>

        <div className="nqc-body-wrap">
          <input
            ref={titleRef}
            className="nqc-title-in"
            value={title}
            placeholder={t('quickCaptureTitlePh')}
            onChange={(e) => setTitle(e.target.value)}
          />
          <textarea
            className="nqc-body-in"
            rows={5}
            value={body}
            placeholder={t('quickCaptureBodyPh')}
            onChange={(e) => setBody(e.target.value)}
            onPaste={handlePaste}
            onKeyDown={handleBodyKeyDown}
          />
          {pastedImages.length > 0 && (
            <div className="nqc-pasted">
              {pastedImages.map((img, i) => (
                <span key={i} className="nqc-pill-chip">
                  <Icon name="image" size={11} />
                  <span>{img.name}</span>
                </span>
              ))}
            </div>
          )}
          <div className="nqc-chips">
            <label className={`nqc-todo-chip ${asTodo ? 'on' : ''}`}>
              <input type="checkbox" checked={asTodo} onChange={(e) => setAsTodo(e.target.checked)} />
              <span className={`note-dot ${asTodo ? 'dot-todo' : 'dot-none'}`} />
              <span>{t('quickCaptureAsTodo')}</span>
            </label>
            <div className="nqc-pill-input">
              <Icon name="folder" size={12} />
              <input
                value={project}
                placeholder={t('projectPlaceholder')}
                onChange={(e) => setProject(e.target.value)}
              />
            </div>
            <div className="nqc-pill-input">
              <Icon name="tag" size={12} />
              <input
                value={tagDraft}
                placeholder={t('addTagPlaceholder')}
                onChange={(e) => setTagDraft(e.target.value)}
              />
            </div>
          </div>
        </div>

        <div className="nqc-ft">
          <span className="nqc-hint hide-mobile">{t('quickCaptureHint', { mod: MOD })}</span>
          <div className="nqc-acts">
            <button type="button" className="btn soft" disabled={saving} onClick={() => void submit(false)}>
              {t('quickCaptureSave')}
            </button>
            <button type="button" className="btn primary" disabled={saving} onClick={() => void submit(true)}>
              <Icon name="spark" size={13} /> {t('quickCaptureSaveAndAi')}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
