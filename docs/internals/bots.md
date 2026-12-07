# Bots & YCP v1.0 Connectors

Always-on local orchestrating sessions ("Bots"), the background tasks they spawn, and the decoupled **Yi Connector Protocol (YCP v1.0)** gateway.

## Architecture: Daemon-Hosted Engine

- Both the **Bot Engine** (`crates/bots`, crate `yi-bots`) and the **YCP v1.0 Connector Gateway** run directly inside **`yi-agentd`** (`crates/yi-agentd/src/main.rs`).
- Desktop (Tauri), Mobile, and `yi-web` are pure thin UI clients: every connected host running `yi-agentd` exposes `bots.*`, `tasks.*`, `interactions.*`, and `connectors.*` directly over normal daemon RPC (`rpc(hostId, method, params)`), and pushes live events via `bots.event` notifications (`bots.changed`, `bots.notify`, `bots.attention`, `bots.interaction`, `bots.taskUpgraded`). There is no separate `yi-botd`, no desktop `Extension` hook, and no `client.call` / `clientMcp.*` relay proxy.
- `crates/bots` depends only on `yi-proto` and talks to `yi-agentd` through the `DaemonBackend` trait (`crates/bots/src/backend.rs`), implemented in-process by `HubBotBackend` (`crates/yi-agentd/src/bot_mcp.rs`).
- All Bot, task, event, rule, interaction, connector, binding, and outbox state is persisted in `<base_dir>/bots.db` (SQLite, WAL mode).
- Security boundary:
  - Bot and task sessions automatically mount the built-in daemon-local `yi_bot` (`bot_guide` + `bot_call`) or `yi_task` (`task_guide` + `task_call`), plus the progressive-disclosure external MCP gateway **`yi_mcp`** (`mcp_guide` + `mcp_call`) via `yi-agentd bot-mcp --session <sid> --server <yi_bot|yi_task|yi_mcp> --ticket-file <f>`, authenticated via per-session tickets bound to the AI tool's proxy PID (`proxy_access`).
  - `server.rs` blocks any local process descending from `yi-agentd` (`bot_mcp::spawned_by_daemon`) from calling `methods::is_bot_rpc` directly over IPC, calling `session.create` with a `bot` attachment, or calling `session.send` / `session.setSystemPrompt` targeting Bot/Task sessions—so AI tools can never bypass `yi_bot`/`yi_task`, reset `TurnTrust`, or self-approve interactions.
  - The YCP v1.0 gateway listens strictly on `127.0.0.1:<port>/ycp/v1` (default `19800`), rejects any HTTP upgrade containing a browser `Origin` header (`403 Forbidden`), requires `initialize` token auth (`ycp_v1_<id>.<secret>`, stored as SHA-256 in `bots.db`) within 10 seconds, and isolates every connector strictly to its bound Bots and granted scopes.

## Event Ingestion, L1 Rules & Autonomy Policy

1. **Multi-Bot Ingestion & Anti-Bleed Routing (`engine/inbox.rs`)**:
   - External connectors push CloudEvents-aligned `InboxEvent` batches via `inbox/push`. Each event is deduplicated atomically per `(connector_id, bot_id, event_key)`.
   - Only thread-scoped follow-ups (`thread.isThreadScoped == true` or `replyToId != null`) auto-attach to an existing active task on that thread; consecutive unthreaded DMs (`isThreadScoped: false`) never bleed into unrelated older tasks.
   - Senders matching `BotConfig.owners` for that connector are automatically elevated to `senderRole = "owner"`.
2. **L1 Deterministic Rule Engine (`crates/bots/src/rules.rs`)**:
   - Evaluated top-to-bottom before waking any LLM (zero tokens).
   - Supports matching on `connectors`, `eventTypes`, `channelTypes`, `channels`, `excludeChannels`, `senders`, `senderRoles` (including `bot` for alert-bot automation!), `addressed`, `keywords`, `excludeKeywords`, `regex`, and `meta`.
   - Actions: `drop` (`filtered`), `record` (`recorded`), or `route` (wakes the Bot with optional `policy` override, `hintSop`, `allowedTaskModes`, and `note`).
   - Dry-run rule testing is available via `bots.testRules` (both from UI and `yi_bot.test_rules`).
