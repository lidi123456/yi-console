import type { MouseEvent as ReactMouseEvent, ReactNode } from 'react';
import type { DiffRulerStats } from '../../diffOverviewModel';
import { hasTextBuffer, type OpenCommitFile, type OpenFile } from '../../fileTabPredicates';
import { getT, trErr } from '../../i18n';
import { fmtShortcut } from '../../keyboard';
import { toast } from '../../store';
import { CodeEditor, type EditorMenuCtx } from '../CodeEditor';
import { IS_MAC, type NavTrigger } from '../EditorCodeNav';
import { CommitDetails } from '../GitHistory';
import { Icon } from '../Icon';
import type { MenuItem } from '../Overlay';
import type { QuickMode } from '../QuickOpen';
import { FileIcon, gitMark } from '../fileIcons';
import { Breadcrumbs } from './Breadcrumbs';
import { baseName, join, saveStateText, sepOf, type GitInfo, type SaveState } from './utils';

const tx = getT('filePanel');

export function MergeToolbarButtons({
  diffStats,
  diffCollapse,
  onPrev,
  onNext,
  onFlipCollapse,
}: {
  diffStats: DiffRulerStats;
  diffCollapse: boolean;
  onPrev: () => void;
  onNext: () => void;
  onFlipCollapse: () => void;
}) {
  return (
    <>
      {diffStats.total > 0 && (
        <span
          className="wp-diff-cnt"
          title={tx('diffChangeProgress', { cur: Math.max(1, diffStats.activeIndex + 1), total: diffStats.total })}
        >
          {`${Math.max(1, diffStats.activeIndex + 1)} / ${diffStats.total}`}
        </span>
      )}
      <button
        className="icon-btn"
        title={tx('previousChange', { key: fmtShortcut('F5', { shift: true, alt: true, mac: IS_MAC }) })}
        onClick={onPrev}
      >
        <Icon name="up" size={14} />
      </button>
      <button
        className="icon-btn"
        title={tx('nextChange', { key: fmtShortcut('F5', { alt: true, mac: IS_MAC }) })}
        onClick={onNext}
      >
        <Icon name="down" size={14} />
      </button>
      <button
        className="icon-btn"
        title={diffCollapse ? tx('showUnchangedRegions') : tx('collapseUnchangedRegions')}
        onClick={onFlipCollapse}
      >
        <Icon name={diffCollapse ? 'unfold-all' : 'fold-all'} size={14} />
      </button>
    </>
  );
}

export function PanelTopBar({
  root,
  cwd,
  combinedDiffOpen,
  treeOpen,
  canSideChat,
  panelBtns,
  onToggleTree,
  onOpenPlusMenu,
  onOpenWeb,
}: {
  root: string | null;
  cwd: string;
  combinedDiffOpen: boolean;
  treeOpen: boolean;
  canSideChat: boolean;
  panelBtns: ReactNode;
  onToggleTree: () => void;
  onOpenPlusMenu: (e: ReactMouseEvent<HTMLElement>) => void;
  onOpenWeb: () => void;
}) {
  return (
    <div className="wp-top">
      <Icon name="folder" size={14} />
      <span className="wp-title truncate" title={root ?? cwd}>
        {baseName(root ?? cwd) || root || cwd}
      </span>
      <div className="grow" />
      {combinedDiffOpen && (
        <button
          type="button"
          className={`icon-btn ${treeOpen ? 'active' : ''}`}
          title={treeOpen ? tx('hideFileTree') : tx('showFileTree')}
          onClick={onToggleTree}
        >
          <Icon name="fileTree" size={14} />
        </button>
      )}
      <button
        className="icon-btn"
        title={canSideChat ? tx('sideChatPlusTip') : tx('openWebPageNewBrowser')}
        onClick={canSideChat ? onOpenPlusMenu : onOpenWeb}
      >
        <Icon name={canSideChat ? 'plus' : 'globe'} size={14} />
      </button>
      {panelBtns}
    </div>
  );
}

