# Writing Bot External Connectors (YCP v1.0)

中文：[编写 Bot 外部连接器（YCP v1.0）](connectors.md)

Yi Console connects external apps (Feishu/Lark bots, email, Slack, GitHub, internal tools, and custom scripts) via the language-agnostic **Yi Connector Protocol (YCP v1.0)**.

External connectors do **not** need to be compiled into Yi Console and can be written in any language (Python, TypeScript, Go, Rust, etc.) that speaks JSON-RPC 2.0 over WebSocket or Stdio to the local `yi-agentd` daemon.

- Protocol spec & machine contracts: [`protocol/ycp-v1/SPEC.en.md`](../protocol/ycp-v1/SPEC.en.md) · [`openrpc.json`](../protocol/ycp-v1/openrpc.json) · [`ycp-v1.schema.json`](../protocol/ycp-v1/schemas/ycp-v1.schema.json)
- First-party SDKs & connectors: [`extensions/`](../extensions/README.en.md)

## Two Transport Modes

| Mode | Transport | Best For |
| --- | --- | --- |
| **Standalone** | Loopback WebSocket (`ws://127.0.0.1:19800/ycp/v1`) | Any external process, background service, polyglot script, or live dev |
| **Managed** | Stdio JSON-RPC 2.0 (newline-delimited) | Connectors with a `manifest.json` under `extensions/connectors/<id>/` or `~/.yi-console/extensions/connectors/<id>/`, auto-started and supervised by `yi-agentd` |

> Security: The local YCP WebSocket gateway binds strictly to `127.0.0.1`, rejects any browser `Origin` header (`403 Forbidden`), and requires `initialize` token authentication (`ycp_v1_<id>.<secret>`) within 10 seconds.

## Core Capabilities & Bidirectional Methods

A connector declares its `capabilities` and standard MCP servers (`mcpServers`) during `initialize`; the daemon responds with its authorized Bot `bindings` and per-Bot `scopes`. **YCP itself does NOT bridge tool calls** — tool discovery and invocation go directly over standard MCP, exposed progressively to Bot and Task sessions via `yi-agentd`'s `yi_mcp` gateway (`mcp_guide` / `mcp_call`) with `ActionPolicy` gating and hot reload:

| Direction | Method | Purpose |
| --- | --- | --- |
| Connector → Daemon | `initialize` / `ping` / `status/report` | Auth, capability & `mcpServers` declaration, heartbeat, and health reporting |
| Connector → Daemon | `notifications/mcp/list_changed` | Dynamically update exposed MCP servers without restarting running AI CLI sessions |
| Connector → Daemon | `inbox/push` | Push normalized events (idempotent per `eventId`, targeted or broadcast across bound Bots) |
| Daemon → Connector | `notifications/outbox/deliver` | Live push of outbox envelopes (`reply` / `send` / `notify` / `confirm` / `update`, with validated `attachments`) |
| Daemon → Connector | `notifications/outbox/stream` / `notifications/outbox/react` | Streaming card progress updates (`start`/`thinking`/`tool`/`complete`/`abort`/`error`) and Typing reaction lifecycle (`add`/`remove`) |
| Connector → Daemon | `stream/abort` | User-initiated stop-generation callback from an external streaming card (verified against connector & Owner identity) |
| Daemon → Connector | `notifications/auth/updated` | Notify a live connector that secondary user OAuth (e.g. Feishu UAT) was authorized or revoked |
| Connector → Daemon | `outbox/pull` / `outbox/ack` / `outbox/nack` / `outbox/extend` | Lease-based outbox polling, delivery receipts (`externalMessageId`), and backoff retries |
| Connector → Daemon | `interactions/resolve` | Resolve pending confirmations from external cards or text commands (owner identity verified server-side) |
| Daemon → Connector | `context/read` / `media/fetch` | On-demand thread history and attachment download |
| Connector → Daemon | `kv/get` / `kv/set` / `kv/delete` | Connector-scoped persistent key-value store (cursors, user display-name caches) |

## Build a Python Connector in 30 Seconds

Use the zero-dependency SDK in `extensions/sdks/python/yi_connector.py` (includes a loopback Streamable HTTP MCP server, or call `conn.expose_mcp_server(...)` to attach any existing MCP server such as `@larksuiteoapi/lark-mcp`):

```python
import asyncio
import sys
from yi_connector import YcpConnector

conn = YcpConnector(
    name="my-alert-bridge",
    version="1.0.0",
    capabilities=["inbox", "outbox", "mcp"],
    prompt_hint="Receives production alerts and sends summaries.",
)

@conn.on_outbox
async def handle_outbox(env):
    print("Send:", env["action"], env["payload"]["text"], file=sys.stderr)
    return f"msg_{env['outboxId']}"

@conn.mcp_tool("ping_upstream", "Check upstream status", read_only=True)
async def ping_upstream(args):
    return {"ok": True}

asyncio.run(conn.run())
```

1. Open **Connectors → `⋯` menu → Custom Connector** in Yi Console, bind it to a Bot, and copy the one-time `YCP_TOKEN` (Managed mode authenticates automatically without a token popup).
2. Run:
   ```bash
   YCP_TOKEN="ycp_v1_..." python3 my_connector.py
   ```
