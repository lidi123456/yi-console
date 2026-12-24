import type { MouseEvent as ReactMouseEvent } from 'react';
import { resolveHostAgentCatalog } from '../../agentCatalog';
import { getCachedBrowserProfile, parseWebTab } from '../../browserProfiles';
import { hasTextBuffer, isDiffTab, isWorkspaceFileTab, stripDiffTabPrefix, type OpenFile } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import { fmtShortcut } from '../../keyboard';
import { isNoteTab, noteTabLabel, parseNoteTab } from '../../noteTabPath';
import { errorToast, hostStatus } from '../../store';
import { isSubagentTab } from '../../subagentTab';
import { sessionAgentId, sessionToolLabel, type SessionInfo, type TurnCheckpoint } from '../../types';
import { lsSet } from '../../util';
import { AI_PREFIX, isAiTab } from '../AiBrowser';
import { openAgentPicker } from '../AgentPicker';
import { isWebTab, webTabTitle } from '../Browser';
import type { EditorMenuCtx } from '../CodeEditor';
import { IS_MAC } from '../EditorCodeNav';
import { isCommitTab } from '../GitHistory';
import type { BranchesResult, WorktreeEntry } from '../GitOpsDialogs';
import type { MergeDialogPreset } from '../MergeBranchDialog';
import { openMenu, type MenuItem } from '../Overlay';
import { getReviewMeta, isReviewTab } from '../ReviewTab';
import { isSideTab, sideTabSession, startSideChat } from '../SideChatTab';
import { openWorktreeSpaceModal } from '../WorktreeSpaceModal';
import { gitMark } from '../fileIcons';
import type { QuickMode } from '../QuickOpen';
import {
  commitTabLabel,
  isHtml,
  isUntitled,
  norm,
  parentOf,
  type GitFile,
  type GitInfo,
  type TreeRow,
} from './utils';

const tx = getT('filePanel');
const aiT = getT('browserUse');
const tap = getT('agentPicker');

export function openTabsOverflowMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    hostId: string;
    tabs: string[];
    activeFilePath: string | undefined;
    noteTitles: Record<string, string>;
    sideTabInfo: (t: string) => SessionInfo | undefined;
    sideTabLabel: (t: string) => string;
    subagentTabInfo: (t: string) => { label: string; running: boolean; status: string };
    reviewTabLabel: (t: string) => string;
    nameOf: (t: string) => string;
    rel: (p: string) => string;
    onOpenFile: (path: string) => void;
  },
) {
  const r = e.currentTarget.getBoundingClientRect();
  openMenu(
    { clientX: r.right - 260, clientY: r.bottom + 4 },
    [...opts.tabs].reverse().map((t) => {
      const isRevSide = isSideTab(t) && !!(opts.sideTabInfo(t)?.review || getReviewMeta(sideTabSession(t)));
      const isDiffT = isDiffTab(t);
      const dp = isDiffT ? stripDiffTabPrefix(t) : t;
      const dirHint = opts.rel(parentOf(dp)) === '.' ? '' : opts.rel(parentOf(dp));
      const parsedNote = isNoteTab(t) ? parseNoteTab(t) : null;
      return {
        label: isSideTab(t)
          ? opts.sideTabLabel(t)
          : isSubagentTab(t)
            ? opts.subagentTabInfo(t).label
            : isReviewTab(t)
              ? opts.reviewTabLabel(t)
              : isNoteTab(t)
                ? opts.noteTitles[t] || noteTabLabel(t)
                : isWebTab(t)
                  ? webTabTitle(t)
                  : commitTabLabel(t) ?? opts.nameOf(t),
        icon: isSideTab(t)
          ? isRevSide
            ? 'review'
            : 'sideChat'
          : isSubagentTab(t)
            ? 'chat'
            : isReviewTab(t)
              ? 'review'
              : isNoteTab(t)
                ? parsedNote?.path.toLowerCase().endsWith('.ipynb')
                  ? 'code'
                  : /\.html?$/i.test(parsedNote?.path ?? '')
                    ? 'globe'
                    : 'note'
                : isWebTab(t)
                  ? 'globe'
                  : isCommitTab(t) || isDiffT
                    ? 'diff'
                    : 'file',
        hint:
          isSideTab(t) || isSubagentTab(t) || isReviewTab(t) || isCommitTab(t) || isUntitled(t)
            ? undefined
            : isNoteTab(t)
              ? parsedNote?.path
              : isWebTab(t)
                ? !isAiTab(t) && parseWebTab(t).profileId
                  ? getCachedBrowserProfile(opts.hostId, parseWebTab(t).profileId)?.name ?? parseWebTab(t).profileId
                  : undefined
                : isDiffT
                  ? dirHint
                    ? `${tx('diffTabBadge')} · ${dirHint}`
                    : tx('diffTabBadge')
                  : dirHint || undefined,
        active: t === opts.activeFilePath,
        run: () => opts.onOpenFile(t),
      };
    }),
  );
}

