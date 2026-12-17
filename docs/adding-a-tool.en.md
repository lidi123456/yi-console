# Adding a new AI Agent

中文：[接入新的 AI Agent](adding-a-tool.md)

This document lists what it takes to integrate a new AI Agent (say Gemini CLI, OpenCode, or a custom ACP agent) so that it works the same way as the existing Claude Code, Codex, Cursor, Kiro, Qoder, CodeBuddy, Antigravity, OpenCode, and Pi integrations.

The engine is built around the **`AiAgent` trait + declarative capabilities (`AgentCapabilities` / `AgentAuthSchema`) + `AgentRegistry`**: neither `hub/`, `server.rs`, nor the shared ACP loop (`adapters/acp/{mod.rs,dispatch.rs}`) branches on concrete agents, and the frontend reads `HelloResult.agents` dynamically. Capabilities the agent lacks simply stay `false`/omitted in `capabilities()` so the UI omits entry points or shows clear guidance. Go through the acceptance checklist at the end item by item.

## 0. Choose the integration method

| What the agent offers | Approach | Reference |
|---|---|---|
| Any standard ACP CLI (no Rust code needed) | Configure directly in Host Settings → Custom ACP Agents (`acp:<slug>`) | `acpPresets.ts`, `agents/custom_acp/` |
| Built-in ACP (Agent Client Protocol, `xxx acp` / `xxx --acp`) | **Preferred.** Implement `AiAgent` under `crates/yi-agentd/src/agents/<name>/` and `AcpDialect` in `crates/yi-agentd/src/agents/<name>/dialect.rs` to reuse `adapters/acp/{mod.rs,dispatch.rs}` without touching `adapters/acp/` | `agents/codebuddy/dialect.rs` (and existing dialects in `adapters/acp/{cursor,kiro,qoder,antigravity,opencode}.rs`) |
| Its own structured protocol (stream-json, a JSON-RPC app-server, etc.) | Write a standalone adapter under `crates/yi-agentd/src/agents/<name>/adapter.rs` and implement `AiAgent` | `agents/claude/`, `agents/codex/`, `agents/pi/` |
| Only an interactive UI | Terminal mode only (implement `AgentTerminal`) | `adapters/pty.rs` |