3. **Action Policy Matrix (`BotConfig.policy`) & TurnTrust**:
   - Eight fine-grained autonomy slots (`auto` / `confirm` / `deny`): `replyOwner`, `replyExternal`, `sendExternal`, `spawnReadonlyTask`, `spawnMutateTask`, `toolRead`, `toolWrite`, `toolDestructive`, plus per-tool overrides (`toolOverrides: BTreeMap<"server:tool", PolicyDecision>`).
   - `BotConfig.dryRun`: when enabled, external turns record intent (`EventDisposition::Observed`) without sending replies, invoking write/destructive tools, or spawning external-triggered tasks.
   - `TurnTrust` (`External < TaskReport < Review < Owner`) enforces config/memory safety in code. Direct owner turns in Yi Console always bypass confirmation gates (except sensitive `update_config` expansions, which create a persistent `config_change` Interaction).
4. **Chat-First Onboarding, Card-Free Timeline, Funnel & Automatic Owner Claim**:
   - Clicking `Bots +` (`newBot` in `BotsSection.tsx`) skips `NewSessionPage` completely and invokes `bots.create` directly (`cwd: ""` -> `~/.yi-console/bots/<id>`, localized default name, `onboard: true`), immediately opening the new Bot's chat session where the AI speaks first via a trusted `<onboarding>` prompt (instructed to reply directly without tool calls) to welcome and guide setup.
   - In Bot chat sessions (`info.bot.role == "bot"`), `ChatView` folds engine triggers, thinking, tool calls, intermediate pre-tool narration, and auxiliary cards into one collapsed-by-default single-line disclosure per turn (`BotProcessFold`), showing only human messages and each turn's final assistant reply (and hiding pure `<onboarding>` triggers altogether). Pending interactions render as a flat 1-line inline confirmation bar (`BotInlineActionBar`) whose expanded details stay flat and never duplicate action buttons.
   - `bots.funnel` returns today's message counts (`received`, `filtered`, `recorded`, `routed`, `autoDone`, `pending`) and recent events with resolved `matchedRuleName`, powering `TodayFunnelDrawer` and one-click rule corrections back into Bot chat.
   - When an external DM arrives for a connector with no configured `owners`, `engine/inbox.rs` creates a Yi-Console-App-only `claim_owner` Interaction (never dispatched to external outbox for security); confirming records the sender in `BotConfig.owners`, adds the connector to `BotConfig.notify`, and backfills empty `ownerOpenId`/`defaultChatId` on the connector config.

## Unified Human-in-the-Loop Interactions (`engine/interactions.rs`)

- All confirmations (`reply`, `send`, `tool`, `spawn_task`, `task_decision`, `config_change`, `confirm`) use a single persistent `interactions` table (`InteractionRow`) with atomic claim (`Store::claim_interaction`).
- Creating an Interaction simultaneously:
  1. Emits `bots.interaction` to Desktop / Mobile / Web UI (`InteractionCards` in `BotsSection.tsx`, `BotView.tsx`, `BotBoard.tsx`).
  2. Enqueues `action: "confirm"` outbox envelopes to every connector in `BotConfig.notify`. Connectors declaring `outbox.interactive` render rich native cards (e.g. Feishu Interactive Cards); plain connectors receive an automatic numbered plain-text fallback carrying `[int_xxxxxxxxxx]`.
- Resolving an Interaction from Yi Console (`interactions.resolve`) OR from an external connector (`interactions/resolve`, verified against `interactions:resolve` scope AND `BotConfig.owners`):
  - Executes the approved action (with optional inline `editedText` / `comment` / `optionId`).
  - On `decision == "allow_always"`, automatically promotes the matching `policySlot` to `auto` so future identical actions run autonomously.
  - Enqueues `action: "update"` outbox envelopes for connectors declaring `outbox.update` (using the `externalMessageId` recorded at `outbox/ack`) so Feishu cards immediately update to reflect completion.

