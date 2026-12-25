import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { normalizeTerminalStream, parseAnsi, stripAnsi, xterm256 } from '../src/ansi.ts';
import { isNoteTab, noteTabLabel, noteTabPath, parseNoteTab } from '../src/noteTabPath.ts';
import {
  hasCurrentNotesMcp,
  isNotesMcpExplicitlyDisabled,
  mergeSessionNotesMcp,
  sideChatNotesClientMcp,
  stripNotesMcpInstructions,
} from '../src/notesMcpSync.ts';
import {
  isCacheableDiskFile,
  isDiskBackedTabKey,
  isDiskFileTab,
  isDraftRestorableFile,
  isEditableTextContent,
  isNavigableFileTab,
  isPanelNavTab,
  isReloadableTextDiskTab,
  isWorkspaceFileTab,
} from '../src/fileTabPredicates.ts';

describe('ansi.ts shared terminal stream & SGR helpers', () => {
  test('normalizeTerminalStream handles carriage returns, trailing CR, CRCRLF, surrogate pairs, and escapes', () => {
    assert.equal(normalizeTerminalStream('10%\r50%\r100%\nDone'), '100%\nDone');
    assert.equal(normalizeTerminalStream('100% done\r'), '100% done');
    assert.equal(normalizeTerminalStream('100%\r\r\nDone'), '100%\nDone');
    assert.equal(normalizeTerminalStream('line1\r\nline2\r\n'), 'line1\nline2\n');
    assert.equal(normalizeTerminalStream('abc\bd'), 'abd');
    assert.equal(normalizeTerminalStream('hi🚀\b!'), 'hi!');
    assert.equal(normalizeTerminalStream('keep\r\b'), 'keep');
    assert.equal(normalizeTerminalStream('\x1b[32mOK\x1b[0m\b!'), '\x1b[32mOK\x1b[0m!');
    assert.equal(normalizeTerminalStream('\x1b[?25h\bX'), '\x1b[?25hX');
    assert.equal(normalizeTerminalStream('\x1b]8;;https://example.com\x07\bX'), '\x1b]8;;https://example.com\x07X');
  });

  test('parseAnsi and stripAnsi handle SGR colors, private CSI, OSC, and out-of-range xterm256', () => {
    const spans = parseAnsi('\x1b[?25l\x1b[1;31mError\x1b[0m: \x1b]8;;https://example.com\x07link\x1b]8;;\x07\x1b[?25h');
    assert.equal(spans.length, 2);
    assert.equal(spans[0].text, 'Error');
    assert.equal(spans[0].style.fontWeight, 600);
    assert.ok(spans[0].style.color);
    assert.equal(spans[1].text, ': link');
    assert.equal(stripAnsi('\x1b[38;5;196mred\x1b[0m'), 'red');
    const clamped = parseAnsi('\x1b[38;5;999mhi\x1b[38;5;0mlo\x1b[0m');
    assert.equal(clamped[0].style.color, 'rgb(238,238,238)');
    assert.equal(clamped[1].style.color, '#3b3f45');
    assert.equal(xterm256(-5), '#3b3f45');
    assert.equal(xterm256(Number.NaN), '#3b3f45');
    assert.equal(xterm256(999), 'rgb(238,238,238)');
  });
});

