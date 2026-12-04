# Proposal: Universal Notes & Requirements Workspace (`yi-notes`)

[简体中文](notes.md)

> Status: Implemented and merged into `main`
> Runtime ownership and remote control mirror [bots.md](../internals/bots.md) (`crates/bots` + `ClientHub` extension + `client.call` / `clientMcp`).

---

## 1. Background & Positioning

Users want a **general-purpose, zero-friction space for recording notes and task requirements** inside Yi Console: effortless for capturing ideas, technical research, troubleshooting logs, and specs, while allowing any note to opt into task tracking and dispatch directly to any AI coding tool—and remaining interoperable with an existing **Obsidian** vault.

This proposal models **Notes** as a unified, desktop-owned local Markdown vault deeply integrated with Yi Console's multi-host sessions and `clientMcp` bridge: **notes first, opt-in task workflow, bidirectional human-AI loop**.

### Confirmed Design Decisions

| Decision | Choice | Rationale & Impact |
|---|---|---|
| Storage & Ownership | **Unified desktop-side engine** (new `crates/notes` crate registered as a `ClientHub` extension) | One single knowledge base across all hosts without multi-host sync fragmentation; mobile & `yi-web` access it via existing `client.call` + `client.event`; AI tools on any host (local, SSH, relay) access `yi_notes` via existing `clientMcp` |
| Files & Obsidian Interop | **Standard local Vault**: human-readable `.md` filenames + folder tree + lossless YAML frontmatter; **mount external Obsidian directories in P1** | Ships with a default vault (`<app data>/notes/`) while allowing mounting any local folder (including an existing Obsidian vault) for real-time two-way editing with zero lock-in |
| `note ↔ session` Links | **Sidecar SQLite index (`<app data>/notes.db`)**, never written to `.md` frontmatter | Keeps Markdown files 100% clean—no machine `sessionId` clutter in Obsidian Properties or Git diffs |
| P1 Scope | **Full loop + CodeMirror 6 Live Preview in P1**: Vault tree, Daily Notes, visual Properties, `[[wikilinks]]` & Backlinks, Outline, Kanban view, Quick Capture, `Ctrl+O` Quick Switcher, Dispatch to AI, `@note` refs, Session Notes tab, Chat/Review → Note, and `yi_notes` MCP | Ships a cohesive, everyday-usable workspace without awkward half-built transitions |
| Mobile Navigation | **Reuse the existing left drawer** (alongside New Session & Overview); no global bottom nav bar | Matches current Android/iOS ergonomics and preserves vertical reading/chat space |

### Non-Goals
- No global Graph View; Backlinks + Outlinks cover practical navigation cleanly.
- No infinite Canvas or third-party note plugin marketplace.
- No Dataview / formula query language; filters + Kanban cover common workflows, and complex aggregation can be delegated to AI via MCP.
- No custom cloud sync backend; standard local `.md` folders work natively with Git, Syncthing, iCloud, OneDrive, or Obsidian Sync.

---

## 2. Architecture

```mermaid
flowchart LR
    subgraph Desktop["Desktop App (yi-client + extensions)"]
        UI["Frontend: NotesView / LivePreview / QuickCapture / SessionNotesTab"]
        Hub["ClientHub (CompositeExtension)"]
        Notes["crates/notes (yi-notes engine)"]
        Vault["Local Vault dirs (default / mounted Obsidian vault)"]
        SideDB["<app data>/notes.db (sidecar: session links, undo, pending)"]
        UI <-->|"hubCall / hub-event"| Hub
        Hub <-->|"notes.* / clientMcp(yi_notes)"| Notes
        Notes <-->|"read/write .md + notify watch"| Vault
        Notes <--> SideDB
    end

    subgraph LocalDaemon["Local yi-agentd"]
        LD["client.call / client.event / clientMcp"]
    end

    subgraph RemoteHost["Any Host (local / SSH / relay)"]
        RD["yi-agentd"]
        Proxy["yi-agentd client-mcp (yi_notes)"]
        AI["7 AI Tools (Claude / Codex / Cursor / Kiro / Qoder / CodeBuddy / Antigravity)"]
        AI <-->|stdio| Proxy <-->|"local IPC"| RD
    end

    subgraph Mobile["Mobile / yi-web"]
        MUI["Frontend: app/src/notes.ts (remote desktop source)"]
    end

    Hub <-->|"local IPC (client.hello)"| LD
    Hub <-->|"SSH / relay (client.hello)"| RD
    MUI <-->|"clients.list / client.call / client.event"| LD
```

### Module Responsibilities

