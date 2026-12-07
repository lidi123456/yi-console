# Notes & Requirements Workspace (`yi-notes`)

Universal local-first Markdown workspace built into the desktop app and `yi-web`, exposed to remote clients (mobile / browsers) via `client.call` and to AI sessions on any host via the `ClientMcp` bridge (`yi_notes`).

## Architecture

- **Engine crate**: `crates/notes` (`yi-notes`), registered on `ClientHub` via `ClientHub::add_extension` alongside `crates/bots`.
- **Multi-extension dispatch**: `crates/client/src/api.rs` holds `Vec<Arc<dyn Extension>>`. Both `yi-bots` and `yi-notes` share the desktop `client_id` persisted by `yi_client::ext::ensure_client_id`. `clientMcp.call` routes by `Extension::handles_mcp(server)` (`yi_bot` / `yi_task` -> Bots, `yi_notes` -> Notes).
- **Remote desktop forwarding**: `crates/yi-agentd/src/clientmcp.rs` allows `notes.` in `Clients::remote_call`, so phones / remote browsers call `notes.*` against a paired desktop without new daemon endpoints.
- **Standalone side chats**: `crates/yi-agentd/src/hub/mod.rs` allows `side_chat: true` without `parent_id` for embedded copilots (such as the Notes AI Side-Chat). `isHostSession` in `app/src/types.ts` hides `sideChat` sessions from the main sidebar.
- **Storage split**:
  - **Markdown Vaults**: human-readable `.md` files with lossless YAML Frontmatter patching (`crates/notes/src/markdown.rs`) that preserves unknown keys, comments, and key ordering. Users can mount existing local / Obsidian directories (`notes.vaults.add`). `.obsidian/app.json` and `.obsidian/daily-notes.json` are read-only sniffed for `attachmentFolderPath` and Daily Notes settings; Yi Console never writes to `.obsidian/`.
  - **Sidecar SQLite (`<app data>/notes.db`)**: stores vault registry, settings, `note_sessions` (many-to-many links between `(vault_id, rel_path)` and `(host_id, session_id)` including `role = "copilot"`), persistent version history snapshots (`notes.history.list` / `notes.history.restore`, with 15-second coalescing for manual auto-saves), and pending AI writes. Machine `sessionId` is never written into `.md` Frontmatter.
- **Safety & concurrency**:
  - All vault paths pass canonicalized symlink-safe checks (`resolve_in_vault`), rejecting `..`, absolute paths, `.obsidian/`, `.git/`, and `.trash/` (with `handle_ai_delete` also explicitly rejecting `.trash/`). All note operations require `.md` extensions (`ensure_markdown_path`) and enforce `MAX_NOTE_BYTES` before reading; image asset overwrites (`overwrite_image_asset`) enforce supported image extensions and restrict new targets to the vault's attachment folder.
  - Writes use optimistic concurrency (`expectedEtag` = `<mtime_ms>:<sha256_prefix>`), per-vault write serialization locks, and atomic same-directory temp-file renames. Pending AI writes store `base_etag`, verify against the current file Etag on approval unless `force: true`, and only remove the pending row after disk persistence succeeds.
  - A 2-second lightweight `(len, mtime)` polling loop refreshes external edits (e.g. Obsidian or editors on disk) and emits `notes.changed` without holding OS directory handles.

## `yi_notes` Client MCP & AI Side-Chat

- Exposed as a 2-tool progressive-disclosure MCP (`notes_guide` + `notes_call`) via `ClientMcp`, mounted on newly created AI chat sessions and Notes AI Side-Chats when `settings.mcpEnabled` is true.
- `crates/yi-agentd/src/clientmcp.rs` forwards authoritative `permissionMode` and `readOnlyReview` on `clientMcp.call`; `crates/notes` also hydrates `session.list` on host connect and fails closed for unknown sessions on live hosts.
- `crates/yi-agentd/src/adapters/acp/mod.rs` trusts `@yi_notes/notes_guide,@yi_notes/notes_call` for Kiro and marks `yi_notes` tools as gateway tools for ACP adapters.
- **Surgical editing**: `notes_call(action="patch_text")` applies exact `{ oldText, newText }` or line-range edits without rewriting unrelated sections; in `confirm` mode, consecutive `patch_text` / `append` / `toggle_check` edits from the same session stack onto the active pending proposal (`INSERT OR REPLACE` in `pending_writes`).
- **Per-session write policy**: `notes.sessionPolicy.set` lets a Notes AI Side-Chat override the global write policy to `confirm` (inline Diff review, default) or `direct` (instant apply + 1-click Undo), even when the side-chat session itself runs in `plan` permission mode for safe read-only codebase verification.
- **Secret guard**: `markdown::detect_secret` blocks common API keys / private key headers on AI write actions.
- **Context expansion**: `notes_call(action="get", args={..., followLinksDepth: 1})` expands first-level `[[wikilinks]]` with a size budget.