export function openPanelPlusMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    hostId: string;
    canSideChat: boolean;
    sessInfo: SessionInfo | undefined;
    hasFile: boolean;
    onOpenWeb: () => void;
    onNewUntitled: () => void;
  },
) {
  const triggerBtn = e.currentTarget;
  const r = triggerBtn.getBoundingClientRect();
  const hello = hostStatus(opts.hostId).hello;
  const acpAgents = hello?.acpAgents;
  const currentAgent = opts.sessInfo ? sessionAgentId(opts.sessInfo) : null;
  const otherAgents =
    opts.canSideChat && opts.sessInfo
      ? resolveHostAgentCatalog(hello).filter(
          (a) => a.category === 'ai' && a.enabled && a.available && a.capabilities.structured && a.id !== currentAgent,
        )
      : [];
  const otherAgentMenuItems: MenuItem[] =
    otherAgents.length === 1
      ? [
          {
            label: tx('sideChatNewWithTool', { tool: otherAgents[0].displayName }),
            tool: otherAgents[0].custom ? 'acp' : otherAgents[0].id,
            toolLabel: otherAgents[0].displayName,
            toolColor: otherAgents[0].color,
            run: () => void startSideChat({ hostId: opts.hostId, parent: opts.sessInfo!, agent: otherAgents[0].id }).catch(errorToast),
          },
        ]
      : otherAgents.length >= 2
        ? [
            {
              label: tap('otherAgentsSideChat'),
              icon: 'sideChatPlus',
              hint: String(otherAgents.length),
              run: () => {
                const validTrigger = triggerBtn.isConnected && triggerBtn !== document.body ? triggerBtn : null;
                openAgentPicker({
                  items: otherAgents,
                  align: 'right',
                  ...(validTrigger
                    ? { anchorEl: validTrigger }
                    : { point: { clientX: r.right, clientY: r.bottom + 4 } }),
                  returnFocusEl: validTrigger,
                  onSelect: (id) => void startSideChat({ hostId: opts.hostId, parent: opts.sessInfo!, agent: id }).catch(errorToast),
                });
              },
            },
          ]
        : [];
  const items: (MenuItem | '-')[] = [
    ...(opts.canSideChat && opts.sessInfo
      ? [
          {
            label: tx('sideChatNew'),
            icon: 'sideChat',
            hint: sessionToolLabel(opts.sessInfo, acpAgents, hello?.agents),
            run: () => void startSideChat({ hostId: opts.hostId, parent: opts.sessInfo! }).catch(errorToast),
          },
          ...otherAgentMenuItems,
          '-' as const,
        ]
      : []),
    { label: tx('openWebPageNewBrowser'), icon: 'globe', run: opts.onOpenWeb },
    ...(!opts.hasFile ? [{ label: tx('newUntitledFile'), icon: 'file', run: opts.onNewUntitled }] : []),
  ];
  openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, items);
}

