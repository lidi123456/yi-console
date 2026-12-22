# AGENTS.md

See [README.md](README.md) for an overview and usage. This file has the project map and the rules that break things when ignored; details per area are in `docs/internals/` (read the relevant one before changing that area).

## Map

- `crates/proto`: the single source of truth for the protocol (`PROTOCOL_VERSION = 2`). `agent.rs` defines open `AgentId` (zero concrete built-in names, guarded by `agent_proto_contains_zero_concrete_agent_names`), `SessionKind`, `AgentCapabilities`, `AgentInfo`, and `AgentAuthSchema`; `lib.rs` defines `methods` (`agents.*` plus legacy `tools.*`/`acp.*` compat aliases) and wire types with bidirectional v1/v2 serde compat (`ToolKind` is frozen strictly for v1 compat—never add new agents to it). To add a method, first add a constant in `methods`, then extend the dispatch in `crates/yi-agentd/src/server.rs`; the frontend types in `app/src/types.ts` are kept in sync by hand.
- `crates/yi-agentd/src/hub/`: the session state machine (`mod.rs`, `deliver.rs`, `emit.rs`, `worktree.rs`, `models.rs`, `failover.rs`, `terminal.rs`). Every event goes through `emit()` to be numbered, persisted and broadcast; adapters must not write to the database directly. `hub/` calls `AgentRegistry` / `AiAgent` traits and must contain zero concrete AI agent branches (guarded by `hub::tests::hub_contains_zero_concrete_ai_agent_branches`).
- `crates/yi-agentd/src/computer_use/`: session-scoped desktop control gateway (`mod.rs`, `mac.rs`) and batch execution core (`batch/`: `mod.rs`, `steps.rs`, `capture.rs`, `safety.rs`, `hook.rs`, `executor.rs`) serving `desktop_observe`, `desktop_act`, `desktop_guide`, and `desktop_call` with background-first delivery, per-turn window context injection, in-chat high-risk confirmations, and double-Esc emergency stop (zero concrete AI agent names, guarded by `computer_use::batch::tests::computer_use_contains_zero_concrete_agents`).
- `crates/yi-agentd/src/agents/` and `crates/yi-agentd/src/adapters/`: vertical per-agent implementations of `AiAgent` (owning their own `ID`, `BINARY_NAMES`, `history.rs`, `probe.rs`, `stats.rs`, `accounts.rs`, `provider_auth.rs`, `dialect.rs`, and `native_memory_sources`) and optional domain sub-traits (`AgentTerminal`, `AgentHistory`, `AgentProbe`, `AgentAccountDriver`, `AgentProviderAuth`, `AgentSkills`, `AgentStatsSource`, `AgentSubagentLog`) registered in `AgentRegistry`. Standalone protocol adapters live inside `agents/{claude,codex,pi}/adapter*` (re-exported via `adapters/mod.rs`); ACP agents share `adapters/acp/` (`mod.rs`, `dispatch.rs`, `dialect.rs`, `elicitation.rs`) parameterized by `AcpDialect` (existing dialects in `adapters/acp/{antigravity,cursor,qoder,kiro,opencode,generic}.rs` and `agents/codebuddy/dialect.rs`; new ACP dialects live under `agents/<name>/dialect.rs`; zero concrete agent names in `adapters/acp/{mod.rs,dispatch.rs,dialect.rs}`, `tools.rs`, `history.rs`, `skills.rs`, `mcp.rs`, `agents/common/jsonl_rewind.rs`, `memory/store.rs`, `review_service.rs`, `crates/bots/src/backend.rs`, guarded by word-boundary static tests). Adding an agent: [docs/adding-a-tool.en.md](docs/adding-a-tool.en.md).
- `crates/client/src/api.rs` and `compat.rs`: `ClientHub::call` is the complete set of commands the frontend can call (`compat.rs` transparently bridges v2 `agents.*` clients with v1 daemons and normalizes `SessionCache` snapshots so `app/src` stays pure v2 + capability-driven). Tauri (`app/src-tauri/src/lib.rs`) and yi-web are thin wrappers around it.
- `crates/bots`: daemon-hosted Bot orchestration engine (L1 ingress rules, ActionPolicy, unified Interactions, tasks, routines, SOPs, tiered memory) and the **YCP v1.0** connector gateway (`ws://127.0.0.1:19800/ycp/v1` + Managed Stdio). Connectors declare standard MCP servers (`mcpServers`) instead of bridging tool calls over YCP. Embedded directly inside `yi-agentd` via the `DaemonBackend` trait (`crates/bots/src/backend.rs`); `yi_bot`, `yi_task`, and progressive-disclosure `yi_mcp` (`mcp_guide`/`mcp_call`) MCP proxies are served locally by `crates/yi-agentd/src/bot_mcp.rs`.
- `crates/notes`: the local-first Notes & Requirements engine (`yi-notes`) and `yi_notes` Client MCP; plugs into `ClientHub` through the `Extension` trait (`crates/client/src/ext.rs`).
- `protocol/ycp-v1/`: language-agnostic Yi Connector Protocol v1.0 specification (OpenRPC 1.3.2, JSON Schema Draft 2020-12, bilingual spec, conformance test suite).
- `extensions/`: multi-language YCP v1.0 SDKs (`extensions/sdks/{python,typescript,go}`) and first-party external connectors (`extensions/connectors/{email,example-echo,feishu-bot,gitlab,jira,webhook,wechat-ilink}`). Author guide: [docs/connectors.en.md](docs/connectors.en.md).
- `crates/browser`: the CDP engine behind the `yi_browser` MCP tools (no yi dependencies; the gateway is `crates/yi-agentd/src/browser/`).
- `crates/link`, `crates/relay`: relay protocol and server.
- `app/src/store.ts`: frontend state and the event loop; components live in `app/src/components/`.

