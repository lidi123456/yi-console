# Writing Bot External Connectors (YCP v1.0)

中文：[编写 Bot 外部连接器（YCP v1.0）](connectors.md)

Yi Console connects external apps (Feishu/Lark bots, personal Feishu bridges, email, Slack, GitHub, internal tools, and custom scripts) via the language-agnostic **Yi Connector Protocol (YCP v1.0)**.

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
| Daemon → Connector | `notifications/outbox/deliver` | Live push of outbox envelopes (`reply` / `send` / `notify` / `confirm` / `update`) |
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
   - `"group"` / `"groupName"` (merge multiple variants of the same app—such as Enterprise Bot and Personal Bridge—under one card)
   - `"developerOnly": true` (hide until Developer Mode is toggled on)
   - `"setup"` (guided credential steps `steps`, `docsUrl`, `recommended`, `experimental`, `supportsOwnerClaim`)
   - Support a `--check-config` CLI flag reading `YCP_CONFIG_JSON` and printing `{"ok": true/false, "detail"/"error": "..."}` for instant credential validation on "Test connection".

## Official First-Party Connectors

- [`extensions/connectors/example-echo/`](../extensions/connectors/example-echo/README.md): minimal reference template and rule/card sandbox tool.
- [`extensions/connectors/feishu-bot/`](../extensions/connectors/feishu-bot/README.md): Feishu / Lark Open Platform long-connection bot (zero dependencies, rich text/media, native Interactive Cards with bidirectional confirmation sync, and Feishu tools).
- [`extensions/connectors/feishu-personal/`](../extensions/connectors/feishu-personal/README.md): Personal Feishu account bridge (loopback HTTP ingest, anti-bleed DM routing, and text-code confirmations like `approve #int_xxx` / `确认 #int_xxx`).

## Conformance Testing

Verify your local YCP gateway or custom connector against the zero-dependency conformance suite:

```bash
python3 protocol/ycp-v1/conformance/test_ycp.py --url ws://127.0.0.1:19800/ycp/v1 --token <TOKEN> --bot-id <BOT_ID>
```