export function openTreeRowMenu(
  ev: ReactMouseEvent,
  r: TreeRow,
  opts: {
    file: OpenFile | null;
    view: 'all' | 'changes' | 'search';
    standalone: boolean;
    wide: () => boolean;
    gitOf: (path: string) => GitFile | undefined;
    diffGitOf: (path: string) => GitFile | undefined;
    hasChange: (path: string) => boolean;
    uncommittedInDir: (dirPath: string) => GitFile[];
    rel: (p: string) => string;
    nameOf: (t: string) => string;
    nativeItems: (path: string) => MenuItem[];
    onToggle: (path: string) => void;
    onOpenFile: (path: string, diff?: boolean) => void;
    onFindInFolder: (relPath: string) => void;
    onOpenWebFile: (path: string) => void;
    onOpenSecond: (path: string) => void;
    onCompareWith: (path: string) => void;
    onAddToChat: (path: string, isDir: boolean) => void;
    onCopyRef: (path: string, isDir: boolean) => void;
    onDownload: (path: string) => void;
    onCopy: (text: string) => void;
    onCreate: (dir: string, kind: 'file' | 'dir') => void;
    onDiscardFile: (g: GitFile) => void;
    onDiscardFolder: (dirPath: string, name: string) => void;
    onRename: (path: string) => void;
    onRemove: (path: string, isDir: boolean) => void;
  },
) {
  if (r.loading) return;
  const dir = r.isDir ? r.path : parentOf(r.path);
  const activeDisk = opts.file && isWorkspaceFileTab(opts.file) && opts.file.kind !== 'untitled' ? stripDiffTabPrefix(opts.file.path) : null;
  const canSide = !r.isDir && isWorkspaceFileTab(opts.file) && (!activeDisk || norm(activeDisk) !== norm(r.path)) && opts.wide();
  const rowGit = !r.isDir ? opts.gitOf(r.path) : undefined;
  const rowDiffGit = !r.isDir ? opts.diffGitOf(r.path) : undefined;
  const rowIsDel = !!rowDiffGit && gitMark(rowDiffGit.status)[0] === 'D';
  const dirGitFiles = r.isDir ? opts.uncommittedInDir(r.path) : [];
  openMenu(ev, [
    ...(r.isDir
      ? [{ label: r.expanded ? tx('collapse') : tx('expand'), icon: 'folder', run: () => opts.onToggle(r.path) }]
      : opts.view === 'changes'
        ? [
            { label: tx('openChangesAction'), icon: 'diff', run: () => opts.onOpenFile(r.path, true) },
            ...(!rowIsDel ? [{ label: tx('openFileAction'), icon: 'file', run: () => opts.onOpenFile(r.path, false) }] : []),
          ]
        : [
            { label: tx('open'), icon: 'file', run: () => opts.onOpenFile(r.path) },
            ...(opts.hasChange(r.path) ? [{ label: tx('openChangesAction'), icon: 'diff', run: () => opts.onOpenFile(r.path, true) }] : []),
          ]),
    ...(r.isDir && !r.loading
      ? [{ label: tx('findInFolder'), icon: 'search', run: () => opts.onFindInFolder(opts.rel(r.path)) }]
      : []),
    ...(!r.isDir && isHtml(r.path) ? [{ label: tx('openInBrowserTab'), icon: 'globe', run: () => opts.onOpenWebFile(r.path) }] : []),
    ...(canSide
      ? [
          { label: tx('openToTheSide'), icon: 'columns', run: () => opts.onOpenSecond(r.path) },
          { label: tx('compareWith', { v: opts.nameOf(opts.file!.path) }), icon: 'compare', run: () => opts.onCompareWith(r.path) },
        ]
      : []),
    ...(opts.standalone ? [] : [{ label: tx('addToChat'), icon: 'chat', run: () => opts.onAddToChat(r.path, r.isDir) }]),
    { label: tx('copy'), icon: 'copy', hint: `${navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+'}C`, run: () => opts.onCopyRef(r.path, r.isDir) },
    '-',
    ...(r.isDir ? [] : [{ label: tx('download'), icon: 'download', run: () => opts.onDownload(r.path) }]),
    ...opts.nativeItems(r.path),
    { label: tx('copyPath'), icon: 'copy', run: () => opts.onCopy(r.path) },
    { label: tx('copyRelativePath'), run: () => opts.onCopy(opts.rel(r.path)) },
    '-',
    { label: tx('newFile'), icon: 'plus', run: () => opts.onCreate(dir, 'file') },
    { label: tx('newFolder'), icon: 'folder', run: () => opts.onCreate(dir, 'dir') },
    ...(rowGit
      ? ['-' as const, { label: tx('discardFileChanges'), icon: 'rotate-l', danger: true, run: () => opts.onDiscardFile(rowGit) }]
      : dirGitFiles.length > 0
        ? ['-' as const, { label: tx('discardFolderChangesCount', { n: dirGitFiles.length }), icon: 'rotate-l', danger: true, run: () => opts.onDiscardFolder(r.path, r.name) }]
        : []),
    '-',
    { label: tx('rename'), icon: 'edit', run: () => opts.onRename(r.path) },
    { label: tx('delete2'), icon: 'trash', danger: true, run: () => opts.onRemove(r.path, r.isDir) },
  ]);
}

