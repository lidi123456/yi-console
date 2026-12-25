import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { applyEventsToStream, createSessionStream } from '../src/sessionStream.ts';
import {
  buildDefaultSquashMessage,
  pickDefaultMergeTarget,
  resolveTargetOnDirectionSwap,
} from '../src/mergeDialogModel.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcDir = path.resolve(__dirname, '../src');

describe('workbench regression guards', () => {
  test('multiple chronological rewound markers in one replay never resurrect earlier rewound turns', () => {
    const d = createSessionStream();
    d.loaded = true;
    let rewindCalls = 0;

    const res = applyEventsToStream(
      d,
      [
        { kind: 'user_message', seq: 1, ts: 1000, text: 'turn 1' },
        { kind: 'assistant_text', seq: 2, ts: 2000, id: 'a1', text: 'ans 1' },
        { kind: 'user_message', seq: 3, ts: 3000, text: 'turn 2 (to be rewound first)' },
        { kind: 'assistant_text', seq: 4, ts: 4000, id: 'a2', text: 'ans 2' },
        { kind: 'rewound', seq: 5, ts: 5000, toSeq: 3, turn: 2, filesRestored: false },
        { kind: 'user_message', seq: 6, ts: 6000, text: 'turn 2b (to be rewound second)' },
        { kind: 'assistant_text', seq: 7, ts: 7000, id: 'a2b', text: 'ans 2b' },
        { kind: 'rewound', seq: 8, ts: 8000, toSeq: 6, turn: 2, filesRestored: true },
        { kind: 'user_message', seq: 9, ts: 9000, text: 'turn 2c final' },
      ],
      {
        authoritative: true,
        sinceSeq: 0,
        reset: true,
        onRewind: () => {
          rewindCalls++;
        },
      },
    );

    assert.equal(res.changed, true);
    assert.equal(rewindCalls, 1);
    const seqs = d.events.map((e) => e.seq);
    assert.deepEqual(seqs, [1, 2, 5, 8, 9]);
    assert.equal(d.contiguousSeq, 9);
    assert.deepEqual(
      d.userMessages.map((u) => u.seq),
      [1, 9],
    );
  });

  test('rewound event must not advance contiguousSeq across an earlier genuine seq gap', () => {
    const d = createSessionStream();
    d.loaded = true;
    applyEventsToStream(d, [{ kind: 'user_message', seq: 1, ts: 1000, text: 'turn 1' }], {
      authoritative: true,
      sinceSeq: 0,
      reset: true,
    });
    assert.equal(d.contiguousSeq, 1);

    // Events 2..4 were missed (gap before toSeq=5). Receiving rewound(toSeq=5, seq=7) must NOT mask gap at seq 2..4!
    const res = applyEventsToStream(d, [
      { kind: 'rewound', seq: 7, ts: 7000, toSeq: 5, turn: 3, filesRestored: false },
    ]);
    assert.equal(d.contiguousSeq, 1);
    assert.equal(res.gapDetected, true);
  });

  test('Windows NativeWeb OVERLAY_SEL includes Design Mode card and annotation tray', () => {
    const src = fs.readFileSync(path.join(srcDir, 'components/NativeWeb.tsx'), 'utf8');
    const m = /const OVERLAY_SEL\s*=\s*([\s\S]*?);/.exec(src);
    assert.ok(m, 'OVERLAY_SEL must be defined in NativeWeb.tsx');
    assert.match(m[1], /\.dm-card\b/);
    assert.match(m[1], /\.dm-tray\b/);
  });

  test('workbench.css uses only valid design tokens (no --muted or --hover) and isolates .wb positioning', () => {
    const css = fs.readFileSync(path.join(srcDir, 'styles/workbench.css'), 'utf8');
    assert.equal(/var\(--muted\b/.test(css), false, 'workbench.css must not use undefined var(--muted)');
    assert.equal(/var\(--hover\b/.test(css), false, 'workbench.css must not use undefined var(--hover)');
    assert.match(css, /\.wb\s*\{[\s\S]*?position:\s*relative;/);
  });

  test('Cmd+F and QuestionCard use real .wp-side-pane selector (never nonexistent .wp-side-chat) and ignore hidden keep-alive panes', () => {
    const chatSrc = fs.readFileSync(path.join(srcDir, 'components/ChatView.tsx'), 'utf8');
    const qSrc = fs.readFileSync(path.join(srcDir, 'components/QuestionCard.tsx'), 'utf8');
    const focusSrc = fs.readFileSync(path.join(srcDir, 'paneFocus.ts'), 'utf8');
    assert.equal(chatSrc.includes('.wp-side-chat'), false, 'ChatView.tsx must not reference nonexistent .wp-side-chat');
    assert.equal(qSrc.includes('.wp-side-chat'), false, 'QuestionCard.tsx must not reference nonexistent .wp-side-chat');
    assert.match(focusSrc, /\.wp-side-pane/);
    assert.match(chatSrc, /offsetParent\s*===\s*null/);
    assert.match(chatSrc, /contentRev=/);
  });

  test('CombinedDiffView diffFingerprint is deterministic without lazy diffText and FilePanel guards headers with !combinedDiffOpen', () => {
    const cdSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/CombinedDiffView.tsx'), 'utf8');
    const fpSrc = fs.readFileSync(path.join(srcDir, 'components/FilePanel.tsx'), 'utf8');
    assert.match(cdSrc, /export function diffFingerprint\(entry:\s*CombinedDiffEntry\):\s*string/);
    assert.match(fpSrc, /!combinedDiffOpen\s*&&\s*file\?\.kind\s*===\s*'commit'/);
    assert.match(fpSrc, /!combinedDiffOpen\s*&&\s*isWorkspaceFileTab\(file\)/);
  });

  test('LightboxAnnotator fails fast without tainted CORS fallback, hides in non-chat sessions, and renumbers pins contiguously', () => {
    const annSrc = fs.readFileSync(path.join(srcDir, 'components/LightboxAnnotator.tsx'), 'utf8');
    const lbSrc = fs.readFileSync(path.join(srcDir, 'components/Lightbox.tsx'), 'utf8');
    assert.equal(annSrc.includes('tryLoad(false)'), false, 'must not fall back to tainted non-CORS image load');
    assert.match(annSrc, /export function renumberPins/);
    assert.match(lbSrc, /resolveLightboxComposerTarget/);
    assert.match(lbSrc, /\{canAnnotate && \(/);
  });

  test('rewinding to seq 1 clears hasMore so empty timeline does not show stale load-earlier button', () => {
    const d = createSessionStream();
    d.loaded = true;
    d.hasMore = true;
    applyEventsToStream(
      d,
      [
        { kind: 'user_message', seq: 1, ts: 1000, text: 'first' },
        { kind: 'rewound', seq: 2, ts: 2000, toSeq: 1, turn: 1, filesRestored: false },
      ],
      { authoritative: true, sinceSeq: 0, reset: true },
    );
    assert.equal(d.hasMore, false);
  });

  test('workbench UX polish structural invariants hold', () => {
    const qSrc = fs.readFileSync(path.join(srcDir, 'components/QuestionCard.tsx'), 'utf8');
    const cmCss = fs.readFileSync(path.join(srcDir, 'styles/chat-modern.css'), 'utf8');
    const crCss = fs.readFileSync(path.join(srcDir, 'styles/chat-refresh.css'), 'utf8');
    const cdSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/CombinedDiffView.tsx'), 'utf8');
    const buSrc = fs.readFileSync(path.join(srcDir, 'components/BrowserUsePanel.tsx'), 'utf8');
    const sbSrc = fs.readFileSync(path.join(srcDir, 'components/Sidebar.tsx'), 'utf8');
    const svSrc = fs.readFileSync(path.join(srcDir, 'components/SessionView.tsx'), 'utf8');
    const zhFp = JSON.parse(fs.readFileSync(path.join(srcDir, 'locales/zh/filePanel.json'), 'utf8'));

    // QuestionCard radio mark must never collide with global .dot status class
    assert.equal(qSrc.includes("? 'box' : 'dot'"), false);
    assert.match(qSrc, /is-radio/);
    assert.match(cmCss, /\.q-mark\s*\{[\s\S]*?background:\s*transparent;/);

    // Queue tray must have positive bottom gap (never -8px overlapping composer focus ring)
    assert.equal(/composer-sheets[\s\S]{0,120}-8px/.test(crCss), false);

    // Shared terminal stays anchored to Worktree cwd; opening the right panel never auto-hides the left sidebar and falls back to overlay mode on narrow desktop splits
    const fpLayoutSrc = fs.readFileSync(path.join(srcDir, 'filePanelLayout.ts'), 'utf8');
    assert.match(svSrc, /key=\{`term-\$\{hostId\}-\$\{normDirPath\(info\.cwd\)\}`\}/);
    assert.equal(svSrc.includes('guardChatWidthForRightPane'), false);
    assert.equal(svSrc.includes('sidebarHidden'), false);
    assert.match(fpLayoutSrc, /export const NARROW_SPLIT_OVERLAY_PX = 720;/);
    assert.match(svSrc, /const shouldOpenPanelOverlay = \(\) =>/);
    assert.match(svSrc, /narrowOverlay:\s*shouldOpenPanelOverlay\(\)/);
    assert.match(svSrc, /minChat = Math\.min\(window\.innerWidth <= 1100 \? 380 : 420, Math\.floor\(splitW \/ 2\)\);/);
    assert.equal(svSrc.includes('CompareSessionPane'), false);

    // Combined Diff is localized in zh (not raw English) and renders PaneDiff + human-inline-review
    assert.notEqual(zhFp.combinedDiffTitle, 'Combined Diff');
    assert.ok(zhFp.combinedDiffTitle.trim().length > 0);
    assert.match(cdSrc, /<PaneDiff\b/);
    assert.match(cdSrc, /human-inline-review/);

    // Enabled AI browser globe button opens live panel directly
    assert.match(buSrc, /openFileInPanel\(hostId,\s*info\.id,\s*`\$\{AI_PREFIX\}\$\{info\.id\}`\)/);

    // Sidebar grouped sessions hide duplicate worktree subtitle and use terminal icon pill
    assert.match(sbSrc, /hideWorktreeSub/);
    assert.match(sbSrc, /wt-term-pill/);
    assert.match(sbSrc, /openWorktreeSpaceModal/);

    // Post-review polish invariants
    const fpSrc = fs.readFileSync(path.join(srcDir, 'components/FilePanel.tsx'), 'utf8');
    const tbSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/TabBar.tsx'), 'utf8');
    const wbCss = fs.readFileSync(path.join(srcDir, 'styles/workbench.css'), 'utf8');
    // 1. CombinedDiffView parses real hunk ranges (not raw patch line counts), filters commit reviews, merges k1/k2, and caches ref callbacks
    assert.match(cdSrc, /export function diffNewLineRange/);
    assert.equal(cdSrc.includes("rawDiff.split('\\n').length"), false);
    assert.match(cdSrc, /r\.reviewSource \|\| r\.commit/);
    assert.match(cdSrc, /refCallbacksRef/);
    // 2. TabBar clears active tab highlight while combinedDiffOpen and FilePanel resets combinedDiffOpen before setTree(true) in OPEN_CHANGES
    assert.match(tbSrc, /const cur = !combinedDiffOpen && t === file\.path;/);
    assert.match(fpSrc, /forChanges\.current = true;\s*\n\s*setCombinedDiffOpen\(false\);/);
    // 3. FilePanel delegates Worktree Space Manager to global WorktreeSpaceModalHost (no duplicate local wtSpaceOpen modal)
    assert.equal(fpSrc.includes('wtSpaceOpen'), false);
    // 4. Queue action primary button uses brand cobalt accent matching the normal send button
    assert.match(wbCss, /\.send-split \.queue-action-btn\s*\{[\s\S]*?background:\s*var\(--brand-accent\);/);
    // 5. Touch long-press on enabled BrowserUsePanel globe button opens status/disable menu
    assert.match(buSrc, /onPointerDown/);
    assert.match(buSrc, /openEnabledMenu/);
  });

  test('CombinedDiffView prevents flex squishing, uses windowed memoized cards, and PrStatusBadge omits Create PR button', () => {
    const cdSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/CombinedDiffView.tsx'), 'utf8');
    const dvSrc = fs.readFileSync(path.join(srcDir, 'components/DiffView.tsx'), 'utf8');
    const prSrc = fs.readFileSync(path.join(srcDir, 'components/PrDialogs.tsx'), 'utf8');
    const wbCss = fs.readFileSync(path.join(srcDir, 'styles/workbench.css'), 'utf8');

    // .cdiff-file must never shrink inside flex-column .cdiff-list and must use overflow: clip (not hidden) for sticky headers
    assert.match(wbCss, /\.cdiff-file\s*\{[\s\S]*?flex:\s*0 0 auto;[\s\S]*?overflow:\s*clip;/);
    assert.match(wbCss, /\.cdiff-file-body\s*\{[\s\S]*?overflow-x:\s*auto;/);

    // CombinedDiffView subscribes only to composer refs (zero re-renders on draft typing), memoizes per-file cards,
    // unmounts far-offscreen bodies with height placeholders, soft-refreshes stale diffs without wiping cache,
    // and caps initial rendered lines via PaneDiff maxLines / onShowMore.
    const fpSrc = fs.readFileSync(path.join(srcDir, 'components/FilePanel.tsx'), 'utf8');
    assert.match(cdSrc, /getComposerSnapshot\(sKey\)\.refs/);
    assert.match(fpSrc, /getComposerSnapshot\(sessionKey\)\.refs/);
    assert.equal(fpSrc.includes('composerSnap'), false, 'FilePanel should subscribe only to composer refs');
    assert.match(cdSrc, /const CombinedDiffFileCard = memo\(/);
    assert.match(cdSrc, /cdiff-offscreen/);
    assert.match(cdSrc, /staleRelsRef/);
    assert.match(cdSrc, /unmountedRef/);
    assert.match(cdSrc, /if\s*\(epochRef\.current === myEpoch\)\s*\{\s*chunk\.forEach\(\(r\) => inFlightRef\.current\.delete\(r\)\);/);
    assert.match(cdSrc, /if\s*\(listRef\.current\)\s*listRef\.current\.scrollTop = 0;/);
    assert.match(cdSrc, /if\s*\(staleRelsRef\.current\.has\(e\.rel\)\)\s*return true;/);
    assert.match(cdSrc, /rawDiff == null \|\| staleRelsRef\.current\.has\(entry\.rel\)/);
    assert.match(cdSrc, /COMBINED_INITIAL_MAX_LINES/);
    assert.match(dvSrc, /maxLines\?:\s*number;/);
    assert.match(dvSrc, /onShowMore\?:\s*\(\)\s*=>\s*void;/);

    // Create PR button and modal are removed; PrStatusBadge renders only when an existing PR is found
    assert.equal(prSrc.includes('CreatePrDialog'), false);
    assert.equal(prSrc.includes('createPrBtn'), false);
    assert.equal(prSrc.includes('pr-chip create'), false);
    assert.match(prSrc, /if\s*\(!status\?\.available \|\| !status\.authenticated \|\| !status\.pr\)\s*return null;/);
  });

  test('unified Orca-style MergeBranchDialog model and entry points stay consistent and safe', () => {
    // 1. Smart default target resolution: anchorBaseBranch -> defaultBranch -> first other local branch
    assert.equal(
      pickDefaultMergeTarget('feat/a', ['main', 'release/v2', 'feat/a'], 'release/v2', 'main'),
      'release/v2',
    );
    assert.equal(pickDefaultMergeTarget('feat/a', ['main', 'develop', 'feat/a'], null, 'main'), 'main');
    assert.equal(pickDefaultMergeTarget('main', ['main', 'release/v2', 'develop'], null, 'main'), 'release/v2');
    assert.equal(pickDefaultMergeTarget('main', ['main'], null, 'main'), '');

    // 2. Swapping from reverse mode with a remote ref maps to matching local branch or smart default
    assert.equal(
      resolveTargetOnDirectionSwap('origin/release/v2', 'feat/a', ['main', 'release/v2', 'feat/a'], null, 'main'),
      'release/v2',
    );
    assert.equal(
      resolveTargetOnDirectionSwap('origin/untracked', 'feat/a', ['main', 'develop', 'feat/a'], 'develop', 'main'),
      'develop',
    );

    // 3. Default squash commit message derives from target..source commit subjects
    assert.equal(buildDefaultSquashMessage('feat/a', ['feat: single commit'], 1), 'feat: single commit');
    assert.equal(
      buildDefaultSquashMessage('feat/a', ['feat: one', 'fix: two'], 2),
      'feat: one\n\n- feat: one\n- fix: two',
    );
    assert.equal(buildDefaultSquashMessage('feat/a', [], 0), 'feat: feat/a');

    // 4. Structural invariants: single MergeBranchDialog entry point, LIFO useBack, dirty guard, and aheadBase gate
    const mdSrc = fs.readFileSync(path.join(srcDir, 'components/MergeBranchDialog.tsx'), 'utf8');
    const fpSrc = fs.readFileSync(path.join(srcDir, 'components/FilePanel.tsx'), 'utf8');
    const gdSrc = fs.readFileSync(path.join(srcDir, 'components/GitOpsDialogs.tsx'), 'utf8');

    assert.match(mdSrc, /useBack\(true,\s*handleClose\)/);
    assert.match(mdSrc, /useBack\(pickerOpen,\s*\(\)\s*=>\s*setPickerOpen\(false\)\)/);
    assert.match(mdSrc, /reverseResolveBlockedByDirty/);
    assert.match(mdSrc, /git\.mergePreview/);
    // Review fixes: preview key-matching & refresh tick, safe post-merge worktree+branch cleanup, errText i18n
    assert.match(mdSrc, /previewState\s*&&\s*previewState\.fullKey === previewFullKey/);
    assert.match(mdSrc, /previewReady/);
    assert.match(mdSrc, /setPreviewTick\(\(n\) => n \+ 1\)/);
    assert.match(mdSrc, /deleteBranch:\s*false/);
    assert.match(mdSrc, /'git\.branchDelete'/);
    assert.match(mdSrc, /!w\.bare/);
    assert.match(mdSrc, /pushErr = errText\(err\)/);
    assert.match(mdSrc, /cleanupErr = errText\(err\)/);
    assert.equal(fpSrc.includes('doMergeToDefault'), false);
    assert.match(fpSrc, /showAdaptiveMerge/);
    assert.match(fpSrc, /!isDefaultBranchSelf &&[\s\S]*?dockAheadCount === 0 &&[\s\S]*?dockBehindCount === 0/);
    assert.match(fpSrc, /const refreshGitAll =[\s\S]*?setDockPreviewTick\(\(n\) => n \+ 1\);/);
    assert.match(fpSrc, /<MergeBranchDialog\b/);
    assert.equal(gdSrc.includes('onMergeWorktreeToDefault'), false);
    assert.match(gdSrc, /onOpenMergeDialog/);
  });
});