export function CommitHeaderBar({
  file,
  navBtns,
  commitInfo,
  mergeBtns,
  wide,
  singleFile,
  layout,
  git,
  onToggleCommitInfo,
  onFlipLayout,
  onOpenFile,
}: {
  file: OpenCommitFile;
  navBtns: ReactNode;
  commitInfo: boolean;
  mergeBtns: ReactNode;
  wide: boolean;
  singleFile: boolean;
  layout: 'split' | 'unified';
  git: GitInfo | null;
  onToggleCommitInfo: () => void;
  onFlipLayout: () => void;
  onOpenFile: (path: string) => void;
}) {
  return (
    <>
      <div className="wp-head">
        {navBtns}
        {file.commit.baseHash ? (
          <div className="wp-commit-title truncate" title={tx('reviewRangeReadOnly')}>
            <span className="pd-tag">
              {`${file.commit.baseHash.slice(0, 7)}..${file.commit.hash.slice(0, 7)}`}
            </span>
            <span className="muted truncate">{file.commit.rel}</span>
          </div>
        ) : (
          <button
            className="wp-commit-title truncate"
            aria-expanded={commitInfo}
            title={tx('showCommitDetails')}
            onClick={onToggleCommitInfo}
          >
            <span className="pd-tag">{file.commit.hash.slice(0, 7)}</span>
            <span className="truncate">{file.commit.subject}</span>
            <span className="muted truncate">{file.commit.rel}</span>
            <span className={`chev ${commitInfo ? 'open' : ''}`}>
              <Icon name="chevron" size={12} />
            </span>
          </button>
        )}
        <div className="wp-actions">
          <span className="hide-mobile">{tx('readOnly')}</span>
          {mergeBtns}
          {wide && !singleFile && (
            <button
              className="icon-btn"
              title={layout === 'split' ? tx('switchToStacked') : tx('switchToSideBySide')}
              onClick={onFlipLayout}
            >
              <Icon name={layout === 'split' ? 'rows' : 'columns'} size={14} />
            </button>
          )}
          {git && !gitMark(file.commit.status)[0].includes('D') && (
            <button
              className="icon-btn"
              title={tx('openThisFileInThe')}
              onClick={() => onOpenFile(join(git.repo, file.commit.rel.split('/').join(sepOf(git.repo))))}
            >
              <Icon name="file" size={14} />
            </button>
          )}
        </div>
      </div>
      {!file.commit.baseHash && commitInfo && (
        <div className="wp-commit-detail">
          <CommitDetails
            hash={file.commit.hash}
            author={file.commit.author}
            time={file.commit.time}
            message={file.commit.message}
          />
        </div>
      )}
    </>
  );
}