export function buildEditorContextMenu(
  path: string,
  commitHash: string | undefined,
  opts: {
    standalone: boolean;
    wrap: boolean;
    nameOf: (t: string) => string;
    rel: (p: string) => string;
    onOpenQuick: (m: QuickMode) => void;
    onPushContextRef: (
      targetPath: string,
      snip: { kind: 'diff' | 'code'; fromLine: number; toLine: number; added?: number; deleted?: number; content: string },
      commitHash?: string,
    ) => void;
    onAddToChat: (path: string, isDir: boolean) => void;
    onCopy: (text: string) => void;
    onToggleWrap: () => void;
  },
) {
  return (c: EditorMenuCtx): (MenuItem | '-')[] => {
    const mod = IS_MAC ? '⌘' : 'Ctrl+';
    const onDisk = !isUntitled(path) && !commitHash;
    const displayPath = commitHash ? path : isUntitled(path) ? opts.nameOf(path) : opts.rel(path);
    const lines = c.fromLine === c.toLine ? `${c.fromLine}` : `${c.fromLine}-${c.toLine}`;
    const navItems: (MenuItem | '-')[] = !isUntitled(path)
      ? [
          { label: tx('goToDefinition'), icon: 'locate', hint: 'F12', disabled: !c.canNav, run: () => c.gotoDefinition?.() },
          { label: tx('findAllReferences'), icon: 'search', hint: 'Shift+F12', disabled: !c.canFindRefs, run: () => c.findReferences?.() },
          '-',
        ]
      : [];
    return [
      ...navItems,
      { label: tx('cut'), icon: 'cut', hint: `${mod}X`, disabled: !c.selection || c.readOnly, run: c.cut },
      { label: tx('copy'), icon: 'copy', hint: `${mod}C`, disabled: !c.selection, run: c.copy },
      { label: tx('paste'), icon: 'paste', hint: `${mod}V`, disabled: c.readOnly, run: c.paste },
      { label: tx('selectAll'), hint: `${mod}A`, run: c.selectAll },
      '-',
      { label: tx('find'), icon: 'search', hint: `${mod}F`, run: c.find },
      { label: tx('goToLine'), hint: `${mod}G`, run: () => opts.onOpenQuick(':') },
      '-',
      ...(!opts.standalone && (c.selection || onDisk)
        ? [
            c.selection
              ? {
                  label: tx('addSelectionToChat'),
                  icon: 'chat',
                  hint: `${mod}L`,
                  run: () =>
                    c.addSelection
                      ? c.addSelection()
                      : opts.onPushContextRef(
                          path,
                          { kind: 'code', fromLine: c.fromLine, toLine: c.toLine, content: c.selectedLines || c.selection },
                          commitHash,
                        ),
                }
              : { label: tx('addToChat'), icon: 'chat', run: () => opts.onAddToChat(path, false) },
            ...(c.commentSelection ? [{ label: tx('commentSelection'), icon: 'comment', run: c.commentSelection }] : []),
          ]
        : []),
      ...(c.commentHunk || c.addHunkToChat || c.copyHunk
        ? [
            '-' as const,
            ...(c.commentHunk ? [{ label: tx('commentDiffHunk'), icon: 'comment', run: c.commentHunk }] : []),
            ...(c.addHunkToChat ? [{ label: tx('addDiffHunkToChat'), icon: 'chat', run: c.addHunkToChat }] : []),
            ...(c.copyHunk ? [{ label: tx('copyDiffHunk'), icon: 'copy', run: c.copyHunk }] : []),
          ]
        : []),
      ...(!isUntitled(path) && !c.oldSide ? [{ label: tx('copyPathWithLine'), icon: 'copy', run: () => opts.onCopy(`${displayPath}:${lines}`) }] : []),
      '-',
      { label: opts.wrap ? tx('disableWordWrap') : tx('enableWordWrap'), icon: 'wrap', hint: fmtShortcut('Z', { alt: true, mac: IS_MAC }), run: opts.onToggleWrap },
      { label: tx('foldAll'), icon: 'fold-all', hint: fmtShortcut('[', { mod: true, alt: true, mac: IS_MAC }), run: c.foldAll },
      { label: tx('unfoldAll'), icon: 'unfold-all', hint: fmtShortcut(']', { mod: true, alt: true, mac: IS_MAC }), run: c.unfoldAll },
    ];
  };
}

