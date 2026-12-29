import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  clearNotesStatusBar,
  clearSessionStatusBar,
  getNotesStatusBar,
  getSessionGitChanged,
  getSessionStatusBar,
  resetGlobalStatusBarStateForTests,
  setNotesStatusBar,
  setSessionGitChanged,
  setSessionStatusBar,
} from '../src/globalStatusBarState.ts';
import { shouldShowTitleBarBrand, resolveTitleBarCompaction } from '../src/titleBarHelpers.ts';
import { derivePinnedFlags, resolveWorkspaceLabelSpec } from '../src/components/globalStatusBarHelpers.ts';
import { triageActionKey } from '../src/overviewFleet.ts';

const APP_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const readApp = (rel) => fs.readFileSync(path.join(APP_ROOT, rel), 'utf8');

describe('v4 desktop workbench cross-module integration', () => {
  test('App.tsx mounts TitleBar, .app-body, and GlobalStatusBar in vertical shell order', () => {
    const appSrc = readApp('src/App.tsx');
    assert.match(appSrc, /import\s+\{\s*GlobalStatusBar\s*\}\s+from\s+['"]\.\/components\/GlobalStatusBar['"]/);
    const tbIdx = appSrc.indexOf('<TitleBar />');
    const bodyIdx = appSrc.indexOf('<div className="app-body">');
    const gsbIdx = appSrc.indexOf('<GlobalStatusBar />');
    assert.ok(tbIdx > 0 && bodyIdx > tbIdx && gsbIdx > bodyIdx, 'expected vertical shell order TitleBar -> .app-body -> GlobalStatusBar');
  });

  test('NotesView.tsx publishes and clears owner-guarded NotesStatusBarBridge safely without draft sentinel leaks', () => {
    const notesSrc = readApp('src/components/notes/NotesView.tsx');
    assert.match(notesSrc, /import\s+\{[^}]*\bclearNotesStatusBar\b[^}]*\bsetNotesStatusBar\b[^}]*\}\s+from\s+['"]\.\.\/\.\.\/globalStatusBarState['"]/);
    assert.match(notesSrc, /const\s+notesBarOwnerKey\s*=\s*`\$\{src \|\| 'local'\}:\$\{vaultId\}`/);
    assert.match(notesSrc, /if\s*\(!notesBootstrapped\)\s*\{\s*clearNotesStatusBar\(notesBarOwnerKey\);\s*return;\s*\}/);
    // Draft sentinels never reach the status bar (PDF tabs map to their file path, virtual tabs to '')
    assert.match(notesSrc, /const\s+relPath\s*=\s*(?:pdfRelPath\s*\?\?\s*\()?rawPath\s*&&\s*!isDraftNotePath\(rawPath\)(?:\s*&&\s*!isVirtual)?\s*\?\s*rawPath\s*:\s*''\)?/);
    assert.match(notesSrc, /setNotesStatusBar\(\{\s*ownerKey:\s*notesBarOwnerKey,\s*vaultName:\s*activeVaultName,\s*relPath,\s*metaText\s*\}\)/);
    assert.match(notesSrc, /useEffect\(\(\)\s*=>\s*\(\)\s*=>\s*clearNotesStatusBar\(notesBarOwnerKey\),\s*\[notesBarOwnerKey\]\)/);
    // Publish effect must depend on primitives only (never unstable Map draftById)
    const publishBlock = notesSrc.match(/if\s*\(!notesBootstrapped\)[\s\S]*?\[[\s\S]*?\]\);/);
    assert.ok(publishBlock, 'expected NotesStatusBar publish useEffect block');
    assert.equal(publishBlock[0].includes('draftById'), false, 'status bar publish effect must not depend on unstable draftById Map');
  });

  test('styles.css imports all v4 stylesheet layers in strict cascade order', () => {
    const stylesSrc = readApp('src/styles.css');
    const iShell = stylesSrc.indexOf("import './styles/shell-look.css'");
    const iTitle = stylesSrc.indexOf("import './styles/titlebar-v4.css'");
    const iStatus = stylesSrc.indexOf("import './styles/global-status-bar.css'");
    const iFleet = stylesSrc.indexOf("import './styles/overview-fleet.css'");
    assert.ok(iShell > 0, 'shell-look.css must be imported');
    assert.ok(iTitle > iShell, 'titlebar-v4.css must follow shell-look.css');
    assert.ok(iStatus > iTitle, 'global-status-bar.css must follow titlebar-v4.css');
    assert.ok(iFleet > iStatus, 'overview-fleet.css must follow global-status-bar.css');
  });

  test('end-to-end state bridges coordinate Session, Notes, Passive Git, TopBar, and Overview helpers cleanly', () => {
    resetGlobalStatusBarStateForTests();

    const sessionBridge = {
      hostId: 'h1',
      hostName: 'dev-box',
      hostConnected: true,
      sessionId: 's1',
      info: { id: 's1', cwd: '/repo', model: 'm1', usage: { inputTokens: 100, outputTokens: 50, cacheReadTokens: 0, cacheWriteTokens: 0 } },
      events: [],
      toolLabel: 'ToolA',
      canSwitchAuth: true,
      activeAccountLabel: 'alice@example.com',
      branch: 'feat/v4',
      cwdShort: '~/repo',
      isTerminalMode: false,
      isFilesOnly: false,
      isBrowserOnly: false,
      onOpenAuthMenu: () => {},
      onOpenUsage: () => {},
    };

    setSessionStatusBar(sessionBridge);
    setSessionGitChanged('h1', '/repo/', 7);
    setNotesStatusBar({ ownerKey: 'local:default', vaultName: 'Vault', relPath: 'spec.md', metaText: 'Markdown' });

    assert.equal(getSessionStatusBar()?.sessionId, 's1');
    assert.equal(getSessionGitChanged('h1', '/repo'), 7);
    assert.equal(getNotesStatusBar()?.relPath, 'spec.md');

    const pinned = derivePinnedFlags(sessionBridge);
    assert.deepEqual(pinned, {
      pinnedAccount: true,
      pinnedBranch: true,
      pinnedUsage: true,
      pinnedModel: true,
      pinnedDir: true,
    });

    assert.equal(shouldShowTitleBarBrand(true, false, false), true);
    assert.equal(shouldShowTitleBarBrand(true, true, false), false);
    assert.equal(shouldShowTitleBarBrand(true, true, true), true);
    assert.deepEqual(
      resolveTitleBarCompaction({ mobile: false, hasDaemonPill: true, hasAppPill: true, hasAttn: false, viewportWidth: 1280 }),
      { compactPills: true, compactAttn: true },
    );

    assert.deepEqual(resolveWorkspaceLabelSpec('history'), { ns: 'sidebar', key: 'sessionHistory' });
    assert.equal(
      triageActionKey({
        pendingRequestId: 'r-9',
        hasPendingWait: true,
        restartInterrupted: false,
        hasPausedAutoResume: false,
      }),
      'perm:r-9',
    );

    clearSessionStatusBar('h1', 'other');
    assert.equal(getSessionStatusBar()?.sessionId, 's1', 'wrong sessionId must not clear active bridge');
    clearSessionStatusBar('h1', 's1');
    assert.equal(getSessionStatusBar(), null);

    clearNotesStatusBar('local:other');
    assert.equal(getNotesStatusBar()?.relPath, 'spec.md', 'wrong ownerKey must not clear active notes bridge');
    clearNotesStatusBar('local:default');
    assert.equal(getNotesStatusBar(), null);
  });

  test('NewSession.tsx remains free of GlobalStatusBar or TitleBar v4 coupling', () => {
    const nsSrc = readApp('src/components/NewSession.tsx');
    assert.equal(nsSrc.includes('globalStatusBarState'), false);
    assert.equal(nsSrc.includes('titleBarHelpers'), false);
  });
});