export function WorkspaceFileHeaderBar({
  hostId,
  root,
  cwd,
  file,
  curDiskPath,
  navBtns,
  compare,
  hidden,
  git,
  dirty,
  visible,
  state,
  saveState,
  saveError,
  connected,
  viewing,
  mergeBtns,
  wide,
  singleFile,
  layout,
  isDiff,
  hasFileChange,
  csv,
  html,
  ipynb,
  md,
  preview,
  mdSplit,
  nameOf,
  rel,
  onOpenFile,
  onConflictMenu,
  onSave,
  onEndCompare,
  onFlipLayout,
  onSetPreview,
  onPickMdMode,
  onOpenQuick,
  onFileMenu,
}: {
  hostId: string;
  root: string | null;
  cwd: string;
  file: OpenFile;
  curDiskPath: string | null;
  navBtns: ReactNode;
  compare: { path: string; text: string; replace?: boolean } | null;
  hidden: boolean;
  git: GitInfo | null;
  dirty: boolean;
  visible: boolean;
  state: 'dirty' | SaveState;
  saveState: SaveState;
  saveError: string;
  connected: boolean;
  viewing: 'file' | 'diff' | 'compare';
  mergeBtns: ReactNode;
  wide: boolean;
  singleFile: boolean;
  layout: 'split' | 'unified';
  isDiff: boolean;
  hasFileChange: boolean;
  csv: boolean;
  html: boolean;
  ipynb: boolean;
  md: boolean;
  preview: boolean;
  mdSplit: boolean;
  nameOf: (t: string) => string;
  rel: (p: string) => string;
  onOpenFile: (path: string, diff?: boolean) => void;
  onConflictMenu: (e: ReactMouseEvent<HTMLElement>) => void;
  onSave: () => void;
  onEndCompare: () => void;
  onFlipLayout: () => void;
  onSetPreview: (v: boolean) => void;
  onPickMdMode: (m: 'source' | 'split' | 'preview') => void;
  onOpenQuick: (m: QuickMode) => void;
  onFileMenu: (e: ReactMouseEvent<HTMLElement>) => void;
}) {
  return (
    <div className="wp-head">
      {navBtns}
      {compare ? (
        <div className="wp-compare-title truncate" title={`${curDiskPath ?? file.path}\n${compare.path}`}>
          <span className="pd-tag del">{baseName(curDiskPath ?? file.path)}</span>
          <Icon name="forward" size={12} />
          <span className="pd-tag add">{compare.replace ? tx('afterReplace') : rel(compare.path)}</span>
        </div>
      ) : file.kind === 'untitled' ? (
        <span className="wp-untitled-title truncate">{nameOf(file.path)}</span>
      ) : (
        <Breadcrumbs
          hostId={hostId}
          root={root ?? cwd}
          path={curDiskPath ?? file.path}
          hidden={hidden}
          git={git}
          onOpen={(p) => onOpenFile(p)}
          dirty={dirty}
          visible={visible}
        />
      )}
      <div className="wp-actions">
        {state && (
          <span className={state === 'error' || state === 'conflict' ? 'wp-err' : ''} title={saveError ? trErr(saveError) : undefined}>
            {saveStateText(state)}
          </span>
        )}
        {file.kind === 'text' && file.truncated && <span>{tx('readOnlyFirst1mb')}</span>}
        {file.kind === 'text' && !file.truncated && file.notUtf8 && (
          <span title={tx('shownAsUtf8With')}>{tx('readOnlyNotUtf8')}</span>
        )}
        {dirty &&
          (saveState === 'conflict' ? (
            <button className="btn small primary" disabled={!connected} onClick={onConflictMenu}>
              {tx('resolveConflict')}
            </button>
          ) : (
            <button
              className="btn small primary"
              disabled={!connected || saveState === 'saving'}
              onClick={onSave}
              title={tx('saveCtrlS', { key: fmtShortcut('S', { mod: true, mac: IS_MAC }) })}
            >
              <Icon name="save" size={13} /> {tx('save')}
            </button>
          ))}
        {compare && (
          <button className="btn small" onClick={onEndCompare}>
            {tx('endCompare')}
          </button>
        )}
        {viewing !== 'file' && mergeBtns}
        {viewing !== 'file' && wide && !singleFile && (
          <button
            className="icon-btn"
            title={layout === 'split' ? tx('switchToStacked') : tx('switchToSideBySide')}
            onClick={onFlipLayout}
          >
            <Icon name={layout === 'split' ? 'rows' : 'columns'} size={14} />
          </button>
        )}
        {isDiff && file.kind !== 'deleted' && !compare && curDiskPath && (
          <button
            className="icon-btn"
            title={tx('openFileAction')}
            aria-label={tx('openFileAction')}
            onClick={() => onOpenFile(curDiskPath, false)}
          >
            <Icon name="file" size={14} />
          </button>
        )}
        {!isDiff && hasFileChange && file.kind !== 'deleted' && !compare && curDiskPath && (
          <button
            className="icon-btn"
            title={tx('openChangesAction')}
            aria-label={tx('openChangesAction')}
            onClick={() => onOpenFile(curDiskPath, true)}
          >
            <Icon name="diff" size={14} />
          </button>
        )}
        {(csv || html || ipynb) && viewing === 'file' && (
          <div className="seg wp-seg">
            <button className={!preview ? 'active' : ''} onClick={() => onSetPreview(false)}>
              {tx('source')}
            </button>
            <button
              className={preview ? 'active' : ''}
              onClick={() => onSetPreview(true)}
              title={html ? tx('showsTheSavedFileRefreshes') : undefined}
            >
              {csv ? tx('table') : ipynb ? tx('notebookModeLabel') : tx('preview')}
            </button>
          </div>
        )}
        {md && viewing === 'file' && (
          <div className="seg wp-seg">
            <button className={!preview && !(mdSplit && wide) ? 'active' : ''} onClick={() => onPickMdMode('source')}>
              {tx('source')}
            </button>
            {wide && (
              <button
                className={!preview && mdSplit ? 'active' : ''}
                onClick={() => onPickMdMode('split')}
                title={tx('editOnTheLeftLive')}
              >
                {tx('split')}
              </button>
            )}
            <button className={preview ? 'active' : ''} onClick={() => onPickMdMode('preview')}>
              {tx('preview')}
            </button>
          </div>
        )}
        {(viewing === 'file' || viewing === 'diff') && hasTextBuffer(file) && (!preview || md || viewing === 'diff') && (
          <button
            className="icon-btn"
            title={tx('outlineGoToAFunction', { v: navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+' })}
            onClick={() => onOpenQuick('@')}
          >
            <Icon name="outline" size={14} />
          </button>
        )}
        <button className="icon-btn" title={tx('moreFileActions')} onClick={onFileMenu}>
          <Icon name="more" size={16} />
        </button>
      </div>
    </div>
  );
}

export function EmptyWorkspacePane({
  view,
  openingPath,
  onNewUntitled,
}: {
  view: 'all' | 'changes' | 'search';
  openingPath: string | null;
  onNewUntitled: () => void;
}) {
  return (
    <div className="wp-main wp-empty" onDoubleClick={onNewUntitled}>
      <Icon name="file" size={28} />
      <div>{view === 'changes' ? tx('pickAChangedFileOr') : tx('pickAFileInThe')}</div>
      <div className="muted small">
        {tx('pToOpenAFile', { v: navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+' })}
      </div>
      {openingPath && (
        <div className="wp-loading-overlay" role="status">
          <span className="spinner" />
          <span>{tx('openingFile', { name: baseName(openingPath) })}</span>
        </div>
      )}
    </div>
  );
}

export function SecondEditorPane({
  file,
  second,
  wrap,
  standalone,
  rel,
  editorMenu,
  onFlushActiveEditor,
  onCompare,
  onEditOnLeft,
  onClose,
  onToggleWrap,
  onCodeNav,
  onPushContextRef,
}: {
  file: OpenFile;
  second: OpenFile;
  wrap: boolean;
  standalone?: boolean;
  rel: (p: string) => string;
  editorMenu: (path: string) => (c: EditorMenuCtx) => (MenuItem | '-')[];
  onFlushActiveEditor: () => void;
  onCompare: (c: { path: string; text: string }) => void;
  onEditOnLeft: (path: string) => void;
  onClose: () => void;
  onToggleWrap: () => void;
  onCodeNav: (t: NavTrigger, path: string) => void;
  onPushContextRef: (
    targetPath: string,
    snip: { kind: 'diff' | 'code'; fromLine: number; toLine: number; content: string },
  ) => void;
}) {
  return (
    <div className="wp-second">
      <div className="wp-second-head">
        <FileIcon name={baseName(second.path)} size={13} />
        <span className="truncate" title={second.path}>
          {rel(second.path)}
        </span>
        <span className="muted small">{tx('readOnly')}</span>
        <div className="grow" />
        <button
          className="icon-btn"
          title={tx('compareWith', { v: baseName(file.path) })}
          onClick={() => {
            if (!hasTextBuffer(file)) return toast(tx('currentFileIsNotText'));
            if (!hasTextBuffer(second)) return;
            onFlushActiveEditor();
            onCompare({ path: second.path, text: second.kind === 'text' ? second.content : second.draft });
          }}
        >
          <Icon name="compare" size={13} />
        </button>
        <button className="icon-btn" title={tx('editOnTheLeft')} onClick={() => onEditOnLeft(second.path)}>
          <Icon name="back" size={13} />
        </button>
        <button className="icon-btn" title={tx('close')} onClick={onClose}>
          <Icon name="x" size={13} />
        </button>
      </div>
      {!hasTextBuffer(second) ? (
        <div className="wp-empty">
          <div className="wp-empty-title">{tx('notATextFile')}</div>
        </div>
      ) : (
        <CodeEditor
          docKey={`2:${second.path}#${second.rev}`}
          value={second.kind === 'text' ? second.content : second.draft}
          filename={baseName(second.path)}
          readOnly
          wrap={wrap}
          onChange={() => {}}
          onSave={() => {}}
          menu={editorMenu(second.path)}
          onToggleWrap={onToggleWrap}
          onNav={second.kind === 'untitled' ? undefined : (t) => onCodeNav(t, second.path)}
          onAddSelection={
            standalone
              ? undefined
              : (sel) =>
                  onPushContextRef(second.path, {
                    kind: 'code',
                    fromLine: sel.fromLine,
                    toLine: sel.toLine,
                    content: sel.content,
                  })
          }
        />
      )}
    </div>
  );
}