export function openActiveFileMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    file: OpenFile | null;
    dirty: boolean;
    wrap: boolean;
    hidden: boolean;
    root: string | null;
    cwd: string;
    standalone: boolean;
    hasChange: (path: string) => boolean;
    rel: (p: string) => string;
    nativeItems: (path: string) => MenuItem[];
    onOpenQuick: (m: QuickMode) => void;
    onOpenFile: (path: string, diff?: boolean) => void;
    onSave: () => void;
    onDownload: (path: string) => void;
    onCopy: (text: string, ok?: string) => void;
    onAddToChat: (path: string, isDir: boolean) => void;
    onCopyRef: (path: string, isDir: boolean) => void;
    onToggleWrap: () => void;
    onConfirmDiscardAndReload: () => void;
    onReload: () => void;
    onRename: (path: string) => void;
    onToggleHidden: () => void;
  },
) {
  const r = e.currentTarget.getBoundingClientRect();
  const file = opts.file;
  const diskP = file ? stripDiffTabPrefix(file.path) : '';
  const items: (MenuItem | '-')[] =
    file?.kind === 'untitled'
      ? [
          { label: tx('goToSymbol'), icon: 'search', hint: fmtShortcut('O', { mod: true, shift: true, mac: IS_MAC }), run: () => opts.onOpenQuick('@') },
          { label: tx('goToLine'), hint: fmtShortcut('G', { mod: true, mac: IS_MAC }), run: () => opts.onOpenQuick(':') },
          '-',
          { label: tx('saveAs'), icon: 'save', run: opts.onSave },
          { label: tx('copyFileContents'), icon: 'copy', run: () => opts.onCopy(file.draft, tx('fileContentsCopied')) },
          '-',
          { label: opts.wrap ? tx('disableWordWrap') : tx('enableWordWrap'), icon: 'wrap', hint: fmtShortcut('Z', { alt: true, mac: IS_MAC }), run: opts.onToggleWrap },
        ]
      : file
        ? [
            ...(isDiffTab(file.path) && file.kind !== 'deleted'
              ? [{ label: tx('openFileAction'), icon: 'file', run: () => opts.onOpenFile(diskP, false) }, '-' as const]
              : !isDiffTab(file.path) && opts.hasChange(diskP) && file.kind !== 'deleted'
                ? [{ label: tx('openChangesAction'), icon: 'diff', run: () => opts.onOpenFile(diskP, true) }, '-' as const]
                : []),
            { label: tx('goToSymbol'), icon: 'search', hint: fmtShortcut('O', { mod: true, shift: true, mac: IS_MAC }), run: () => opts.onOpenQuick('@') },
            { label: tx('goToLine'), hint: fmtShortcut('G', { mod: true, mac: IS_MAC }), run: () => opts.onOpenQuick(':') },
            '-',
            { label: tx('download'), icon: 'download', disabled: file.kind === 'deleted', run: () => opts.onDownload(diskP) },
            ...opts.nativeItems(diskP),
            { label: tx('copyPath'), icon: 'copy', run: () => opts.onCopy(diskP) },
            { label: tx('copyRelativePath'), run: () => opts.onCopy(opts.rel(diskP)) },
            {
              label: tx('copyFileContents'),
              icon: 'copy',
              disabled: !hasTextBuffer(file),
              run: () => opts.onCopy(hasTextBuffer(file) ? file.draft : '', tx('fileContentsCopied')),
            },
            ...(opts.standalone
              ? []
              : [
                  { label: tx('addToChat'), icon: 'chat', run: () => opts.onAddToChat(diskP, false) },
                  { label: tx('copyPasteInInputTo'), run: () => opts.onCopyRef(diskP, false) },
                ]),
            '-',
            { label: opts.wrap ? tx('disableWordWrap') : tx('enableWordWrap'), icon: 'wrap', hint: fmtShortcut('Z', { alt: true, mac: IS_MAC }), run: opts.onToggleWrap },
            opts.dirty
              ? { label: tx('discardAndReload'), icon: 'refresh', danger: true, run: opts.onConfirmDiscardAndReload }
              : { label: tx('reload'), icon: 'refresh', run: opts.onReload },
            '-',
            { label: tx('rename'), icon: 'edit', disabled: file.kind === 'deleted', run: () => opts.onRename(diskP) },
          ]
        : [
            { label: tx('copyDirectoryPath'), icon: 'copy', run: () => opts.onCopy(opts.root ?? opts.cwd) },
            { label: opts.hidden ? tx('hideHiddenFiles') : tx('showHiddenFiles'), icon: 'eye', run: opts.onToggleHidden },
          ];
  openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, items);
}

