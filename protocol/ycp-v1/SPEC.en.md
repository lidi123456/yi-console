# Yi Connector Protocol (YCP) v1.0 Specification

中文: [Yi Connector Protocol (YCP) v1.0 规范](SPEC.md)

The Yi Connector Protocol (YCP) is a **language-agnostic, transport-independent, bidirectional JSON-RPC 2.0 protocol** between the Yi Console local daemon (`yi-agentd`) and external application connectors. Any external process written in Python, TypeScript, Go, Rust, Java, etc. can connect applications and serve one or multiple Bots without compiling into Yi Console.

Machine-readable contracts: [`openrpc.json`](openrpc.json) and [`schemas/ycp-v1.schema.json`](schemas/ycp-v1.schema.json).

## 1. Design Principles & Industry Precedents

- **Clean separation between event plane and tool plane (no YCP tool bridging)**: YCP handles what MCP does not (auth, multi-Bot routing, inbox, transactional outbox, bidirectional interactive confirmations). Application tools are exposed as standard **MCP Servers** declared in `initialize.mcpServers` (`http` / `stdio`), discovered and called directly over standard MCP JSON-RPC by `yi-agentd`'s progressive-disclosure `yi_mcp` gateway (`mcp_guide` / `mcp_call`) with `ActionPolicy` gating and zero-restart hot reload.
- **CloudEvents v1.0-aligned inbox envelopes**: uniformly represent IM messages, emails, calendar reminders, tickets, monitoring alerts, and webhooks.
- **Transactional Outbox with leases**: durable queue with `idempotencyKey`, `leaseToken`, `ack` / `nack` / `extend` so restarts or transient errors never lose or duplicate deliveries.
- **Platform-neutral bidirectional interactions**: confirm actions from either Yi Console UI or external apps (e.g., Feishu cards) with `allow_once`, `allow_always`, `reject`, `option`, or `reply`, synchronizing state back to origin cards.

## 2. Transports

| Transport | Use Case | Framing |
| :--- | :--- | :--- |
| **Loopback WebSocket (Standalone)** | Independently launched external connectors connecting to `ws://127.0.0.1:<port>/ycp/v1` (default port `19800`, discovery file `~/.yi-console/connector-gateway.json`) | One JSON-RPC 2.0 object per WebSocket text frame; browser `Origin` headers are rejected |
| **Managed Stdio (Subprocess)** | Local or repo-maintained extensions (with `manifest.json`) spawned and supervised by `yi-agentd` | Newline-delimited (`\n`) JSON-RPC 2.0 over stdin/stdout; logs go to `stderr` |

In managed mode, `yi-agentd` injects `YCP_TRANSPORT=stdio`, `YCP_TOKEN`, `YCP_CONNECTOR_ID`, `YCP_DATA_DIR`, `YCP_GATEWAY_URL`, and `YCP_CONFIG_JSON`.

UI-facing strings in `manifest.json` remain plain strings in their base fields (`name`, `groupName`, `description`, `setup.*`, and `configSchema.properties.*.title/description`) for JSON Schema and backward compatibility; connectors may optionally provide BCP 47 locale overlays via top-level `i18n.<lang>` and per-field `configSchema.properties.*.x-i18n.<lang>` (`title`, `description`, `placeholder`).

### 2.1 Interactive Auth Sessions (`authType: "qrcode" | "interactive"` & `setup.secondaryAuth`)

Managed connectors that authenticate via QR codes, OAuth Device Code flows, or multi-step prompts may declare `"qrcode"` or `"interactive"` in `manifest.json`'s `setup.authType` (or `"secondaryAuth": { "mode": "oauth_device", "requiresFields": [...] }` for optional post-setup user OAuth on credential-based connectors) and implement the `--auth` (and optional `--revoke-uat`) CLI modes. The daemon supervises a single ephemeral subprocess via `connectors.auth` (`start` / `poll` / `submit` / `cancel` / `revoke`): the connector emits newline-delimited JSON events on `stdout` (`qr`, `status`, `input_required`, `confirmed`, `expired`, `cancelled`, `error`) and reads follow-up user inputs from `stdin`. Any `configPatch` emitted in `confirmed` stays strictly inside daemon memory under `authSessionId` (never sent in plaintext to the browser) and is merged atomically on the daemon side when the connector is tested, created, or updated. For `secondaryAuth` sessions on an already-saved connector, confirmation immediately applies any owner claim and pushes `notifications/auth/updated` to the live connector without overwriting stored config.

## 3. Authentication & Multi-Bot Isolation

