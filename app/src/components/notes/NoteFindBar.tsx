// Floating top-right Find & Replace bar for Notes (matches Yi Console's Code Editor `.ed-find` panel).
// Mounted inside `.ne-body-wrap` directly below `.ne-toolbar`, so it stays sticky over the scroll area
// across WYSIWYG, Source, and Read modes without ever overlapping the window titlebar or editor toolbar.

import { forwardRef, useEffect, useImperativeHandle, useRef, type KeyboardEvent } from 'react';
import { useBack } from '../../back';
import { getT, useLang } from '../../i18n';
import { isImeComposing, isMacPlatform, isPrimaryMod } from '../../keyboard';
import type { NoteFindQuery, NoteFindState } from './noteSearch';

const tx = getT('filePanel');
const IS_MAC = typeof navigator !== 'undefined' && navigator.platform.includes('Mac');
const GLYPH_CASE = 'Aa';
const GLYPH_WORD = 'ab';
const GLYPH_REGEX = '.*';

export interface NoteFindBarHandle {
  focusSearch: (selectAll?: boolean) => void;
  focusReplace: () => void;
}

export interface NoteFindBarProps {
  query: NoteFindQuery;
  state: NoteFindState;
  replaceOpen: boolean;
  readOnly?: boolean;
  onChangeQuery: (next: NoteFindQuery) => void;
  onToggleReplace: (open: boolean) => void;
  onPrev: () => void;
  onNext: () => void;
  onReplace: () => void;
  onReplaceAll: () => void;
  onClose: () => void;
}

