# Yi Connector Python SDK (`yi_connector.py`)

Zero-dependency async Python SDK (Python 3.10+) implementing **YCP v1.0** over both **Managed Stdio** and **Standalone Loopback WebSocket**.

## Quick Start

```python
import asyncio
from yi_connector import YcpConnector

conn = YcpConnector(
    name="my-connector",
    version="1.0.0",
    capabilities=["inbox", "outbox", "tools"],
    prompt_hint="Example custom connector.",
)

@conn.on_outbox
async def handle_outbox(env):
    print("Outbound message:", env["action"], env["payload"]["text"])
    return f"ext_msg_{env['outboxId']}"

@conn.tool("ping_service", "Check upstream service health", risk="read")
async def ping_service(inp, ctx):
    return {"ok": True}

asyncio.run(conn.run())
```

## Environment Variables

- `YCP_TRANSPORT`: `ws` (default) or `stdio` (set automatically when managed by `yi-agentd`)
- `YCP_GATEWAY_URL`: WebSocket URL (auto-discovered from `~/.yi-console/connector-gateway.json` if omitted)
- `YCP_TOKEN`: connector authentication token created in Yi Console's Connectors page
- `YCP_CONFIG_JSON`: optional JSON configuration object injected by `yi-agentd`