| Module | Scope & Changes |
|---|---|
| `crates/client` | Generalize [ext.rs](../../crates/client/src/ext.rs) & [api.rs](../../crates/client/src/api.rs) from a single `Extension` to a composable **multi-extension registry** (`add_extension` / `ExtensionRegistry`). `yi-bots` and `yi-notes` share the same `<app data>/client-id` identity, route commands by `handles(cmd)` and MCP calls by server name, and both receive `observe` / `host_status`. |
| `crates/notes` (new) | Standalone `yi-notes` crate: vault registry & filesystem watcher, lossless YAML frontmatter & Markdown parser, CJK full-text search & `[[wikilink]]`/backlink index, sidecar SQLite (`notes.db`), asset I/O, `notes.*` command handlers, and `yi_notes` 2-tool MCP server. |
| `crates/yi-agentd` | Minimal changes: (1) allow `"notes."` prefix in `Clients::remote_call` ([clientmcp.rs](../../crates/yi-agentd/src/clientmcp.rs)); (2) propagate `spec.allow_mcp` into Kiro `--trust-tools` and ACP `gateway_tool` pre-approval ([adapters/acp/mod.rs](../../crates/yi-agentd/src/adapters/acp/mod.rs); `claude.rs` already pre-approves `allow_mcp`). |
| `app/src-tauri` & `crates/web` | Start `yi_notes::start` alongside `yi_bots::start` under `#[cfg(desktop)]`; enable `yi-notes` in `yi-web` (respecting `--data`) for local dev and Windows Playwright E2E tests. |
| `app/src` | Add `notes.ts`, `components/notes/` (workspace, CodeMirror 6 Live Preview, Properties, Kanban, Inspector, Quick Capture, Quick Switcher, Session Notes tab); extend `contextRefs.ts`, `Composer.tsx`, `NewSession.tsx`, `ChatView.tsx`, `ReviewTab.tsx`, `Sidebar.tsx`, `styles/notes.css`, and `locales/{en,zh}/notes.json`. |

---

## 3. Storage, Vaults & Obsidian Compatibility

### 3.1 Vault Layout & Path Safety
- **Default Vault**: `<app data>/notes/`, created on first launch with a concise welcome/shortcuts note.
- **External Vault Mounting (P1)**: Users can mount any local directory (such as an existing Obsidian vault). Registered vaults live in `notes.db` with `{ id, name, rootPath, isDefault, dailyFolder, dailyFormat, attachmentFolder, createdAt }`.
- **Path Guardrails**:
  - Relative paths always use `/`; absolute paths, `..`, and empty segments are rejected.
  - Every read/write canonicalizes and verifies the resolved target (including symlinks) remains inside `vault.rootPath`.
  - Ignore hidden/system directories (`.git`, `.obsidian`, `.trash`, `.yi-notes`, `node_modules`), while **read-only inspecting** `.obsidian/app.json` (`attachmentFolderPath`) and `.obsidian/daily-notes.json` (`folder`/`format`) as defaults when mounting an Obsidian vault.
  - Sanitize illegal filename characters (`<>:"/\|?*`, trailing dots/spaces on Windows) and handle case-only renames safely on case-insensitive filesystems.

### 3.2 Lossless YAML Frontmatter & Concurrency
```yaml
---
status: in_progress        # optional: omitted = pure note | todo | in_progress | in_review | done | archived
priority: high             # optional: low | medium | high
project: yi-console        # optional: free-form project label/path
tags:
  - feat
  - product
due: 2026-12-10            # optional: YYYY-MM-DD
pinned: true               # optional
# Any custom properties added by the user or Obsidian are preserved untouched
---
```
- **Lossless updates**: Updating Properties modifies only changed keys while keeping unknown keys, key ordering, and body intact. Notes without frontmatter do not gain empty `---` blocks unless properties are explicitly set.
- **Optimistic concurrency**: Reads return an `etag` (`mtimeMs` + `sha256`). Saving with a stale `expectedEtag` returns `notes.conflict` alongside the disk version so the user can choose Keep Mine / Load External / Save Copy rather than silently overwriting Obsidian edits.
- **Live FS Watcher**: A debounced (250 ms) `notify` watcher per active vault incrementally refreshes the in-memory index and emits `notes.changed`.
- **Soft-delete Trash**: Deleting moves files to `<vault>/.trash/` (matching Obsidian conventions) with 1-click restore and 30-day auto-expiry.