export function openConflictResolveMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: { onReload: () => void; onOverwriteSave: () => void },
) {
  const r = e.currentTarget.getBoundingClientRect();
  openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
    { label: tx('loadFromDiskDiscardEdits'), icon: 'refresh', run: opts.onReload },
    { label: tx('overwriteDiskWithCurrentContents'), icon: 'save', danger: true, run: opts.onOverwriteSave },
  ]);
}

export function openNewItemMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    root: string | null;
    aiBrowserOk: boolean;
    sessionId: string;
    onCreate: (dir: string, kind: 'file' | 'dir') => void;
    onOpenWeb: () => void;
    onOpenAiBrowser: (path: string) => void;
  },
) {
  const r = e.currentTarget.getBoundingClientRect();
  openMenu({ clientX: r.right - 160, clientY: r.bottom + 4 }, [
    { label: tx('newFile'), icon: 'file', run: () => opts.root && opts.onCreate(opts.root, 'file') },
    { label: tx('newFolder'), icon: 'folder', run: () => opts.root && opts.onCreate(opts.root, 'dir') },
    '-',
    { label: tx('openWebPage'), icon: 'globe', run: opts.onOpenWeb },
    ...(opts.aiBrowserOk ? [{ label: aiT('openAiBrowser'), icon: 'bot', run: () => opts.onOpenAiBrowser(AI_PREFIX + opts.sessionId) }] : []),
  ]);
}

export async function openBaseBranchPickerMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    loadBranches: () => Promise<BranchesResult | null>;
    branchesInfo: BranchesResult | null;
    branchBase: string;
    branchDiffBase: string | null | undefined;
    onSelectBase: (nextBase: string) => void;
  },
) {
  const r = e.currentTarget.getBoundingClientRect();
  const info = (await opts.loadBranches()) ?? opts.branchesInfo;
  const activeBase = opts.branchBase || opts.branchDiffBase || info?.defaultBranch || '';
  const names = [...new Set([...(info?.defaultBranch ? [info.defaultBranch] : []), ...(info?.branches ?? []).map((b) => b.name)])];
  openMenu(
    { clientX: r.left, clientY: r.bottom + 4 },
    names.map((name) => ({
      label: name,
      icon: 'git-branch',
      active: name === activeBase,
      hint: name === info?.defaultBranch ? tx('defaultBranchTag') : undefined,
      run: () => opts.onSelectBase(name === info?.defaultBranch ? '' : name),
    })),
  );
}