## YCP v1.0 Gateway & Transactional Outbox (`crates/bots/src/ycp/`, `engine/outbox.rs`)

- **Two Transports, One Handler**: `ycp/connection.rs` drives identical bidirectional JSON-RPC 2.0 sessions over both:
  - **Standalone Loopback WebSocket** (`ws://127.0.0.1:<port>/ycp/v1`, writing discovery file `<base_dir>/connector-gateway.json`).
  - **Managed Stdio Subprocess** (`mode == "managed"`): supervised by `yi-agentd` with exponential backoff, injecting `YCP_TRANSPORT=stdio`, `YCP_CONNECTOR_ID`, `YCP_TOKEN`, `YCP_GATEWAY_URL`, and `YCP_CONFIG_JSON`.
- **Transactional Outbox (`ycp_outbox`)**: idempotent enqueue (`idempotency_key`), live push via `notifications/outbox/deliver`, pull fallback via `outbox/pull`, lease-token `outbox/ack` / `outbox/nack` / `outbox/extend`, automatic lease reclamation on `tick` (30s), and UI retry via `connectors.retryOutbox`.
- **Standard MCP Exposure & Progressive Disclosure (`crates/bots/src/ycp/mcp_client.rs`, `yi_mcp`)**:
  - YCP never bridges tool calls (`tools/call` does not exist in YCP). Connectors declare standard MCP servers (`http` / `sse` loopback URLs or approved `stdio` commands) in `initialize.mcpServers` and hot-update them via `notifications/mcp/list_changed`.
  - AI CLIs see only the 2 compact `yi_mcp` tools (`mcp_guide`, `mcp_call`) by default (progressive disclosure): `mcp_guide()` lists online bound servers (`mcp:expose` scope), `mcp_guide(server)` fetches a compact tool directory over standard MCP `tools/list`, and `mcp_guide(server, tool)` returns the full `inputSchema` and effective `ActionPolicy`.
  - `mcp_call` infers risk directly from standard MCP `annotations.readOnlyHint` / `destructiveHint`, enforces `ActionPolicy` (`auto` / `confirm` / `deny`) with Feishu/App confirmation cards on `confirm`, and hot-reloads connector restarts/port changes without restarting Bot or Task sessions.
- **Built-in Connectors (`crates/bots/src/builtin/`)**: lightweight in-process `schedule` (5-field local cron), `system-events` (daemon session lifecycle transitions), and `app-channel` (`"app"` native notifications). Built-ins live on Bot Details rather than cluttering the external app directory.
- **Manifest Discovery, Bundled Official Connectors, Live Test & Extension Install (`ycp/bundled.rs`, `connectors.test`, `connectors.install`)**: First-party connectors (`feishu-bot`, `example-echo`) plus `extensions/sdks/python/yi_connector.py` are embedded into `yi-bots`/`yi-agentd` via `include_str!` and materialized version-stamped into `<base_dir>/bundled-extensions/` on engine startup and discovery (refusing symlinks, pruning removed bundled connector directories on upgrade; user overrides in `<base_dir>/extensions/connectors/` always take precedence). `manifest.json` supports `group` / `groupName` (merging variants of the same app under one card), `developerOnly`, guided `setup` steps, bundled relative `.svg`/`.png` icons (`iconData` data URLs, <= 64 KiB), live `<cmd> --check-config` credential testing (`connectors.test`, refusing request `command`/`cwd` overrides for existing connectors), and installing extensions from a local directory or restricted `https://`/`ssh://` Git URL (`connectors.install`, using `GIT_OPTIONAL_LOCKS=0` with `protocol.ext.allow=never`, `protocol.file.allow=never`, `core.symlinks=false`, `core.hooksPath=/dev/null`, and `submodule.recurse=false`).

## Tasks, SOPs, Routines, Transparent Markdown Memory, Look Around & Hand-to-Bot