A built-in agent usually needs both modes: **chat mode** (structured; Yi Console draws the UI) and **terminal mode** (the agent's own UI running in tmux / a pseudo-terminal). Switching between the two must **continue the same session**.

## 1. Basic registration (required)

| What | Where |
|---|---|
| Vertical agent module: define `pub(crate) const ID: &str` and `BINARY_NAMES: &[&str]`, implement `AiAgent` (`id`, `display_name`, `capabilities()`, `detect_info()`, `start_structured()`, `resolve_program()` via `tools::resolve_agent_binary`, `native_memory_sources()`, `forget_probes()`, `pre_send_check()`, `native_statusline()`, etc.) plus optional domain sub-traits (`AgentModelPolicy`, `AgentTerminal`, `AgentHistory` in `agents/<name>/history.rs`, `AgentProbe` in `probe.rs`, `AgentAccountDriver` (with `auth_schema()`) in `accounts.rs`, `AgentProviderAuth` in `provider_auth.rs`, `AgentSkills`, `AgentStatsSource` in `stats.rs`, `AgentSubagentLog`), and register one line in `AgentRegistry::new(...)` | `crates/yi-agentd/src/agents/<name>/`, `crates/yi-agentd/src/agents/mod.rs` |
| **Do NOT touch frozen v1 protocol layers**: `ToolKind` (`crates/proto/src/lib.rs`), `crates/proto/src/agent.rs`, and `crates/client/src/compat.rs` are frozen for v1 compatibility only. New built-in agents use open `AgentId` strings (`legacy_tool_kind() -> None`) and work end-to-end with zero protocol changes | _(no edit required)_ |
| ACP dialect (launch args, `probe_args()`, env overrides, startup timeout, background polling, steering, and JSON-RPC hooks) | `crates/yi-agentd/src/agents/<name>/dialect.rs` (`impl AcpDialect`; do **not** add concrete agents to `adapters/acp/`) |
| Optional frontend offline fallback capabilities (live v2 hosts override via `hello.agents` + `AgentInfo.displayName`/`color`; never expand frozen v1 `ToolKind` or `TOOL_LABEL`) | `app/src/types.ts` (`OFFLINE_BUILTIN_CAPS`) |
| **Official brand SVG logo & theme token (required)**: every built-in agent must render its own official vector brand logo centered inside the 24×24 rounded `TILE` (prefer `@lobehub/icons` MIT assets or official brand SVGs), **never** falling back to a plain letter/monogram avatar (letter fallback is reserved for custom ACP or unknown agents); also add `--c-<id>` in `tokens.css` aligned with the backend `AgentInfo.color` | `ToolBadge` in `app/src/components/Icon.tsx`, `app/src/styles/tokens.css` |
| Bilingual UI copy if the agent introduces new agent-specific keys (keep existing `errors.json` keys and `{{tool}}` placeholders intact) | `app/src/locales/{zh,en}/*.json` (verified by `npm run i18n:check`) |

> Permission modes, terminal/effort/offline-history/account/provider-auth/quota/usage-source/update/native-memory capabilities are declared by `AiAgent` and published via `hello.agents`. Do **not** add concrete agent branches to `crates/proto/`, `crates/client/src/compat.rs`, `hub/`, `adapters/acp/{mod.rs,dispatch.rs,dialect.rs}`, `tools.rs`, `history.rs`, `skills.rs`, `mcp.rs`, `memory/store.rs`, `review_service.rs`, `crates/bots/src/backend.rs`, or frontend business components (`AccountManagerModal`, `McpSettingsCard`, `SettingsView`, `HostToolsSection`, `HistoryView`, `ContinueCliModal`, `SubagentTab`, `StatsView`, `perm.ts`, `chat.css`) — all are enforced by static word-boundary architecture guards.

## 2. Chat mode (the adapter)

An adapter is a tokio task that owns the tool's child process: it receives `AdapterCmd` on `rx` and translates the tool's output into unified events for the `Emitter`. **Never write to the database directly**; every event is persisted and broadcast through the `Emitter`.

### 2.1 Commands to handle (`AdapterCmd`, defined in `adapters/mod.rs`)

| Command | Requirement |
|---|---|
| `Send(Prompt)` | Send one turn of user input. With images: inline them if the tool supports it (for ACP, check `promptCapabilities.image`); otherwise return a clear error |
| `Interrupt` | Interrupt the current turn (`session/cancel` in ACP); a `TurnEnd` must follow |
| `SetModel` | Switch model, effective next turn (`session/set_model` in ACP). On failure emit an `Error`, so the UI isn't stuck on "switching" |
| `SetPermissionMode` | Switch while running if possible (`session/set_mode` in ACP). If a restart is required, declare `capabilities().bypass_restart` (`OnEnter` / `OnToggle`) so the hub restarts the process automatically |
| `SetEffort` | Thinking level. Declare `capabilities().effort = true` and `Hub::set_effort` enables it automatically—no hub branch needed |
| `Permission` | Answer an approval or a question (see 2.4) |
| `StopTask` | Stop a background task (only if the tool has background tasks) |
| `Kill` | End the process; emit nothing afterwards |

### 2.2 Events and state to emit (`Emitter`, defined in `hub/emit.rs`)

| Method / event | When |
|---|---|
| `external_id(id)` | As soon as the tool's session id is known (the result of `session/new` / `session/load` in ACP). Resuming, mode switching and history import all depend on it, so it's mandatory |
| `status(...)` | starting → idle / running / waiting_permission / error |
| `EventBody::UserMessage` | Emitted by the hub; adapters must not duplicate it. Only when replaying history does the adapter convert the user messages the tool replays into it |
| `AssistantDelta` / `ThinkingDelta` | Streaming text (transient events with seq 0, not persisted) |
| `AssistantText` / `Thinking` | The complete content when a block of text ends; this is authoritative |
| `ToolCall` / `ToolResult` | Tool calls and results. `name` is the tool's original name (ACP takes it from `_meta.<tool>.toolName`, see `meta_tool_name`), and `input` should keep the original arguments where possible; the frontend builds summaries from them |
| `PermissionRequest` / `PermissionResolved` | Approvals (see 2.4) |
| `Plan` | Task lists (see 2.6) |
| `TurnEnd` | **Must be emitted for every turn**, including failed and interrupted ones. Queued messages and permission-mode restarts are triggered by it (`after_turn`) |
| `Usage` / `context(%)` | Tokens, cost / credits, context ratio; report whatever is available (see section 6) |
| `models(list)` / `model(id)` | Available models and the current model |
| `commands(list)` | Slash command and skill list (`available_commands_update` in ACP; tag skills with `kind: "skill"`, `scope`, and `displayName` where available, see 2.7) |
| `permission_mode(mode)` | The tool changed its own permission mode (e.g. leaving plan after planning). Report unknown modes as is |
| `Compact` | Context compaction started, done, failed (see 2.7) |
| `Error` / `System` | Errors and system notices. Error messages must be understandable (see 2.8) |
| `title_if_empty` | Report it if the tool provides a session title |
| `exited(msg)` | The process exited; include the reason on abnormal exits |

### 2.3 Resuming and replaying history

- **When `StartSpec.resume` is set, continue the existing session** (`session/load` in ACP).
- **When `StartSpec.replay` is true, record the history the tool replays into the event log** (sessions imported from tool history); when false, drop everything replayed, or it would be duplicated.
- **`replay_skip`**: when switching from terminal back to chat mode, only record what comes after the first N user messages. See the `replay_users` counter in `adapters/acp/mod.rs` and `dispatch.rs`.
- **When the tool can't find the session** (created and exited without anything said, so the tool never saved it), start a new one instead of getting stuck on an error. See `is_missing_session`.
- **When the session is held by another process**, say who holds it. See Kiro's `kiro_lock_holder`.
- **If the agent's session files can be read offline** (Claude, Codex, Qoder, OpenCode, Pi), set `capabilities().history.local_readable = true` and implement `AgentHistory::read_offline` (plus `read_limited` if needed); the hub imports them directly on session creation without any concrete agent branch in `hub/`.

### 2.4 Approvals and questions

- Permission modes are normalized to `default / acceptEdits / auto / plan / bypass`; only expose the ones the agent really supports by declaring `permission_modes` (for both chat and terminal) in `AiAgent::capabilities()`. `app/src/perm.ts` renders directly from `AgentCapabilities.permissionModes` (keep offline fallbacks in `app/src/types.ts` and v1 synthesis in `crates/client/src/compat.rs` in sync).
- Approval requests become `PermissionRequest`, keeping the option ids the tool provides. When auto-approving, prefer "allow once" and avoid options that change the tool's own mode (Qoder's "allow for this session" switches it to acceptEdits).
- Questions from the tool to the user go the same way: `PermissionRequest` carries `questions`, with options fixed to `answer` / `skip`. See Claude's AskUserQuestion and Cursor's `cursor/ask_question`. Tools without a question mechanism that just ask in their reply text (Kiro) can be recognized in the frontend and given a clickable card (`ChatView.tsx`).

