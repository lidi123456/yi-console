import { NodeViewContent, NodeViewWrapper, type NodeViewProps } from '@tiptap/react';
import { useContext, useEffect, useRef, useState } from 'react';
import { writeClipboard } from '../../../clipboard';
import { getT, useLang } from '../../../i18n';
import { Icon } from '../../Icon';
import { CODE_LANGS, RichEditorCtx } from './types';

const t = getT('notes');

export function CodeBlockNodeView({ node, updateAttributes }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const lang = typeof node.attrs.language === 'string' ? node.attrs.language.trim() : '';
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current) window.clearTimeout(timerRef.current);
    },
    [],
  );

  const hasCustomLang = Boolean(lang && !(CODE_LANGS as readonly string[]).includes(lang));

  const copyCode = async () => {
    const ok = await writeClipboard(node.textContent);
    if (ok) {
      setCopied(true);
      if (timerRef.current) window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => setCopied(false), 1600);
    }
  };

  return (
    <NodeViewWrapper className="nw-code-wrap">
      <div className="nw-code-bar" contentEditable={false}>
        {ctx.readOnly ? (
          <span className="nw-code-lang-pill">{lang || t('codePlainText')}</span>
        ) : (
          <select
            className="nw-code-lang"
            aria-label={t('codeLanguage')}
            value={lang}
            onChange={(e) => updateAttributes({ language: e.target.value || null })}
          >
            <option value="">{t('codePlainText')}</option>
            {hasCustomLang && <option value={lang}>{lang}</option>}
            {CODE_LANGS.map((l) => (
              <option key={l} value={l}>
                {l}
              </option>
            ))}
          </select>
        )}
        <button
          type="button"
          className={`nw-code-copy${copied ? ' copied' : ''}`}
          title={t('copyCode')}
          aria-label={t('copyCode')}
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => void copyCode()}
        >
          <Icon name={copied ? 'check' : 'copy'} size={12} />
          <span>{copied ? t('codeCopied') : t('copyCode')}</span>
        </button>
      </div>
      <pre className="nw-code-pre">
        <NodeViewContent className="nw-code-content" style={{ whiteSpace: 'pre' }} />
      </pre>
    </NodeViewWrapper>
  );
}
