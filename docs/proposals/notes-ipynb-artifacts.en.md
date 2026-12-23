# Proposal: `.ipynb` Notebook Rendering/Editing & Platform-Native AI Artifacts (`yi-notes`)

[简体中文](notes-ipynb-artifacts.md)

> Status: Finalized (v2, incorporating all findings from 2 architectural review rounds), entering phased implementation
> Related architecture: [notes.en.md](notes.en.md), [docs/internals/notes.md](../internals/notes.md), [docs/internals/frontend-ui.md](../internals/frontend-ui.md)

---

## 1. Background & Goals

Yi Console Notes (`yi-notes`) currently only supports `.md` files. Although structured AI sessions already mount the `yi_notes` Client MCP, regular chat sessions lack unified platform artifact guidance and clickable in-chat note navigation, causing each AI agent to write long-form research, plans, and design documents into private per-agent directories (such as `~/.claude/plans` or agent-private brain folders) outside the user's unified knowledge base.

This proposal connects three capabilities into one cohesive loop:
1. **Full `.ipynb` Rendering & Editing (aligned with VS Code's official Jupyter extension)**: Extend `yi-notes` to support both `.md` and `.ipynb`, with a standalone Notebook engine reused across the **Notes Workspace**, **Session Right Panel**, and **FilePanel repository preview**.
2. **Platform-Native AI Artifacts Replacing Agent-Private Artifacts**: Use a generic, agent-agnostic `ClientMcp.instructions` channel to steer all structured AI sessions to save user-facing reports, plans, designs, and notebooks into `yi-notes`, including fine-grained `plan`-mode write support, in-place iteration, and full `confirm`-mode closure.
3. **Right-Pane-First Navigation & One-Click Jump to Notes**: Introduce the host-agnostic `yi-note://` link scheme, reuse `SessionView`'s unified right split workbench (`FilePanel`) via a new `note:` virtual tab, open clicked note links/cards on the right by default with live updates and a prominent **"Open in Notes"** button.

### Confirmed Product Decisions

| Decision | Choice |
| --- | --- |
| `.ipynb` parity target | **Align with VS Code's official Jupyter extension** (Built-in Notebook Editor + `ms-toolsai.jupyter-renderers` rendering & cell editing; kernel execution remains in terminal / AI sessions) |
| Default click behavior for `yi-note://` in chat | **Open on the right side first** (`FilePanel` `note:` virtual tab) with an **"Open in Notes"** button; `Ctrl/Cmd + Click` or non-session contexts navigate directly to `NotesView` |
| `plan` mode writes | **Allowed for current-session Artifacts** (`ArtifactsOnly` tier scoped to `artifactFolder` and current-session artifact links; `writePolicy == "readonly"` and `readOnlyReview == true` always take strict precedence) |
| Artifact organization | **Aligned with major coding agents**: keep Git repositories clean by default, auto-group by project under `<artifactVault>/AI Artifacts/<project>/` with human-readable filenames, clean Frontmatter, sidecar `notes.db` session links & history, and configurable Vault/folder/grouping overrides |

---

## 2. High-Level Architecture

```mermaid
flowchart LR
    subgraph Agent["AI Agent (Local / SSH / Relay Remote)"]
        Prompt["System Prompt / ACP system-reminder<br/>Top-level chat sessions only · excluded from launch_fingerprint"]
        Tool["yi_notes MCP<br/>create_artifact / patch_text / create_notebook"]
        Reply["Replies cite canonical links<br/>[Title](yi-note://vault/path#anchor)"]
    end

    subgraph Daemon["yi-agentd"]
        Proxy["client-mcp proxy<br/>Forwards permissionMode / readOnlyReview / cwd / cached projectName"]
        FsNb["fs.readNotebook / Output / writeNotebook<br/>Dedicated repo .ipynb channel (outputRef detachment)"]
    end

    subgraph Desktop["Desktop / yi-web (ClientHub)"]
        Notes["crates/notes (yi-notes)<br/>.md + .ipynb I/O / skinny index / lazy outputRef & lossless rehydration"]
        Preview["crates/client/preview.rs + api.rs<br/>preview.inline + persistent read-only sandbox shell routes"]
        DB[("notes.db sidecar<br/>note_sessions / history / pending_writes(+linkRole,docKind)")]
    end

    subgraph UI["Frontend App (Desktop / Web / Mobile)"]
        Chat["ChatMarkdown + ChatView<br/>a.md-note chips + persistent Artifact cards"]
        RightPane["SessionView Right FilePanel<br/>note: virtual tab (open first + anchor reuse)"]
        Workspace["NotesView Full Workspace<br/>(one-click button + back history)"]
        NB["Shared Notebook Engine (app/src/components/notebook/)<br/>Single active CM6 instance + 12+ MIME renderers"]
    end

    Prompt --> Tool --> Proxy --> Notes
    Notes <--> DB
    Notes -- "Compact top header + noteUrl/markdownLink" --> Reply
    Reply --> Chat
    Chat -- "Default click" --> RightPane
    RightPane -- "Click 'Open in Notes'" --> Workspace
    RightPane --> NB
    Workspace --> NB
    FsNb --> NB
    NB -- "Interactive mode: persistent shell + postMessage(spec)" --> Preview
```

---

## 3. Module 1: `.ipynb` Rendering & Editing (VS Code Parity)

### 3.1 VS Code Feature Parity Matrix

| Area | VS Code Official Capability | Implementation Design |
| --- | --- | --- |
| **Format** | nbformat v4.0–v4.5 (cell `id`, `attachments`, unknown `metadata`) + v3 read compat | Full nbformat v4 parser (v3 read conversion); normalize `string \| string[]` on `source`/`text`/`data[mime]`; generate valid unique nbformat 4.5 cell `id`s (`[a-zA-Z0-9-_]{1,64}`); preserve unknown metadata losslessly |
| **Cell Types & Perf** | `markdown` / `code` / `raw`; smooth scrolling on large notebooks | Dual-mode Markdown (render / edit on double-click or `Enter`, exit on `Shift+Enter`/`Esc`); **static Lezer highlight DOM for inactive code cells, lazily mounting a single CodeMirror 6 instance only for the focused cell**; Raw cell + `raw_mimetype` badge; `content-visibility: auto` |
| **Markdown & Math** | GFM, tables, task lists, KaTeX, inline HTML, `attachment:` images | Reuse `renderDiagramMarkdown` + KaTeX + Mermaid + `tableEnhance`, plus `cell.attachments` (`attachment:<name>`) base64 mapping and Vault relative images |
| **Stream Outputs** | Adjacent stream merge, ANSI SGR colors, `\r` progress overwrite & `\b`, line truncation (50 lines), Word Wrap | Extract `parseAnsi` from `StatusLine.tsx` into `app/src/ansi.ts` with `\r`/`\b` line buffer simulation; **merge only adjacent streams of the same `name` (`stdout`/`stderr`), never across `display_data`/`execute_result`/`error`** |
| **Error Outputs** | Colored `ename`/`evalue`/`traceback`, folding, copy | Render via `ansi.ts` with error styling and 1-click full traceback copy |
| **MIME Priority & Switch** | Ordered `displayOrder` + per-output **Change Presentation** | Built-in VS Code default MIME priority list plus per-output **`···` Change Presentation** menu |
| **Tier-1 Primary DOM MIMEs** | `text/markdown`, `text/latex`, `text/plain`, `application/json`, `image/*`, script-free `text/html` (Pandas DataFrames) | • `text/latex`: handle `$...$`, `$$...$$`, and bare `\begin{equation}`/`\begin{align}` in KaTeX;<br>• `image/*`: honor `metadata.{width,height,unconfined}` + Lightbox zoom/annotate/save;<br>• `image/svg+xml`: DOMPurify-sanitized `Blob -> <img>` (scripted SVG falls back to sandbox);<br>• `application/json`: collapsible JSON tree;<br>• script-free `text/html`: DOMPurify allowlist + Pandas light/dark table styling & horizontal scroll |
| **Tier-2 Sandboxed Interactive MIMEs** | Scripted `text/html`, Plotly (`vnd.plotly.v1+json/html`), Vega/Vega-Lite (`v1–v5`), GeoJSON, VDOM, `ipywidgets` | • **Static-first**: when an `image/png` fallback exists, render static image immediately with an "Interactive" toggle;<br>• **Dedicated persistent read-only sandbox shell routes + `postMessage` spec injection**: serve separate Plotly and Vega shell routes directly in `serve_preview_range` (`crates/client/src/api.rs`, covering Tauri `ahfs://`, Android `ipc_bridge`, and `yi-web` `/fsv/`) **outside** the 64-slot `preview.inline` LRU so they are never evicted and never uploaded over RPC; bundle offline shells on desktop/web while keeping Android APK lean (static fallback or explicit HTTPS CDN opt-in);<br>• **Scripted `text/html`**: reuse `preview.inline` + `sandbox="allow-scripts"` + explicit external CDN opt-in + 16-instance LRU hibernation;<br>• **Verified auto-height**: strictly check `event.source === iframe.contentWindow && channelId`, clamped to `[120, 1600]px`;<br>• **GeoJSON / VDOM**: safe zero-network main-DOM renderers;<br>• **`ipywidgets`**: graceful static snapshot/fallback banner |
| **Editing & Workbench** | Top toolbar (`+ Code`/`+ Markdown`/collapse/Clear All Outputs/Raw JSON/Export), per-cell insert/move/drag/convert/clear, Outline, Find | Full support; `NoteFindBar` supports Source/Output scope filtering; `NoteFloatingToc` indexes Markdown headings; kernel execution delegated to terminal/AI sessions ("Quote Cell to Chat") |

### 3.2 Large Output Detachment (`__yiOutputRef`), Consistency & Dual Channels

Avoids both `fsapi::MAX_READ = 1 MiB` and the 4 MiB Relay message limit while keeping edits fast:

1. **Server-Side Detachment & Lazy Loading**:
   - Threshold: `INLINE_OUTPUT_THRESHOLD = 128 KiB`, max notebook size `MAX_NOTEBOOK_BYTES = 20 MiB`, max single output `10 MiB`.
   - Oversized outputs are replaced with `{ "__yiOutputRef": { "id", "mime", "bytes", "sha256" } }`, keeping initial payloads `< 200 KiB` even for 20 MiB image-heavy notebooks.
   - Notes RPC: `notes.notebookOutput({ vaultId, path, refId, expectedEtag?, sha256? })`.
   - Repo FilePanel RPCs (`crates/proto` `methods` → `crates/yi-agentd/src/{fsapi.rs, server.rs}` → `crates/client/src/api.rs`): `fs.readNotebook`, `fs.readNotebookOutput`, `fs.writeNotebook` (keeping generic `fsapi::MAX_READ = 1 MiB` unchanged; graceful fallback to `fs.read` on older daemons).
2. **Three Hard Consistency Rules**:
   - **Original-disk `(refId, sha256) -> rawValue` map on save**: never rely on new post-edit cell indices, supporting drag reordering, top insertion, and duplicated cells sharing the same `refId`;
   - **`expectedEtag` / `sha256` validation on lazy fetch**: prevents loading mismatched images after background AI edits, returning `CONFLICT` to trigger auto-reload;
   - **Raw JSON skinny guard**: when detached `__yiOutputRef` placeholders exist, Raw JSON defaults to read-only skinny preview with an explicit "Load full raw JSON" toggle before allowing raw editing or copying.
3. **Skinny Indexing & History Hygiene**:
   - `VaultIndex::scan` (`crates/notes/src/notebook.rs`) indexes only Markdown/Code sources and truncated plain-text outputs (capped at `64 KiB`/file), never caching raw `.ipynb` JSON or base64 blobs in RAM.
   - `notes.db` `history` remains pure UTF-8 `TEXT`; `.ipynb` snapshots strip outputs `> 32 KiB` before insertion and retain at most 20 versions per notebook.

---

## 4. Module 2: Platform-Native AI Artifacts

### 4.1 Archive Conventions (Aligned with Major Agents)

- **Default location**: `<artifactVaultId || activeVaultId>/AI Artifacts/<project-slug>/<Title>.md` (or `.ipynb`), falling back to `AI Artifacts/General/` outside Git repos (worktrees normalize to the main repo via `git-common-dir`).
- **Clean metadata split**: concise YAML Frontmatter for `.md` (`title`, `project`, `artifact_type`, `tags: [ai-artifact, <type>]`), `metadata.yi_console` for `.ipynb`; machine session links (`role = "artifact"`) and history stay strictly in `notes.db`.
- **Configurable `NotesSettings`**: `artifactEnabled` (default `true`), `artifactVaultId?`, `artifactFolder` (default `"AI Artifacts"`), `artifactGroupBy` (`"project" | "date" | "flat"`, default `"project"`), `artifactWriteMode` (`"direct" | "followPolicy"`, default `"direct"`), `allowArtifactsInPlan` (default `true`).

### 4.2 Unified Multi-Agent Instruction Injection (Zero Restarts, Zero Conflicts, Full Compaction Coverage)

1. **Protocol**: Add optional `instructions: Option<String>` to `ClientMcp` (`crates/proto/src/lib.rs`, synced in `app/src/types.ts`).
2. **Aligned Fingerprint Granularity (KV Cache Safe)**:
   - Backend `launch_fingerprint` (`crates/yi-agentd/src/hub/mod.rs`) hashes only `(m.name, m.client_id, tool_names)` per `client_mcp` entry (excluding `instructions`, `offline`, and long tool descriptions);
   - Frontend `hasCurrentNotesMcp` (`app/src/notes.ts`) matches the same key tuple, and `mergeSessionNotesMcp` automatically strips `instructions` when `info.sideChat` is true.
3. **Strict Session-Type Gating**: `hub/mod.rs` injects `StartSpec.client_mcp_instructions` only when `is_structured_ai && info.review.is_none() && !info.side_chat && info.bot.is_none() && info.collab.is_none()`, preventing conflicts with Notes Copilot, read-only Reviews, Side-Chats, Bots, and Collab Workers.
4. **Universal Delivery & 5-Point Compaction Re-arming**:
   - MCP `initialize` returns `instructions`;
   - `adapters/mod.rs` `system_text(spec)` covers Claude / Codex / Pi;
   - `adapters/acp/mod.rs` introduces a single `rearm_post_compaction_notices()` wired into all **5** compaction/fallback paths (`acp/mod.rs`, `antigravity.rs`, `cursor.rs`, `kiro.rs`, `grok/dialect.rs`), plus first-turn delivery in `amp/adapter.rs`.
5. **Agent-Agnostic, Plan-Protocol-Safe Copy**: Zero concrete agent names or private paths (OCP compliant); instructs agents to store user-facing deliverables in `yi_notes`, iterate in place, cite `markdownLink` with a concise summary, preserve native plan-exit protocol interactions in `plan` mode, and fall back to inline Markdown if desktop notes are offline.

### 4.3 `yi_notes` MCP Enhancements, `plan`-Mode Policy & `confirm` Closure

1. **Async Context Forwarding**: `clientmcp.rs` forwards `cwd`, `projectName` (resolved via `spawn_blocking` + `GIT_OPTIONAL_LOCKS=0` + `cwd` cache), and `sessionTitle`.
2. **Actions & Compact Top Header**: Add `create_artifact`, `create_notebook`, `update_notebook`, `get_cell_image`; all read/write responses include a compact `< 300B` top `artifact` JSON object (`vaultId`, `path`, `title`, `docKind`, `artifactType`, `noteUrl`, `markdownLink`).
3. **Strict Precedence & `ArtifactsOnly` Tier**:
   - **`writePolicy == "readonly"` and `readOnlyReview == true` always override `artifactWriteMode == "direct"`**;
   - `ArtifactsOnly` (`plan` mode + `allowArtifactsInPlan`) allows creating artifacts strictly under `artifactVaultId` + `artifactFolder` and updating only notes inside `artifactFolder` linked to the current session via `note_sessions(role='artifact')` or a staged `pending_writes` create; blocks `delete`; always runs `detect_secret`.
4. **Full `confirm`-Mode Closure**:
   - Add `link_role` and `doc_kind` to `PendingWrite` / SQLite `pending_writes`;
   - `handle_ai_create` pre-allocates conflict-free paths avoiding **both** disk files and queued `pending_writes`;
   - `load_base_for_ai_edit` reads staged `create` proposals so consecutive `patch_text` calls stack cleanly;
   - Approving `"create"` fails with `notes.conflict` if a same-name file appeared on disk (never silently renaming and breaking emitted `yi-note://` links), and backfills `note_sessions(role = pw.link_role)` upon persistence;
   - `.ipynb` confirmation uses **cell-level structural Diffs** instead of raw JSON line diffs.

---

## 5. Module 3: Chat Link Navigation & Right-Pane-First Workbench (`note:` Tab)

1. **Scheme & Parsing**: `yi-note://<vaultId>/<encoded-rel-path>[#<encoded-anchor>]`
   - `util.ts` renders `yi-note://` as href-less interactive `a.md-note` chips (`data-note-vault`, `data-note-path`, `data-note-anchor` allowlisted in `CHAT_URI_SAFE_DATA_ATTR`), also supporting bare `yi-note://...` and backtick `` `yi-note://...` `` forms;
   - `chatFiles.ts` detects `file://` links inside mounted local Vault roots as a fallback to open in `note:` tabs.
2. **Reusing `FilePanel` (`note:` Virtual Tab)**:
   - `app/src/noteTabPath.ts`: `NOTE_PREFIX = 'note:'`, canonical key `note:<vaultId>/<encodedRelPath>` (anchor excluded from key so section jumps reuse the same tab);
   - `app/src/store.ts`: extend `openFileInPanel`'s 4th `opts` argument with `noteAnchor?: string` and `View`'s `notes` variant with `anchor?: string`;
   - `app/src/fileTabPredicates.ts`: add `OpenNoteTab` and exclude `note:` from all disk-file predicates so no remote `fs.stat`/`fs.read`/`git.diff` is ever sent;
   - Default click in a Session opens the right panel (auto-collapsing the internal tree); `Ctrl/Cmd + Click` or non-session clicks navigate straight to `NotesView`; mobile inherits `FilePanel` fullscreen overlay + `useBack`.
3. **Right-Side `NoteTabPane` & Persistent Artifact Cards**:
   - `NoteTabPane` provides a compact header with a prominent **"Open in Notes"** button, mode switcher, pending diff bar (including staged `create` preview), Quote-to-Chat, live sync on `notes.version`, in-place tab rename on `notes.changed`, and trash/offline recovery states;
   - `ChatView.tsx` uses a 3-tier resilient parser (`extractNoteArtifactMeta`) to render historical `notes_call` writes as persistent Artifact cards; `SessionView`'s activity bar and `SessionNotesTab` upgrade to right-pane-first + rich previews.

---

## 6. Phased Milestones (M1–M5)

- **M1 (Core Artifact Loop & Right-Pane Navigation)**: `ClientMcp.instructions` (fingerprint-safe / session-gated / 5-point ACP re-arm), `clientmcp.rs` cached `projectName`, `crates/notes` `create_artifact` + `plan` `ArtifactsOnly` + `confirm` closure + compact link headers, `yi-note://` parsing + `FilePanel` `note:` tab + `NoteTabPane` + `ChatView` persistent cards + `NotesView` anchor jump + Settings UI.
- **M2 (`.ipynb` Backend Engine & High-Fidelity Read-Only Renderer)**: `crates/notes/src/notebook.rs` + repo `fs.readNotebook`/`Output` + `app/src/ansi.ts` + `NotebookView` rendering all primary/rich static MIMEs across Notes, right-side `note:` tab, and FilePanel.
- **M3 (`.ipynb` Full Cell Editor)**: Single active CM6 lazy mount, dual-mode Markdown, toolbars & drag reorder, lossless `outputRef` rehydration save, Raw JSON skinny guard, cell-level structural diff, outline & scoped Find.
- **M4 (`.ipynb` Interactive Sandbox Visuals)**: Dedicated persistent read-only Plotly/Vega shell routes in `serve_preview_range` + `postMessage` spec injection + verified auto-height + 16-instance LRU hibernation + scripted HTML sandbox + desktop/Android bundle separation.
- **M5 (Testing, Windows E2E & Docs)**: Full Rust/Node test suites, `npm run build` (`i18n:check` + `styles-layers`), Windows Playwright E2E regression (screenshots to `%USERPROFILE%\Downloads`), and `docs/internals/` updates.