export const NoteFindBar = forwardRef<NoteFindBarHandle, NoteFindBarProps>(function NoteFindBar(
  {
    query,
    state,
    replaceOpen,
    readOnly = false,
    onChangeQuery,
    onToggleReplace,
    onPrev,
    onNext,
    onReplace,
    onReplaceAll,
    onClose,
  },
  ref,
) {
  useLang();
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const replaceInputRef = useRef<HTMLInputElement | null>(null);

  useBack(true, onClose);

  useImperativeHandle(
    ref,
    () => ({
      focusSearch(selectAll = true) {
        const el = searchInputRef.current;
        if (!el) return;
        el.focus();
        if (selectAll) el.select();
      },
      focusReplace() {
        const el = replaceInputRef.current;
        if (!el) {
          searchInputRef.current?.focus();
          return;
        }
        el.focus();
        el.select();
      },
    }),
    [],
  );

  useEffect(() => {
    const el = searchInputRef.current;
    if (el) {
      el.focus();
      el.select();
    }
  }, []);

  const showReplace = !readOnly && replaceOpen;
  const altLabel = IS_MAC ? '⌥' : 'Alt+';
  const repShortcut = IS_MAC ? '⌘⌥F' : 'Ctrl+H';
  const repAllShortcut = IS_MAC ? '⌘⌥Enter' : 'Ctrl+Alt+Enter';

  const hasSearch = query.search.length > 0;
  const hasMatches = !state.invalidRegex && state.total > 0;
  const canReplace = !readOnly && !state.invalidRegex && hasSearch && state.replaceable > 0;

  let countText = '';
  let countEmpty = false;
  if (state.invalidRegex) {
    countText = tx('invalidRegex');
    countEmpty = true;
  } else if (hasSearch) {
    if (state.total === 0) {
      countText = tx('noResults');
      countEmpty = true;
    } else {
      const totalLabel = state.capped ? `${state.total}+` : String(state.total);
      countText =
        state.current >= 0
          ? tx('matchCount', { current: state.current + 1, total: totalLabel })
          : tx('matchTotalOnly', { total: totalLabel });
    }
  }

  const handlePanelKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (isImeComposing(e)) return;
    const isMac = isMacPlatform();
    const mod = isPrimaryMod(e, isMac);
    const keyLower = e.key.toLowerCase();

    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onClose();
      return;
    }
    if (mod && !e.altKey && !e.shiftKey && keyLower === 'f') {
      e.preventDefault();
      e.stopPropagation();
      searchInputRef.current?.focus();
      searchInputRef.current?.select();
      return;
    }
    if (
      !readOnly &&
      ((!isMac && e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && keyLower === 'h') ||
        (isMac && e.metaKey && e.altKey && !e.ctrlKey && !e.shiftKey && (keyLower === 'f' || e.code === 'KeyF')))
    ) {
      e.preventDefault();
      e.stopPropagation();
      onToggleReplace(true);
      window.requestAnimationFrame(() => {
        replaceInputRef.current?.focus();
        replaceInputRef.current?.select();
      });
      return;
    }
    if (e.altKey && !mod && !e.shiftKey) {
      if (keyLower === 'c' || e.code === 'KeyC') {
        e.preventDefault();
        e.stopPropagation();
        onChangeQuery({ ...query, caseSensitive: !query.caseSensitive });
        return;
      }
      if (keyLower === 'w' || e.code === 'KeyW') {
        e.preventDefault();
        e.stopPropagation();
        onChangeQuery({ ...query, wholeWord: !query.wholeWord });
        return;
      }
      if (keyLower === 'r' || e.code === 'KeyR') {
        e.preventDefault();
        e.stopPropagation();
        onChangeQuery({ ...query, regexp: !query.regexp });
        return;
      }
    }
    if (mod && e.altKey && e.key === 'Enter' && !readOnly) {
      e.preventDefault();
      e.stopPropagation();
      if (canReplace) onReplaceAll();
    }
  };

  const handleSearchKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
    if (e.key === 'Enter' && !e.ctrlKey && !e.metaKey && !e.altKey) {
      e.preventDefault();
      if (hasMatches) {
        if (e.shiftKey) onPrev();
        else onNext();
      }
    }
  };

  const handleReplaceKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
    if (e.key === 'Enter' && !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey) {
      e.preventDefault();
      if (canReplace) onReplace();
    }
  };

  return (
    <div className="ne-find-overlay" onKeyDown={handlePanelKeyDown}>
      <div className={`ed-find ne-find-card${readOnly ? ' readonly' : ''}`} role="search" aria-label={tx('find')}>
        {!readOnly && (
          <button
            type="button"
            className="ed-find-toggle"
            aria-expanded={showReplace}
            aria-label={showReplace ? tx('hideReplace') : tx('toggleReplace')}
            title={`${showReplace ? tx('hideReplace') : tx('toggleReplace')} (${repShortcut})`}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              const next = !showReplace;
              onToggleReplace(next);
              if (next) {
                window.requestAnimationFrame(() => replaceInputRef.current?.focus());
              }
            }}
          >
            <span className={`ed-find-chev${showReplace ? ' open' : ''}`}>
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <path d="M9 6l6 6-6 6" />
              </svg>
            </span>
          </button>
        )}

        <div className="ed-find-grid">
          <div className={`ed-find-field${state.invalidRegex ? ' error' : ''}`}>
            <input
              ref={searchInputRef}
              type="text"
              name="search"
              className="ed-find-input"
              spellCheck={false}
              autoComplete="off"
              placeholder={tx('find')}
              aria-label={tx('find')}
              value={query.search}
              onChange={(e) => onChangeQuery({ ...query, search: e.target.value })}
              onKeyDown={handleSearchKeyDown}
            />
            <button
              type="button"
              className={`ed-opt${query.caseSensitive ? ' on' : ''}`}
              aria-pressed={query.caseSensitive}
              aria-label={tx('matchCase')}
              title={`${tx('matchCase')} (${altLabel}C)`}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => onChangeQuery({ ...query, caseSensitive: !query.caseSensitive })}
            >
              {GLYPH_CASE}
            </button>
            <button
              type="button"
              className={`ed-opt${query.wholeWord ? ' on' : ''}`}
              aria-pressed={query.wholeWord}
              aria-label={tx('matchWholeWord')}
              title={`${tx('matchWholeWord')} (${altLabel}W)`}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => onChangeQuery({ ...query, wholeWord: !query.wholeWord })}
            >
              <u>{GLYPH_WORD}</u>
            </button>
            <button
              type="button"
              className={`ed-opt${query.regexp ? ' on' : ''}`}
              aria-pressed={query.regexp}
              aria-label={tx('useRegularExpression')}
              title={`${tx('useRegularExpression')} (${altLabel}R)`}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => onChangeQuery({ ...query, regexp: !query.regexp })}
            >
              {GLYPH_REGEX}
            </button>
          </div>

          <div className="ed-find-acts">
            <span className={`ed-count${countEmpty ? ' empty' : ''}`} aria-live="polite">
              {countText}
            </span>
            <span className="ed-sep" />
            <button
              type="button"
              name="prev"
              className="ed-ibtn"
              disabled={!hasMatches}
              aria-label={tx('previousMatch')}
              title={`${tx('previousMatch')} (Shift+Enter)`}
              onMouseDown={(e) => e.preventDefault()}
              onClick={onPrev}
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <path d="M18 15l-6-6-6 6" />
              </svg>
            </button>
            <button
              type="button"
              name="next"
              className="ed-ibtn"
              disabled={!hasMatches}
              aria-label={tx('nextMatch')}
              title={`${tx('nextMatch')} (Enter)`}
              onMouseDown={(e) => e.preventDefault()}
              onClick={onNext}
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <path d="M6 9l6 6 6-6" />
              </svg>
            </button>
            <button
              type="button"
              name="close"
              className="ed-ibtn"
              aria-label={tx('close')}
              title={`${tx('close')} (Esc)`}
              onMouseDown={(e) => e.preventDefault()}
              onClick={onClose}
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <path d="M6 6l12 12M18 6L6 18" />
              </svg>
            </button>
          </div>

          {showReplace && (
            <>
              <div className="ed-find-field ed-rep-cell">
                <input
                  ref={replaceInputRef}
                  type="text"
                  name="replace"
                  className="ed-find-input"
                  spellCheck={false}
                  autoComplete="off"
                  placeholder={tx('replaceWith')}
                  aria-label={tx('replaceWith')}
                  value={query.replace}
                  onChange={(e) => onChangeQuery({ ...query, replace: e.target.value })}
                  onKeyDown={handleReplaceKeyDown}
                />
              </div>
              <div className="ed-find-acts ed-rep-acts ed-rep-cell">
                <button
                  type="button"
                  name="replace"
                  className="ed-rbtn"
                  disabled={!canReplace}
                  title={`${tx('replace')} (Enter)`}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={onReplace}
                >
                  {tx('replace')}
                </button>
                <button
                  type="button"
                  name="replaceAll"
                  className="ed-rbtn primary"
                  disabled={!canReplace}
                  title={`${tx('replaceAll')} (${repAllShortcut})`}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={onReplaceAll}
                >
                  {tx('replaceAll')}
                </button>
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
});