### 3.3 Sidecar Database (`<app data>/notes.db`)
All Yi Console–specific metadata lives outside `.md` files:
- `vaults`: registered vaults and folder conventions.
- `note_sessions`: `(id, vault_id, rel_path, host_id, session_id, role, title_snapshot, tool_snapshot, created_at)` with `UNIQUE(vault_id, rel_path, host_id, session_id)`. Desktop `host_id` is mapped on mobile via existing `mapHost` / `unmapHost`.
- `history`: pre/post snapshots (`undo_id`, `kind`, `rel_path`, `from_path`, `before_raw`, `after_raw`, `actor`, `created_at`, capped at 200) for conflict-checked 1-click Undo.
- `pending_writes`: AI-proposed mutations waiting for approval under `writePolicy == "confirm"`.
- `kv`: settings (`mcpEnabled`, `writePolicy`, `activeVaultId`, `savedViews`, etc.).

Renaming/moving a note inside Yi Console atomically updates `note_sessions.rel_path` and optionally rewrites intra-vault `[[wikilinks]]`. Observing `session.removed` cleans up deleted session links.

### 3.4 In-Memory Index
Built on startup per vault (< 50 ms for 1,000+ notes):
- Parsed metadata (`title`, `excerpt`, `properties`, `status`, `priority`, `project`, `pinned`, `tags` from frontmatter + body `#tag`, `checksDone`/`checksTotal`, `updatedAt`, `etag`).
- Outlinks & Backlinks from `[[target]]`, `[[target|alias]]`, `[[target#heading]]` (ignoring fenced/inline code), supporting Obsidian's shortest-name resolution.
- Heading outline (`H1..H6` with line numbers).
- Pure-Rust CJK bigram + ASCII token search weighted by `title > tags > properties > body`.

---

## 4. Commands, Events & `yi_notes` MCP

### 4.1 Frontend Commands (`notes.*`, remote-accessible via `client.call`)
- **Vaults & Bootstrap**: `notes.bootstrap`, `notes.vaults.add`, `notes.vaults.remove`, `notes.vaults.pickDir`, `notes.settings.set`.
- **CRUD & Navigation**: `notes.list`, `notes.get`, `notes.save`, `notes.create`, `notes.daily`, `notes.rename`, `notes.delete`, `notes.restore`, `notes.toggleCheck`, `notes.search`.
- **Assets**: `notes.uploadAsset` (validates file header + 15 MiB cap), `notes.asset` (strict vault boundary + image MIME check).
- **Links & Safety**: `notes.links.list`, `notes.links.add`, `notes.links.remove`, `notes.undo`, `notes.resolvePending`.
- **Broadcast Events**: `notes.changed` (index/link/setting updates) and `notes.activity` (session timeline cards for AI writes/pending approvals).

### 4.2 `yi_notes` Client MCP (2-Tool Progressive Disclosure)
- Mounted on non-Bot, non-review structured AI sessions via `CreateParams.client_mcp` (when `mcpEnabled` is true) or dynamically via `session.setClientMcp` when linking a note to an existing session.
- Exposes strictly `notes_guide(topic?, action?)` and `notes_call(action, args)`:
  - **Read**: `list`, `get` (supports `includeBacklinks` and `followLinksDepth: 1` so AI can pull linked research/specs automatically), `search`, `daily`, `vaults`.
  - **Write**: `create`, `update`, `append`, `toggle_check`, `link_session`, `delete`, `undo`.
- **Guardrails**: `writePolicy: "direct" | "confirm" | "readonly"`, `detect_secret` blocking tokens/keys/passwords, read-only enforcement in `plan` mode and review sessions, and graceful offline text when the desktop app is disconnected.

---

## 5. Frontend & CodeMirror 6 Live Preview Design

### 5.1 Navigation & Responsive Layout
- **Sidebar ([Sidebar.tsx](../../app/src/components/Sidebar.tsx))**: Adds **Notes** under New Session and Overview (with an active-todo count badge when > 0). Mobile reuses the same slide-out drawer.
- **View ([store.ts](../../app/src/store.ts))**: `{ kind: 'notes'; vaultId?: string; path?: string; src?: string }`.
- **Workspace (`app/src/components/notes/NotesView.tsx`)**:
  - Desktop (`> 1100px`): Collapsible Vault/Folder rail (246px) + Main Editor/Kanban pane + Collapsible right Inspector (280px: Linked Sessions, Backlinks, Outline).
  - Medium (`761px–1100px`): Right Inspector collapses behind a header toggle.
  - Mobile (`<= 760px`): Single-column list → detail view (registered with `useBack`) + floating `+ Quick Note` button; shows clear offline guidance if no desktop source is connected.

