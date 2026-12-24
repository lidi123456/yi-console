import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

describe('Notes AI multi-sidecar & unified side-chat account/usage controls', () => {
  test('NoteAiSidePane supports multiple copilot side chats via generalized SideChatsMenu, UsageDialog, and openAgentAuthMenu', () => {
    const src = fs.readFileSync(path.join(APP_SRC, 'components/notes/NoteAiSidePane.tsx'), 'utf8');

    // Reuses SideChatsMenu & instant-create real sideChat sessions (no legacy draft composer box)
    assert.match(src, /<SideChatsMenu\b/);
    assert.doesNotMatch(src, /nai-draft-box/, 'Legacy pre-session draft composer should be replaced by instant-create side chats');
    assert.match(src, /lastActiveSideByNote/, 'Should remember last selected side chat per note');
    assert.match(src, /policyBySideKey/, 'Should keep per-side-chat write policy across switches');

    // Exposes account switcher and UsageDialog quota entry
    assert.match(src, /openAgentAuthMenu/);
    assert.match(src, /<UsageDialog\b/);
    assert.match(src, /onClick=\{isAiSession\(activeInfo\) \? \(\) => setUsageOpen\(true\) : undefined\}/);

    // Keeps ChatView keyed by active side chat (FS-22) and wires prewarm
    assert.match(src, /<ChatView\s+key=\{skey\(activeRef\.hostId,\s*activeRef\.sessionId\)\}/);
    assert.match(src, /onPrewarm=\{prewarm\}/);

    // Mounts the Notes vault root automatically without exposing a project directory picker
    assert.match(src, /activeVault\?\.rootPath/);
    assert.match(src, /resolveWorkspaceCwd/);
    assert.doesNotMatch(src, /openDirMenu/, 'NoteAiSidePane should not prompt users to pick a project directory');

    // System prompt forbids direct on-disk edits that bypass yi_notes Diff/Undo
    const ctxSrc = fs.readFileSync(path.join(APP_SRC, 'components/notes/noteCopilotContext.ts'), 'utf8');
    assert.match(ctxSrc, /NEVER use native file-editing tools/);

    // Review-hardening guards: per-session policy isolation, async delete noteKey guard,
    // connected-gated quick intents, and startup error visibility (never masked by ready card)
    assert.match(src, /if \(noteKeyRef\.current !== originKey\) return true;/);
    assert.match(src, /activeInfo\.status !== 'error'/);
    assert.match(src, /disabled=\{creating \|\| \(activeRef && activeInfo \? !connected : !connected \|\| !hostId \|\| !tool\)\}/);

    // Zero concrete agent IDs (strict OCP; `role: 'copilot'` is a notes.db link role, not an agent ID)
    assert.doesNotMatch(
      src,
      /[=!]==?\s*['"](claude|codex|cursor|kiro|qoder|codebuddy|antigravity|opencode|pi|github-copilot|kimi|trae|goose|amp|devin|grok)['"]/,
      'NoteAiSidePane must remain 100% capability-driven with zero concrete agent ID branches',
    );
  });

  test('SideChatTab generalizes SideChatsMenu and adds account switch + UsageDialog to RegularSideChatPane', () => {
    const src = fs.readFileSync(path.join(APP_SRC, 'components/SideChatTab.tsx'), 'utf8');

    // Generalized SideChatsMenu props for multi-host / standalone callers while keeping SessionView compatible
    assert.match(src, /parent\?: SessionInfo;/);
    assert.match(src, /entries\?: SideChatMenuEntry\[\];/);
    assert.match(src, /activeSideKey\?: string;/);
    assert.match(src, /requireMcp\?: boolean;/);
    assert.match(src, /onDeleteSideChat\?: \(entry: SideChatMenuEntry\) => Promise<boolean>;/);

    // RegularSideChatPane exposes capability-driven account switch + UsageDialog and gates both on visible
    assert.match(src, /hasAgentAuth\(infoCaps\)/);
    assert.match(src, /openAgentAuthMenu/);
    assert.match(src, /\{visible && usageOpen && <UsageDialog\b/);
    assert.match(src, /authCtxRef\.current\.visible/);

    // UsageDialog & AccountManagerModal portal to document.body above mobile sheets & FilePanel
    const usageSrc = fs.readFileSync(path.join(APP_SRC, 'components/UsageDialog.tsx'), 'utf8');
    const accSrc = fs.readFileSync(path.join(APP_SRC, 'components/AccountManagerModal.tsx'), 'utf8');
    assert.match(usageSrc, /createPortal\(\s*<div className="modal-bg usage-dlg-bg"/);
    assert.match(accSrc, /createPortal\(\s*<div className="modal-bg acc-modal-bg"/);

    // Zero concrete agent IDs (strict OCP)
    assert.doesNotMatch(
      src,
      /[=!]==?\s*['"](claude|codex|cursor|kiro|qoder|codebuddy|antigravity|opencode|pi|github-copilot|copilot|kimi|trae|goose|amp|devin|grok)['"]/,
      'SideChatTab must remain 100% capability-driven with zero concrete agent ID branches',
    );
  });

  test('NoteRightDock surfaces live copilot side-chat count and running/attention state on the AI tab', () => {
    const src = fs.readFileSync(path.join(APP_SRC, 'components/notes/NoteRightDock.tsx'), 'utf8');
    assert.match(src, /copilotSessions/);
    assert.match(src, /is-attn/);
    assert.match(src, /is-running/);
    assert.match(src, /copilotSessions\.length > 0 && <span className="nrd-cnt">\{copilotSessions\.length\}<\/span>/);
  });
});