### 2.5 Sending while the AI is replying

`session.send` with `queue: true`:
- If the agent supports injecting messages mid-turn (Claude via stdin, Codex via `turn/steer`, or `AcpDialect::supports_mid_turn_steer` / `send_mid_turn_steer`), declare `capabilities().mid_turn_steer` (`SteerCapability`, including `allow_slash`, `allow_images`, `allow_while_waiting_perm`) and the hub + UI enable it automatically without any `hub/` branch.
- Otherwise leave `SteerCapability::default()`: the hub queues the message and sends it after the turn ends.

### 2.6 Task lists

If the tool has todos / plans:
- Standard forms (ACP `plan`, Codex `turn/plan/updated`) are converted into `EventBody::Plan` in the adapter.
- Lists maintained through tool calls (Kiro `todo_list`, Claude `TaskCreate` / `TaskUpdate`) are parsed in `PlanTracker` in `app/src/plan.ts`, and the tool names are added to `PLAN_TOOLS` (so those calls themselves aren't shown in the timeline).

### 2.7 Slash commands, Skills, /clear, /compact

- **Unified `/` UX**: All tools surface built-in, project, and user skills inside the composer's `/` menu under a dedicated "Skills" group (`kind: "skill"`), inserting `/<skill-name> ` so users never need tool-specific prefixes (`$`, `@`, etc.).
- **Reporting & classification**:
  - Prefer reading commands and skills directly from the tool's protocol (`available_commands_update` in ACP; parse `_meta.type == "skill"` and `_meta.source` as CodeBuddy does, description suffix tags as Cursor does, or dedicated RPCs like Codex `skills/list` / `skills/changed`).
  - When an agent omits skills from its ACP notification (e.g. Kiro's `_kiro.dev/commands/available`) or when a session is still cold (process not started), implement `AgentSkills` in `agents/<name>/mod.rs` (reusing scanning/classification helpers in `crates/yi-agentd/src/skills.rs`): this powers zero-latency cold-session skill listing and lets `classify_commands` separate skills from commands when the protocol provides no metadata.
- **Per-repo and per-account command cache**: `Hub::tool_commands` (`command_cache_key`) caches command lists per `(agent_id, cwd, scope)` so one repository, account, or custom ACP instance never leaks skills into another; agents with a dedicated discovery RPC can also implement `AgentProbe::has_cold_commands_probe` / `probe_cold_commands` for on-demand cold-session probing (see Codex).
- **Host skills under isolated accounts**: If an agent isolates multi-account runs with its own config directory env var (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `QODER_CONFIG_DIR`), keep host user skills accessible—either through a protocol extra-root API (`skills/extraRoots/set` in Codex) or in `agents/<name>/accounts.rs` by safely linking host `skills` / `commands` directories via `sync_host_skill_links` / `unlink_dir_link` in `accounts.rs`.
- **Turn semantics (control slash commands vs. skills)**:
  - Control commands (`/clear`, `/compact`, `/review`, `/init`, etc.) skip Git checkpoints, temporary worktree auto-rename, and Bot routing (`bots.send`).
  - `/<skill>` prompts are work turns: once recognized by `deliver.rs` (`is_skill_invocation`), they keep Git checkpoints and worktree auto-rename. Agents that natively require `/` at character 0 declare `capabilities().slash_commands.skill_at_zero = true` so `pending_handoff` and Bot sync blocks (`Composer.tsx`, `bots::send_owner_message`) defer until the next ordinary message; agents with another trigger syntax (Codex) set it to `false`, route `/<skill>` through `bots.send`, skip wrapper blocks in `handoff_body_start`, and rewrite it to `$<skill>` + `UserInput::Skill`.
- `/clear` is handled by the hub (events cleared, `external_id` reset, a new session next time); adapters don't need to do anything.
- `/compact` is equivalent to sending a `/compact` message. If the agent doesn't understand `/` commands, translate it to the matching API in the adapter (see `start_turn` in `agents/codex/adapter.rs`). Emit `EventBody::Compact` when compaction events are available; declare bubble-hiding and idle-compact support via `capabilities().compact` and note any quirks in `docs/internals/tools.md`.

### 2.8 Error messages

- Not logged in: provide the login command to run on that machine via `AcpDialect::login_command` / `format_auth_error` (or `AgentInfo.login_hint`).
- Agents that don't report failures as JSON-RPC errors (CodeBuddy uses `stopReason: refusal` + `_meta`) extract the error explicitly inside their `AcpDialect` (see `CodebuddyDialect`'s `meta_error`).
- When the agent only says something like "Internal error", try to find the real cause (session held elsewhere, session not found, version too old).
- Daemon runtime logs and fallback messages are in English; user-facing errors and system notices carry structured `key` + `params` (`ErrorDetail` / `EventBody`) mapped to bilingual UI copy via `app/src/locales/{en,zh}/errors.json`.

### 2.9 Images in replies

Chat mode should tell the model "reference absolute paths on the host as Markdown images in replies and the client will display them":
- The content is `adapters::IMAGE_HINT`.
- If the agent has a system prompt entry point, pass it there: Claude uses `--append-system-prompt`, Codex uses `developerInstructions`.
- If it has none, skip it for now and note that in `docs/internals/tools.md`.

## 3. Terminal mode

| What | Where / notes |
|---|---|
| Launch arguments and permission flags for the interactive UI: implement `AgentTerminal` (`interactive_args`, `pins_session_id`, etc.) in `agents/<name>/mod.rs` and set `capabilities().terminal = true` | `agents/<name>/mod.rs`, `adapters/pty.rs` |
| Whether a session id can be pinned on first launch (`--session-id` for Claude, Qoder, CodeBuddy): return `true` from `AgentTerminal::pins_session_id()` and implement `AgentHistory::session_exists` | `agents/<name>/mod.rs` |
| If the id can't be pinned, `Hub::guess_terminal_session` uses `AgentHistory::list_history` automatically to pick the newest unclaimed session in the same directory created after this session | `hub/terminal.rs` (no per-agent branch needed) |
| If chat and terminal mode store sessions separately, migrate them in `AgentHistory::on_mode_switch` (see Cursor's `cursor_handoff`) | `agents/<name>/mod.rs` |
| If the session stays held by a background service after exit so chat mode can't continue it, pass the flag via `AiAgent::prepare_launch` (see Codex's `--no-daemon`) | `agents/<name>/mod.rs` |
| The command copied by "Continue in terminal" | `capabilities().resume_cli_template` (e.g. `"claude --resume {id}"`) |
| Permission modes in terminal mode | same as 2.4 (`capabilities().permission_modes.terminal`) |

## 4. History sessions

| What | Where |
|---|---|
| List history sessions (title, directory, time, id): implement `AgentHistory::list_history` in `agents/<name>/history.rs` and declare `supported` / `local_listable` / `local_readable` in `capabilities().history` | `agents/<name>/history.rs` (format-level JSONL primitives in `agents/common/projects_jsonl.rs`; generic orchestration in `history.rs`) |
| Read the full conversation (if readable offline), for import and viewing | `AgentHistory::read_offline` / `read_limited` (see Claude, Codex, OpenCode, Pi) |
| Path of the session log file, needed by "Continue with another tool" | `AgentHistory::session_file` |
| Notes on the log format, for the agent taking over | `capabilities().handoff_format_hint_key` (consumed by `app/src/handoff.ts`) |
| Replaying on resume after a failed first load of an imported session (held elsewhere, not logged in) | `Hub::needs_history_replay` checks `AgentHistory::needs_replay_when_empty` automatically—no hub branch needed |

## 5. Models, accounts, and quotas

- **Model list (`agents/<name>/probe.rs` + `crates/yi-agentd/src/probe.rs`)**: implement `AgentProbe` (ACP agents can implement `AcpProbeDialect`). Start the CLI once (working directory `<base>/probe`), read the models, and clean up any empty probe session if it would pollute history (e.g. `session/delete` for Qoder / OpenCode, `_kiro/session/delete` for Kiro). Implement `AgentModelPolicy` if the agent needs custom model-list normalization or effort merging.
- **Multi-account & provider auth (`agents/<name>/accounts.rs` / `provider_auth.rs`)**: implement `AgentAccountDriver` (`auth_schema()`, `keyring_spec()`, `host_auth_paths()`, `resolve_launch()`, `login_command()`, etc.) or `AgentProviderAuth` and declare `capabilities().auth_mode` (`accounts` / `providerAuth`); the shared `accounts.rs`, `account_login.rs`, `provider_auth.rs`, `keyring.rs` engines and frontend dialogs adapt automatically.
- **Account quota**: implement `AgentProbe::probe_quota_raw` in `agents/<name>/probe.rs` and set `capabilities().quota = true` (reuse `agents/common/chatgpt_wham.rs` for ChatGPT OAuth Wham endpoints). `probe::quotas_for_registry`, `StatsView.tsx`, `UsageDialog.tsx`, `StatusLine.tsx`, and `AccountManagerModal.tsx` all enable quota UI purely from `capabilities.quota`—no hardcoded tool list.

## 6. Usage statistics (`agents/<name>/stats.rs` + `crates/yi-agentd/src/stats.rs`)

- If the agent logs tokens / cost per request locally (Claude, Codex, Antigravity, Qoder, CodeBuddy, OpenCode, Pi), implement `AgentStatsSource` in `agents/<name>/stats.rs` to plug into the shared file-mtime cache and aggregator in `stats.rs`, and declare `capabilities().session_usage_mode` (`tokens` / `credits` / `none`). Direct terminal use is counted too, while `usage_log` only supplies fields missing from local logs to avoid double counting.
- If there are no local logs, rely on the `Usage` events reported by the adapter (only sessions inside Yi Console are counted), and document the accounting rules in `docs/internals/tools.md`.
- Context ratio: ACP's standard `usage_update`, or wherever the agent keeps it privately (Qoder's `context_usage_ratio`, Cursor's `store.db`).

## 7. Chat display compatibility (normalize in backend, never branch in `ChatView.tsx`)

- **Do not add agent-specific branches or tool-name tables to `app/src/components/ChatView.tsx`**.
- **ACP agents**: `adapters/acp/dispatch.rs` falls back to the standard ACP `kind` field (`execute`, `edit`, `read`, `search`, `fetch`, ...) and converts ACP `diff` blocks directly into `FileDiff`. Unwrap provider-specific command/output wrappers inside your `AcpDialect` (`format_command_text`, `format_raw_output_text`, `on_tool_call_done`).
- **Standalone adapters**: normalize tool names to unified names (`Bash`, `Read`, `Update`, `Write`, `Grep`, `Glob`, `WebFetch`, ...) and unwrap command stdout/stderr/exit codes before emitting `EventBody::ToolCall` / `EventBody::ToolResult`.
- Unknown tools automatically display their raw name and fall back to the first 3 lines of output.

## 8. Documentation and tests

- `docs/internals/tools.md`: add an entry on what's special about the tool (integration method, session file location, how it differs from the others) and which features it doesn't support.
- Unit tests: protocol parsing, error detection and history file parsing, using samples cut from real output (see `adapters/acp/tests.rs`).
- Do end-to-end tests in an isolated environment (`YI_CONSOLE_HOME=<temp dir>`); leave `~/.yi-console` alone.

## 9. Acceptance checklist

Chat mode:
- [ ] Create a session and send a message; text and thinking stream in, and the turn ends normally
- [ ] Tool calls show unified names and summaries in the timeline; file edits show a diff
- [ ] Sending images works, or says it isn't supported
- [ ] Interrupt stops the turn and the status returns to idle
- [ ] Sending while the AI is replying either injects or queues, and no message is lost
- [ ] Approvals behave correctly in each permission mode, the UI lists only supported modes, and switching modes while running works
- [ ] Questions (if the tool has them) can be answered and skipped
- [ ] Switching models works; the model list is available when creating a session
- [ ] Slash commands appear in the menu; `/clear` and `/compact` work
- [ ] Skills appear under the `/` menu's "Skills" group (including cold sessions and isolated multi-account runs), and `/<skill>` invocations execute properly while keeping Git checkpoints and Bot routing
- [ ] Task lists show in the timeline and above the input box
- [ ] Usage and context ratio are shown (omitted when unavailable, never wrong)
- [ ] After the process ends, sending a message continues the original session; this also works after idle release
- [ ] Not logged in, session not found and session held elsewhere all produce understandable messages

Terminal mode:
- [ ] Opening, closing and reopening continues the same session
- [ ] Switching chat → terminal → chat loses and duplicates nothing
- [ ] Terminal sessions reattach after a daemon restart (tmux)

History and the rest:
- [ ] The history page can list, view and continue sessions (including resuming after a failed first load)
- [ ] "Continue with another tool" can hand this tool's log to other tools and take over theirs
- [ ] Usage and quota are shown correctly, and the explanatory text states what is counted
- [ ] Renders the agent's own official SVG brand logo (not a letter monogram fallback), and badge/colors look right in light and dark; both the Chinese and English UI are correct
- [ ] The executable is found on Windows, Linux and macOS
- [ ] `docs/internals/tools.md` is updated