### 5.2 CodeMirror 6 Live Preview (`app/src/components/notes/livePreview.ts`)
Built on the existing CodeMirror 6 dependencies plus `@codemirror/lang-markdown`:
- Computes decorations over `view.visibleRanges` using the Lezer Markdown syntax tree plus `[[wikilink]]` and `#tag` scanning.
- **Non-active lines** (not overlapping any selection range): hide Markdown delimiters (`# `, `**`, `*`, `~~`, `` ` ``, `>`, `[[`/`]]`), apply typography marks, and render interactive widgets:
  - Clickable `- [ ]` / `- [x]` checkboxes (dispatches a document transaction directly);
  - Clickable `[[wikilink]]` pills (dashed style for unresolved targets; click creates or navigates);
  - Inline image thumbnails loaded via `notes.asset` (`blob:`/`data:` URLs only, CSP-compliant);
  - Horizontal rules, fenced code headers, and collapsed Mermaid/KaTeX block previews reusing [mermaid.ts](../../app/src/mermaid.ts) and [math.ts](../../app/src/math.ts).
- **Active line** (caret/selection inside): automatically reveals raw Markdown syntax for crisp, jitter-free editing.
- **IME safety**: Freezes active-line syntax replacement during `compositionstart`..`compositionend` (and `keyCode === 229` fallback) so CJK input never jumps or drops characters.
- **Fallbacks & Extras**: Mode switcher (`Live Preview` / `Source` / `Reading`), auto-fallback to Source above `120 KB`, `[[` wikilink & `#` tag autocomplete via `@codemirror/autocomplete`, and clipboard image paste/drop upload.

### 5.3 Kanban View & Session Integration
- **`NotesKanban.tsx`**: Optional toggle inside Notes aggregating only notes with a valid `status` (`todo` / `in_progress` / `in_review` / `done`), drag-and-drop status transitions, project/tag/priority filters, live session badges, and 1-click Dispatch to AI.
- **5 AI Loops**:
  1. **Dispatch to AI**: Creates a new session (`NewSession.tsx`, prefilling project/worktree/note context + optional Plan mode) or sends into an active session, recording `note_sessions` automatically.
  2. **`@note` Mentions**: Adds `'note'` to `ContextRefKind` ([contextRefs.ts](../../app/src/contextRefs.ts)) and merges note search into the `Composer.tsx` `@` menu.
  3. **Session Notes Tab (`SessionNotesTab.tsx`)**: Added to the session right panel alongside Files / Changes / AI Review (plus a compact header pill when notes are linked) to check off items, update status, or send excerpts to chat.
  4. **Chat & AI Review → Note**: Adds "Save as Note" / "Append to Linked Note" on chat replies and "Save as Todo Note" on AI Review finding cards ([ReviewTab.tsx](../../app/src/components/ReviewTab.tsx), [ReviewInlineWidget.tsx](../../app/src/components/ReviewInlineWidget.tsx)).
  5. **Global Shortcuts**: `Ctrl/Cmd + Shift + N` (`QuickCaptureModal`) and `Ctrl/Cmd + O` (`NoteQuickSwitcher`), both registered with `useBack`.

---

## 6. Compliance, Security & Verification Plan

- **Theme & Style Layers**: New `app/src/styles/notes.css` imported in `app/src/styles.css` with duplicated dark-mode blocks passing `app/tests/styles-layers.test.mjs`.
- **CSP & Overlays**: Zero inline scripts/workers; all dialogs/menus use `Overlay.tsx` and register `useBack`.
- **i18n**: Bilingual `app/src/locales/{en,zh}/notes.json` + structured backend `ErrorDetail` keys passing `npm run i18n:check`.
- **Milestones & Testing**:
  1. **M1 (Backend)**: `crates/client` multi-extension registry, `crates/notes` engine + `yi_notes` MCP, `yi-agentd` `remote_call` & `allow_mcp` updates, Tauri + `yi-web` wiring.
  2. **M2 (Notes UI & Live Preview)**: `notes.ts`, `NotesView`, `PropertiesPanel`, CodeMirror 6 `livePreview.ts`, `NoteInspector`, `NotesKanban`, `QuickCaptureModal`, `NoteQuickSwitcher`, `Sidebar` integration.
  3. **M3 (Session Loops)**: `@note` mentions, Dispatch to AI, `SessionNotesTab`, Chat/Review → Note, `yi_notes` timeline undo/confirm cards.
  4. **M4 (Verification & Docs)**: `cargo test -p yi-notes -p yi-client -p yi-agentd`, `npm run i18n:check && npm test && npm run build`, Windows build + Playwright E2E (external Obsidian-like vault watch, Live Preview + CJK IME, checkbox/backlink/Kanban/Quick Capture/Dispatch/mobile 390px/light+dark screenshots), plus `docs/internals/notes.md` and `AGENTS.md` updates.