1. Within **10 seconds** of connecting, the connector MUST call `initialize` with its desktop-issued `token` (`ycp_v1_<id>.<secret>`). Any call before authentication fails with `-32008` (Unauthorized).
2. `yi-agentd` stores only the SHA-256 hash of `token`. Rotating or revoking a token sends `notifications/disconnect` and closes the live session immediately.
3. **Multi-Bot routing (`bindings`)**:
   - Each connector is bound to one or more Bots in the desktop UI; each binding defines `{ bindingId, botId, botName, enabled, scopes, meta }`.
   - `initialize` returns the full `bindings` array; live changes push `notifications/bindings/updated`.
   - **Inbox (`inbox/push`)**: specifying `botId` delivers only to that authorized Bot (unauthorized targets return `rejected`); omitting `botId` fans out to all bound enabled Bots so each evaluates its own L1 rules.
   - **Outbox / Resources / MCP Exposure**: every daemon-to-connector payload carries `bot: { id, name }` and `bindingMeta`; only Bots whose binding grants `mcp:expose` can discover and invoke that connector's declared `mcpServers`.

## 4. Capabilities

Declared during `initialize`:

- `inbox` — push inbound events (`inbox/push`)
- `outbox` — consume outbound deliveries (`notifications/outbox/deliver`, `outbox/pull`, `outbox/ack`, `outbox/nack`, `outbox/extend`)
- `outbox.interactive` — render `action="confirm"` as native interactive cards (otherwise the daemon falls back to plain-text instructions)
- `outbox.update` — update previously sent messages/cards (`action="update"`)
- `outbox.stream` — consume transient streaming progress updates (`notifications/outbox/stream`) and support authorized Owner abort requests (`stream/abort`)
- `outbox.react` — consume transient message reaction toggles (`notifications/outbox/react`, e.g., `Typing` indicator)
- `interactions` — resolve pending interactions from external apps (`interactions/resolve`)
- `mcp` — declare standard MCP servers via `initialize.mcpServers` and `notifications/mcp/list_changed` (`http` / `stdio`), optionally tagged with `source` (`builtin` / `external` / `native`) to distinguish connector-bundled tools from federated external or SaaS-native MCP servers; YCP never bridges `tools/call`, and `yi-agentd` classifies tool risk from standard MCP `annotations.readOnlyHint` / `destructiveHint`
- `resources.context` — paginated thread history (`context/read`)
- `resources.media` — on-demand attachment fetching (`media/fetch`, returning `dataBase64` or a local file path `localPath`)

## 5. Inbox, Outbox, and Interaction Semantics

### 5.1 Inbox (`inbox/push`)
- Accepts 1..50 events per batch; deduplicates idempotently on `(connectorId, botId, eventId)`.
- Key fields:
  - `sender.role`: `owner` | `user` | `bot` | `system`.
  - `thread.channelType`: `dm` | `group` | `topic` | `email` | `ticket` | `webhook` | `system` | `doc` | `meeting`.
  - `thread.isThreadScoped`: `true` for dedicated reply threads/topics (auto-attaches follow-ups to active tasks on that thread); `false` for general DM/group streams (routed through the Bot to prevent cross-topic bleed).
- Returns per-event results: `accepted`, `duplicate`, `filtered`, `held`, or `rejected`, plus `matchedRuleId`.

### 5.2 Outbox (Lease & Ack)
- Every outbound action is persisted in SQLite with a stable `idempotencyKey`.
- Online connectors receive immediate `notifications/outbox/deliver` pushes and may call `outbox/pull` on reconnect.
- Consumers finalize each item via `outbox/ack` (optionally returning `externalMessageId`) or `outbox/nack` with `disposition`:
  - `retryable` (transient/rate-limit, optional `retryAfterSec`) — retried with backoff;
  - `gone` (deleted chat/recalled message) — terminal, no retry;
  - `permanent` (auth/schema error) — marked failed for manual retry in UI.
- Expired leases are automatically reclaimed by the daemon tick loop.

### 5.3 Interactions (`interactions/resolve`)
- When an action triggers `confirm` or a task asks a human decision, the daemon creates a persistent `interactionId`, renders it in the UI, and enqueues an `action="confirm"` outbox delivery to notify channels.
- External responses arrive via `interactions/resolve`; the daemon verifies that `actor` matches an authorized Owner identity for that Bot, atomically commits the resolution, resumes execution, and enqueues `action="update"` to synchronize the external card state.

## 6. Conformance Testing

Run [`conformance/test_ycp.py`](conformance/test_ycp.py) against a live `yi-agentd` YCP endpoint to verify auth, multi-Bot isolation, inbox deduplication, outbox lease/ack/nack, tools/context RPCs, and interaction resolution.