export function openTurnCheckpointMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    turnCheckpoints: TurnCheckpoint[];
    activeTurn: number | undefined;
    onSelectTurn: (turn: number) => void;
  },
) {
  const r = e.currentTarget.getBoundingClientRect();
  openMenu(
    { clientX: r.left, clientY: r.bottom + 4 },
    [...opts.turnCheckpoints].reverse().map((c) => ({
      label: tx('diffScopeTurnN', { n: c.turn }),
      icon: 'history',
      active: opts.activeTurn === c.turn,
      hint: `+${c.added} −${c.deleted}`,
      run: () => opts.onSelectTurn(c.turn),
    })),
  );
}

export function openGitDockActionsMenu(
  e: ReactMouseEvent<HTMLElement>,
  opts: {
    hostId: string;
    cwd: string;
    git: GitInfo;
    curWt: WorktreeEntry | undefined;
    commitFileCount: number;
    aheadCount: number;
    behindCount: number;
    busyDock: boolean;
    preferCommitPush: boolean;
    canOpenMerge: boolean;
    mergeTargetForDock: string;
    onSetPreferCommitPush: (v: boolean) => void;
    onOpenCommit: (push: boolean) => void;
    onPush: (forceWithLease: boolean) => void;
    onPull: () => void;
    onFetch: () => void;
    onOpenMergeDialog: (preset: MergeDialogPreset) => void;
  },
) {
  const r = e.currentTarget.closest('.wp-dock-split')?.getBoundingClientRect() ?? e.currentTarget.getBoundingClientRect();
  const items: (MenuItem | '-')[] = [
    {
      label: tx('commitAndPushItem'),
      icon: 'upload',
      active: opts.preferCommitPush,
      disabled: opts.commitFileCount === 0 || opts.busyDock,
      run: () => {
        opts.onSetPreferCommitPush(true);
        lsSet('wp-prefer-commit-push', true);
        opts.onOpenCommit(true);
      },
    },
    {
      label: tx('commitOnlyItem', { n: opts.commitFileCount }),
      icon: 'git-commit',
      active: !opts.preferCommitPush,
      disabled: opts.commitFileCount === 0 || opts.busyDock,
      run: () => {
        opts.onSetPreferCommitPush(false);
        lsSet('wp-prefer-commit-push', false);
        opts.onOpenCommit(false);
      },
    },
    '-',
    {
      label: tx('pushBranch'),
      icon: 'upload',
      hint: opts.aheadCount > 0 ? `↑${opts.aheadCount}` : undefined,
      disabled: opts.busyDock,
      run: () => opts.onPush(false),
    },
    ...(opts.aheadCount > 0 && opts.behindCount > 0
      ? [
          {
            label: tx('forcePushLeaseAction'),
            icon: 'upload',
            danger: true,
            disabled: opts.busyDock,
            run: () => opts.onPush(true),
          },
        ]
      : []),
    {
      label: tx('pullSyncAction'),
      icon: 'download',
      hint: opts.behindCount > 0 ? `↓${opts.behindCount}` : undefined,
      disabled: opts.busyDock,
      run: opts.onPull,
    },
    {
      label: tx('fetchRemotesAction'),
      icon: 'refresh',
      disabled: opts.busyDock,
      run: opts.onFetch,
    },
    ...(opts.canOpenMerge
      ? [
          '-' as const,
          {
            label: tx('mergeBranchMenuItem'),
            icon: 'git-merge',
            hint: opts.mergeTargetForDock ? `→ ${opts.mergeTargetForDock}` : undefined,
            disabled: opts.busyDock,
            run: () =>
              opts.onOpenMergeDialog({
                anchorBranch: opts.git.branch,
                anchorCwd: opts.cwd,
                anchorWorktree: opts.curWt ?? null,
                direction: 'into-target',
              }),
          },
        ]
      : []),
    '-',
    {
      label: tx('worktreeSpaceMenuBtn'),
      icon: 'git-worktree',
      run: () => openWorktreeSpaceModal(opts.hostId),
    },
  ];
  openMenu({ clientX: r.left, clientY: Math.max(8, r.top - 268) }, items);
}