## Details by area

| Area | Doc |
| --- | --- |
| Sessions: turns, queueing, chat/terminal switch, `/clear` `/compact`, usage limits, questions, task lists, hand-off, attachments | [docs/internals/sessions.md](docs/internals/sessions.md) |
| Tool detection, probing, permission modes, usage stats, per-tool quirks | [docs/internals/tools.md](docs/internals/tools.md) |
| File panel: tree, git changes and diffs, editor, search/replace, HTML preview | [docs/internals/file-panel.md](docs/internals/file-panel.md) |
| Bots: engine, tasks, connectors, client MCP bridge, system prompts, worktrees, tray | [docs/internals/bots.md](docs/internals/bots.md) |
| Terminal mode, tmux, bottom terminal panel | [docs/internals/terminal.md](docs/internals/terminal.md) |
| Frontend UI: chat timeline, theme, fonts, scrollbars, sidebar, links, overlays, i18n | [docs/internals/frontend-ui.md](docs/internals/frontend-ui.md) |
| Computer Use: bundled Windows driver, macOS CuaDriver.app, session MCP, control leases, screenshots | [docs/internals/computer-use.md](docs/internals/computer-use.md) |
| AI browser (`yi_browser`): per-session Chrome over CDP, snapshots and refs, gateway rules | [docs/internals/browser.md](docs/internals/browser.md) |
| Personal long-term memory (`yi_memory`): host/project Markdown store, progressive disclosure, gateway rules | [docs/internals/memory.md](docs/internals/memory.md) |
| Notes & Requirements (`yi-notes`): local Markdown vaults, Obsidian interop, Live Preview, `yi_notes` MCP, session links | [docs/internals/notes.md](docs/internals/notes.md) |
| Remote: SSH bridge, relay, forwarding, port forwarding | [docs/internals/remote.md](docs/internals/remote.md) |
| Daemon lifecycle, versions, auto-upgrade | [docs/internals/daemon.md](docs/internals/daemon.md) |
| App self-update, Android | [docs/internals/release.md](docs/internals/release.md) |

## Rules