describe('noteTabPath & fileTabPredicates note: virtual tab invariants', () => {
  test('round-trips vaultId and nested Unicode paths safely', () => {
    const tab = noteTabPath('default', 'AI Artifacts/yi-console/调研 报告.ipynb');
    assert.ok(isNoteTab(tab));
    assert.deepEqual(parseNoteTab(tab), {
      vaultId: 'default',
      path: 'AI Artifacts/yi-console/调研 报告.ipynb',
    });
    assert.equal(noteTabLabel(tab), '调研 报告');
  });

  test('rejects traversal, Windows drive prefixes, colons, unsafe vaultId, and empty segments', () => {
    assert.equal(parseNoteTab('note:default/../secret.md'), null);
    assert.equal(parseNoteTab('note:default/%2e%2e/secret.md'), null);
    assert.equal(parseNoteTab('note:default/..%20/secret.md'), null);
    assert.equal(parseNoteTab('note:default/C:/Windows/win.ini'), null);
    assert.equal(parseNoteTab('note:default/C%3A/secret.md'), null);
    assert.equal(parseNoteTab('note:default/c:foo.md'), null);
    assert.equal(parseNoteTab('note:default/file.md:stream'), null);
    assert.equal(parseNoteTab('note:%2e%2e/a.md'), null);
    assert.equal(parseNoteTab('note:a%2Fb/c.md'), null);
    assert.equal(parseNoteTab('note:a%5Cb/c.md'), null);
    assert.equal(parseNoteTab('note:a%00/c.md'), null);
    assert.equal(parseNoteTab('note:default//a.md'), null);
    assert.equal(parseNoteTab('note:default/a.md/'), null);
    assert.equal(parseNoteTab('note:onlyvault'), null);
    assert.equal(parseNoteTab('file:/tmp/a.md'), null);
  });

  test('excludes note: tabs from all disk/workspace predicates while preserving Back/Forward nav', () => {
    const key = noteTabPath('default', 'AI Artifacts/plan.md');
    assert.equal(isDiskBackedTabKey(key), false);

    const openNote = { kind: 'note', path: key, rev: 1 };
    assert.equal(isWorkspaceFileTab(openNote), false);
    assert.equal(isDiskFileTab(openNote), false);
    assert.equal(isReloadableTextDiskTab(openNote), false);
    assert.equal(isCacheableDiskFile(openNote), false);
    assert.equal(isDraftRestorableFile(openNote), false);
    assert.equal(isNavigableFileTab(openNote), false);
    assert.equal(isEditableTextContent(openNote), false);
    assert.equal(isPanelNavTab(openNote), true);

    const legacyNoteFlags = { note: true };
    assert.equal(isWorkspaceFileTab(legacyNoteFlags), false);
    assert.equal(isDiskFileTab(legacyNoteFlags), false);
    assert.equal(isNavigableFileTab(legacyNoteFlags), false);
  });
});