## Frontend

- Store & source-aware RPC client: `app/src/notes.ts` (tries local `hubCall`, registers own `clientId` with `bots.ts`, falls back to first online remote desktop).
- Workspace views (`app/src/components/notes/`):
  - `NotesView.tsx`: minimalist 3-column workspace (unified Note List with vault switcher, search, scope tabs, and bottom folders/tags menus + centered 700px unified scrolling canvas with direct inline title editing that renames the file or patches YAML `title` without ever touching body `# H1`, toolbar Undo/Redo controls, persistent Version History modal via `notes.history.list`/`notes.history.restore`, and inline bottom Backlinks). Opening AI Side-Chat auto-folds the Note List on desktop to maintain 3 calm columns. Shortcuts: `Ctrl/Cmd+O` (Quick Switcher), `Ctrl/Cmd+E` (WYSIWYG/Source), `Ctrl/Cmd+J` (AI Side-Chat).
  - `NoteEditor.tsx`, `RichNoteEditor.tsx`, `noteMarkdown.ts`, `livePreview.ts`, `noteDiff.ts`: default rich WYSIWYG block editor powered by Tiptap v3 / ProseMirror editing body-only (only YAML frontmatter is hidden while body `# H1` stays transparent and editable; raw `.md` + YAML is editable in Source mode via CodeMirror 6 `Ctrl+E`), pure bidirectional Markdown <-> Tiptap AST codec (`noteMarkdown.ts`), compact single-column no-scrollbar `/` slash command popover (including `/draw`, `/mermaid`, `/sequence`, `/math`, `/table`), atom NodeViews for full-width Excalidraw whiteboard cards, Mermaid diagrams, KaTeX display math, and clickable `[[wikilinks]]`, GFM table editing toolbar, selection bubble format+AI bar, Undo/Redo history, and per-hunk / full inline Diff review cards.
  - `ExcalidrawModal.tsx`: lazy-loaded `@excalidraw/excalidraw` full-screen vector whiteboard triggered from `/draw`, the editor `⋯` menu, or clicking any embedded `.excalidraw.png` card in Live Preview or Read mode. Exports standard re-editable `.excalidraw.png` files (`exportEmbedScene: true`) into the vault's attachment folder, supports in-place overwrite (`notes.uploadAsset` `overwritePath`), and loads offline bundled core fonts from `./excalidraw-assets/fonts/` (copied by the `excalidrawCoreAssets` Vite plugin, omitting the 12.4 MB `Xiaolai` CJK font so CJK falls back to system fonts under strict `font-src 'self' data:` CSP).
  - `PropertiesPanel.tsx`: borderless Notion-style one-property-per-row editor on desktop, collapsing into a 1-line pill strip on mobile (`<= 760px`).
  - `NoteAiSidePane.tsx`: embedded standalone AI side-chat (desktop right pane / mobile bottom sheet) reusing `ChatView`, `Composer`, `PermPicker`, `ModelMenu`, and account switching (`tools.accounts.list` / `session.switchAccount` / `AccountManagerModal`), with tool/account/host/project-dir pickers, Confirm-Diff vs Direct+Undo toggle, quick intent pills, and promote-to-full-session action.
  - `NoteInspector.tsx`: default-closed Linked Sessions / Backlinks / Outline drawer.
  - `NotesKanban.tsx`: calm opt-in 4-column board showing only notes with `status`.
  - `QuickCaptureModal.tsx` (`Ctrl/Cmd+Shift+N`), `NoteQuickSwitcher.tsx` (`Ctrl/Cmd+O`), `SessionNotesTab.tsx` (in-session drawer).