Protocol and backend
- Event fields are camelCase (`EventBody` uses `rename_all_fields = "camelCase"`). `assistant_delta` / `thinking_delta` are transient (seq 0, not persisted); the final `assistant_message` / `thinking` is authoritative.
- Permission modes per agent are declared via `AiAgent::capabilities()` (`AgentCapabilities.permission_modes`), published in `HelloResult.agents`, and consumed dynamically by `app/src/perm.ts` (keep optional offline fallbacks in `app/src/types.ts` `OFFLINE_BUILTIN_CAPS` in sync; do not modify frozen v1 `ToolKind` or `crates/client/src/compat.rs` for new built-in agents). Unknown modes reported by an agent are shown by raw name, never dropped.
- Wherever a process would start, check `SessionKind::has_process()` / `ToolKind::has_process()` (Files sessions have none), and keep `crates/proto/src/agent.rs`, `hub/`, `adapters/acp/{mod.rs,dispatch.rs,dialect.rs}`, `tools.rs`, `history.rs`, `skills.rs`, `mcp.rs`, `memory/store.rs`, `review_service.rs`, `crates/bots/src/backend.rs`, and frontend business components free of concrete agent branches or hardcoded agent arrays (enforced by Rust word-boundary guards and `app/tests/agent-ocp-guards.test.mjs`).
- Every git command runs with `GIT_OPTIONAL_LOCKS=0`; git paths are repo-relative, absolute paths and `..` are rejected.
- yi-agentd core IPC never listens on TCP; remote access is only via the SSH bridge or the relay. Local-only methods (`fs.open`, `proxy.setHosts`, `bot.mcp`) are gated by peer in `serve_conn`, and Bot/Connector control-plane RPCs (`methods::is_bot_rpc`), agent account RPCs (`methods::is_agent_account_rpc`), and custom ACP test RPCs (`AGENTS_CUSTOM_TEST` / `ACP_TEST`) refuse calls from daemon-spawned AI agent processes. Only the unprivileged, token-authenticated, `Origin`-rejected YCP v1.0 connector gateway binds loopback `127.0.0.1:<port>`.
- Relay handshake or message format changes must be made on all three sides (client, relay, yi-agentd), and `v` in the links bumped when incompatible.
- Host configs sent to the frontend go through `redact()`; a save that comes back with `********` keeps the original value.
- `DAEMON_VERSION` includes the commit hash; don't change it back to just the package version.
- The local daemon always runs from `~/.yi-console/bin/yi-agentd`; never run or autostart the sidecar from the install directory.
- All runtime logs, CLI output, code comments, and backend fallback messages are in English (zero Chinese in source files). User-facing backend errors and system notices carry structured `key` + `params` (`ErrorDetail` on `RpcError.data` and optional `key`/`params` on `EventBody`) mapped to bilingual UI copy via `app/src/locales/{en,zh}/errors.json`.

Frontend
- The backend handles requests on one connection concurrently: input that must stay ordered (e.g. terminal keystrokes) is queued in the frontend.
- No `prompt` / `confirm` / browser context menu: use `askText`, `askConfirm`, `openMenu` from `components/Overlay.tsx`. Session actions live in `components/SessionActions.ts`.
- Anything new that covers the page (dialog, menu, panel) registers with `useBack(active, close)` so Android back closes it.
- Links: clicks are handled by `guardLink` in `main.tsx`; nothing may navigate inside the app window.
- The main window has a CSP (`app.security.csp` in `tauri.conf.json`, reused by yi-web): no inline `<script>`, `on*=` handlers, `eval` / `new Function`, workers or wasm. Loading a new kind of source means extending the policy; details in [frontend-ui.md](docs/internals/frontend-ui.md).
- Dark-theme CSS variables are written twice (the `prefers-color-scheme` block and `:root[data-theme='dark']`); in JS use `isAppDark()`. `app/tests/styles-layers.test.mjs` enforces dark parity, balanced braces, and clean layer imports across `app/src/styles/`.
- Text in chat / editor areas uses the font-size variables (`--fs-chat`, `--fs-editor`, …), not fixed px. The only bundled web font is Inter (`@fontsource-variable/inter`); CJK falls back to system fonts.
- `app/src/styles.css` is an ordered `@import` manifest over `app/src/styles/*.css`; keep `@import` order intact. Tokens/dark-mode pairs live in `app/src/styles/tokens.css`, shell background rules in `app/src/styles/shell-look.css`, sidebar overrides in `app/src/styles/sidebar.css`, and refreshed chat/composer overrides in `app/src/styles/chat-refresh.css`. Host-related entries go into the host row's menu, not new buttons.
- Panel toggles (terminal, file panel) are per session; don't make them global.
- UI text is bilingual via i18next: add every new key to both `app/src/locales/zh/` and `en/`, one key per whole sentence with placeholders (no concatenation), and include `useLang()`'s lang in `useMemo` deps for translated text. `npm run i18n:check` enforces keys and placeholders. Details in [frontend-ui.md](docs/internals/frontend-ui.md).

Writing
- Code comments are in English.
- Docs are bilingual: `X.md` is Chinese and `X.en.md` is English, each linking to the other at the top; update both in the same commit. Exceptions, English only: AGENTS.md, CLAUDE.md and `docs/internals/`.
- When a change adds or alters behaviour worth knowing, update the matching `docs/internals/` file. Keep this file to the map and rules; put details that only matter next to one piece of code in a code comment there.

## Testing

```bash
cargo test
cargo build && (cd app && npm run build)
./target/debug/yi-web --listen 127.0.0.1:3001 --dist app/dist --token dev --yi-agentd-dir ./target/debug
```

For end-to-end tests, set `YI_CONSOLE_HOME=<temp dir>` so yi-agentd runs in an isolated environment and `~/.yi-console` is left alone.

Tauri and Android are only built in CI (`.github/workflows/build.yml`). Don't force a local build on machines that lack the webkit dependencies or enough memory.