3. Or add a `manifest.json` under `~/.yi-console/extensions/connectors/<id>/` (or install via **Connectors → `⋯` → Install from folder / Git…**), supporting these optional metadata fields:
   - `"category"` (`messaging` / `productivity` / `automation` / `developer`, or a custom category name)
   - `"icon"` (built-in icon key or a relative bundled asset path like `"./icon.svg"` / `"./icon.png"`, ≤ 64 KiB)
   - `"group"` / `"groupName"` (merge multiple variants of the same app under one card)
   - `"developerOnly": true` (hide until Developer Mode is toggled on)
   - `"setup"` (guided credential steps `steps`, `docsUrl`, `recommended`, `experimental`, `supportsOwnerClaim`, `authType`: `credentials` / `oauth` / `bridge` / `qrcode` / `interactive`, and optional `secondaryAuth`: `{ mode, requiresFields }` for post-connect user OAuth such as Feishu UAT)
   - `"i18n"` (optional per-locale map keyed by BCP 47 tag such as `"zh"` / `"en"` providing localized `name`, `groupName`, `description`, and `setup.{modeLabel,summary,steps}` for UI display while keeping canonical base strings backward-compatible)
   - `"configSchema"` supports per-property `"x-secret": true` (secret masking/redaction), `"x-advanced": true` (collapsed under Advanced Settings), optional `"x-placeholder"`, and `"x-i18n"` (BCP 47 locale map of `{ "title", "description", "placeholder" }` resolved automatically against the user's system/UI language)
   - Support a `--check-config` CLI flag reading `YCP_CONFIG_JSON` and printing `{"ok": true/false, "detail"/"error": "..."}` for instant credential validation on "Test connection".
   - For `"authType": "qrcode"` or `"interactive"`, implement the single-process JSON-Lines `--auth` session protocol (see [`protocol/ycp-v1/SPEC.en.md`](../protocol/ycp-v1/SPEC.en.md) §2.1) for QR login, Device Flow, 2FA step-up, and re-authentication in edit modals (credentials are merged atomically inside `yi-agentd` and never returned to the browser).

## Official First-Party Connectors

All official zero-dependency Python connectors are embedded inside `yi-agentd` and materialized to `~/.yi-console/bundled-extensions/` on startup (user overrides in `~/.yi-console/extensions/connectors/` always take precedence):

- [`extensions/connectors/feishu-bot/`](../extensions/connectors/feishu-bot/README.md): Feishu / Lark Open Platform long-connection bot (zero dependencies, 18-module architecture, CardKit v1 streaming cards with Owner-DM-only isolation & auto-degradation, race-safe Typing reactions, all 22 inbound message types & 10 WS events, dual-entry RFC 8628 UAT Device Flow with encrypted local token storage, 6-layer anti-exfiltration media guard, official Feishu hosted Docs MCP with OAPI fallback, and 58 risk-classified MCP tools across IM, Docs, Search, Wiki, Drive/Perm, Bitable, Sheets, Calendar, Tasks v2, Contacts, and OAuth).
- [`extensions/connectors/wechat-ilink/`](../extensions/connectors/wechat-ilink/README.en.md): Personal WeChat (ClawBot / iLink long-polling protocol, interactive QR login & re-auth, text & attachment metadata summaries, `context_token` reply routing, anti-misclick plain-text approvals, and WeChat MCP tools).
- [`extensions/connectors/webhook/`](../extensions/connectors/webhook/README.en.md): Universal Webhook Gateway (inbound Sentry / Alertmanager / Grafana / GitHub / GitLab / generic JSON with signature verification, 7 outbound presets with connection-time SSRF protection, and MCP tools).
- [`extensions/connectors/email/`](../extensions/connectors/email/README.en.md): Universal Email connector (Foxmail-style 2-field auto-discovery supporting corporate Microsoft Exchange EWS over NTLMv2+EPA and isolated IMAP IDLE / SMTP, AD lockout protection, hot-reloading multi-folder/subfolder watch rules, `context/read` & `media/fetch`, and 6 Email MCP tools).
- [`extensions/connectors/gitlab/`](../extensions/connectors/gitlab/README.en.md): GitLab Cloud & Self-Hosted (Todos, MR/Issue discussions, failed CI/CD pipelines, AI-configurable hot-reloading watch rules, threaded replies, context reading, 12 built-in GitLab MCP tools, plus optional `mcpMode` warm upstream MCP federation as `gitlab_ext` / `gitlab_native`).
- [`extensions/connectors/jira/`](../extensions/connectors/jira/README.en.md): Jira Cloud (REST v3 `/rest/api/3/search/jql` + ADF) & Server / Data Center (REST v2 + PAT), supporting issue/comment monitoring, AI-configurable hot-reloading watch rules, outbound comments, context reading, 11 built-in Jira MCP tools, plus optional `mcpMode` warm upstream MCP federation as `jira_ext`.
- [`extensions/connectors/example-echo/`](../extensions/connectors/example-echo/README.md): minimal reference template and rule/card sandbox tool.

## Conformance Testing

Verify your local YCP gateway or custom connector against the zero-dependency conformance suite:

```bash
python3 protocol/ycp-v1/conformance/test_ycp.py --url ws://127.0.0.1:19800/ycp/v1 --token <TOKEN> --bot-id <BOT_ID>
```