- Tasks run on the local host with `worktree`, `repo` (read-only, upgradeable in-place to `worktree`), or `scratch` modes, with optional `browserUse` (`yi_browser`, enabled by default) and `computerUse` (`yi_computer_use`, opt-in).
- **Dynamic anti-injection fences & inline `offer_connector` (`engine/helpers.rs`, `engine/tools.rs`, `BotChatCards.tsx`)**:
  - `fence_quoted_text()` wraps untrusted external event text and injected memory notes in dynamically widened `<<<...` / `>>>...` delimiters (`max(3, max_run + 1)`), paired with sanitized `[YiConsole: ...]` provenance headers outside the fence.
  - During Owner turns, Bots can emit `EventBody::ConnectorOffer` via `yi_bot.offer_connector(app, reason?)` (rate-limited to 2/turn), rendered outside `BotProcessFold` as an inline card that opens `ConnectAppModal` pre-selected & pre-bound to that Bot, flips in-place to Connected when bound, and pushes a trusted `<connector-connected>` continuation notice.
- **Transparent Markdown Bot Identity & Memory (`memory_files.rs`, `engine/memory.rs`, `BotMemoryDrawer.tsx`)**:
  - Each Bot's home directory (`~/.yi-console/bots/<id>/`) stores plain Markdown `SOUL.md`, `MEMORY.md` (200-line index cap, dated bullets with `Rule:`/`Prefers:`/`Decided:`/`Lesson:`/`Fact:` tags), `memory/<topic>.md`, `memory/archive.md`, and model-free monthly task journals (`memory/journal/YYYY-MM.md`, appended automatically when tasks settle).
  - Tamper-proof audit & 1-click Undo snapshots live outside the Bot directory at `~/.yi-console/bot-memory-history/<botId>.json` (90-day retention, secret rejection). Turn-end reconciliation restores silently deleted baseline lines via CommonMark fence/anchor parsing and stamps ` · from: <source>` on non-owner additions; external edits hot-sync via SHA-256 fingerprint deltas without restarting the AI CLI.
  - **Overnight Tidy-Up (`BotConfig.tidyUp`, enabled by default)**: runs tool-free in the staggered local `03:00–08:00` window only when idle and `memory_dirty`, preserving all protected (`Rule:`/`Prefers:`/`Decided:`/undated/standing-rule) lines, enforcing a `<= 25%` loss cap, writing archive/journal before committing `MEMORY.md`, and emitting `EventBody::BotMemoryReceipt` with 1-click Undo (`bots.memoryFiles`, `bots.saveSoul`, `bots.saveMemoryFile`, `bots.memoryUndo`, `bots.memoryTidyNow`).
- **Hard Read-Only Look Around & Up Next (`engine/look_around.rs`, `BotSuggestionsDrawer.tsx`)**:
  - Opt-in per Bot (`BotConfig.lookAround.enabled == false` by default). Combines deterministic local scans (idle `needsYou`/`ready` tasks, unanswered addressed events, dirty git workspaces) with an optional read-only Bot turn where every mutating `yi_bot` action and non-`read` `yi_mcp` tool is hard-denied in code.
  - Produces up to 5 open `bot_suggestions` rows per Bot (3-day TTL, 30-day dismissal suppression, 10-failure auto-pause), surfaced quietly via a `bot-strip` pill, right drawer (prefilling the Composer without auto-sending), and `BotBoard` (`bots.suggestions`, `bots.suggestionAction`, `bots.lookAroundNow`).
- **Hand to Bot — In-Place Session Adoption (`bots.adoptSession`, `bots.releaseSession`, `AdoptSessionModal.tsx`)**:
  - Adopts any regular standalone structured AI session in-place via `session.setBot` without restarting its process or losing history, delivers a trusted `<adopted>` turn (rolling back cleanly on error), protects adopted worktrees/sessions from automated `tidy_tasks` cleanup, and supports 1-click Release back to standalone mode.
- SOPs (`BotConfig.sops`), zero-restart `<sops>` / `<sops-updated>` sync, SOP pre-review (`reviewing` state), and scheduled `routines` continue to operate inside `crates/bots/src/engine/`.
- Multi-language SDKs and official connectors live in `extensions/` (`sdks/{python,typescript,go}` and `connectors/{example-echo,feishu-bot}`), and the protocol contract + conformance test suite live in `protocol/ycp-v1/`.