describe('notesMcpSync fingerprint convergence & session-type instruction stripping', () => {
  const baseSpec = {
    name: 'yi_notes',
    clientId: 'client-1',
    tools: [{ name: 'notes_guide', description: 'v2' }, { name: 'notes_call', description: 'v2' }],
    offline: { notes_call: 'offline' },
    instructions: 'Use yi_notes for user deliverables.',
  };

  test('hasCurrentNotesMcp ignores instructions, offline, and description drift while catching clientId/tool-name drift', () => {
    const infoSame = {
      clientMcp: [
        {
          name: 'yi_notes',
          clientId: 'client-1',
          tools: [{ name: 'notes_call', description: 'v1' }, { name: 'notes_guide', description: 'v1' }],
          offline: { notes_call: 'old' },
        },
      ],
    };
    assert.equal(hasCurrentNotesMcp(infoSame, baseSpec), true);

    const infoDiffClient = {
      clientMcp: [{ ...infoSame.clientMcp[0], clientId: 'client-2' }],
    };
    assert.equal(hasCurrentNotesMcp(infoDiffClient, baseSpec), false);

    const infoDiffTool = {
      clientMcp: [{ ...infoSame.clientMcp[0], tools: [{ name: 'notes_guide' }] }],
    };
    assert.equal(hasCurrentNotesMcp(infoDiffTool, baseSpec), false);
  });

  test('mergeSessionNotesMcp keeps instructions for top-level chat and strips them for sideChat/review/bot/collab', () => {
    const topChat = mergeSessionNotesMcp(
      { mode: 'structured', tool: 'claude', bot: undefined, clientMcp: [] },
      baseSpec,
    );
    assert.equal(topChat?.length, 1);
    assert.equal(topChat?.[0].instructions, baseSpec.instructions);

    for (const patch of [
      { sideChat: true },
      { review: { id: 'r1' } },
      {
        collab: {
          runId: 'run-1',
          taskId: 't1',
          attemptId: 'att-1',
          attemptNo: 1,
          coordinatorPrincipalId: 'session:p1',
        },
      },
    ]) {
      const merged = mergeSessionNotesMcp(
        { mode: 'structured', tool: 'claude', bot: undefined, clientMcp: [], ...patch },
        baseSpec,
      );
      assert.equal(merged?.length, 1);
      assert.equal(merged?.[0].instructions, undefined);
    }

    // External MCP collab Worker (`ext:*`) must NOT passively receive yi_notes on tab open
    const extWorkerInfo = {
      mode: 'structured',
      tool: 'claude',
      bot: undefined,
      clientMcp: [],
      sideChat: true,
      collab: {
        runId: 'run-ext',
        taskId: 't-ext',
        attemptId: 'att-ext',
        attemptNo: 1,
        coordinatorPrincipalId: 'ext:claude-code',
      },
    };
    assert.equal(mergeSessionNotesMcp(extWorkerInfo, baseSpec), null);
    const extWorkerCited = mergeSessionNotesMcp(extWorkerInfo, baseSpec, { onCite: true });
    assert.equal(extWorkerCited?.length, 1);
    assert.equal(extWorkerCited?.[0].instructions, undefined);

    const botCited = mergeSessionNotesMcp(
      { mode: 'structured', tool: 'claude', bot: { botId: 'b1', role: 'bot' }, clientMcp: [] },
      baseSpec,
      { onCite: true },
    );
    assert.equal(botCited?.length, 1);
    assert.equal(botCited?.[0].instructions, undefined);
  });

  test('stripNotesMcpInstructions, sideChatNotesClientMcp, and isNotesMcpExplicitlyDisabled prepare side-chat clientMcp safely', () => {
    const stripped = stripNotesMcpInstructions({
      ...baseSpec,
      offline: { notes_call: 'offline' },
    });
    assert.equal(stripped.name, 'yi_notes');
    assert.equal(stripped.clientId, 'client-1');
    assert.deepEqual(stripped.offline, { notes_call: 'offline' });
    assert.equal('instructions' in stripped, false);

    assert.equal(sideChatNotesClientMcp(null, true), undefined);
    assert.equal(sideChatNotesClientMcp(baseSpec, false), undefined);
    const list = sideChatNotesClientMcp(baseSpec, true);
    assert.equal(list?.length, 1);
    assert.equal(list?.[0].name, 'yi_notes');
    assert.equal(list?.[0].instructions, undefined);

    assert.equal(isNotesMcpExplicitlyDisabled(null), false);
    assert.equal(isNotesMcpExplicitlyDisabled(undefined), false);
    assert.equal(isNotesMcpExplicitlyDisabled({ mcpEnabled: true }), false);
    assert.equal(isNotesMcpExplicitlyDisabled({ mcpEnabled: false }), true);
  });

  test('side-chat creation and pane components wire yi_notes ClientMcp mount, opt-out, and backfill', () => {
    const srcRoot = path.resolve(import.meta.dirname, '../src');
    const read = (rel) => fs.readFileSync(path.join(srcRoot, rel), 'utf8');

    for (const rel of [
      'sideChat.ts',
      'components/BrowserCopilotDrawer.tsx',
      'components/ReviewTab.tsx',
      'components/notes/NoteAiSidePane.tsx',
    ]) {
      const code = read(rel);
      assert.match(code, /getSideChatNotesClientMcp/, `${rel} must attach yi_notes on side-chat creation`);
    }

    for (const rel of ['sideChat.ts', 'components/BrowserCopilotDrawer.tsx', 'components/ReviewTab.tsx']) {
      const code = read(rel);
      assert.match(code, /inheritParentClientMcp:\s*false/, `${rel} must opt out of parent client_mcp inheritance when mcpEnabled is false`);
    }

    for (const rel of ['components/SideChatTab.tsx', 'components/ReviewTab.tsx']) {
      const code = read(rel);
      assert.match(code, /ensureSessionNotesMcp\(hostId,\s*info\)/, `${rel} must backfill yi_notes on open side-chat panes`);
    }
  });
});
