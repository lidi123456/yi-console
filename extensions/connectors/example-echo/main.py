#!/usr/bin/env python3
"""Minimal reference YCP v1.0 connector (works in both Managed Stdio and Standalone WS modes)."""

from __future__ import annotations

import asyncio
from collections import deque
import sys
import time
from pathlib import Path
from typing import Any, Deque, Dict

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import YcpConnector  # noqa: E402

conn = YcpConnector(
    name="example-echo",
    version="1.0.0",
    capabilities=["inbox", "outbox", "outbox.interactive", "outbox.update", "mcp", "resources.context"],
    prompt_hint="Reference echo connector for verifying inbox routing, L1 rules, interactive cards, and MCP exposure via yi_mcp.",
    mcp_server_name="example_echo",
    mcp_description="Echo sandbox MCP server (ping and synthetic inbound event simulator)",
)

MAX_HISTORY = 500
SUPPORTED_CHANNEL_TYPES = ("dm", "group", "topic", "email", "ticket", "webhook", "system")

HISTORY: Deque[Dict[str, Any]] = deque(maxlen=MAX_HISTORY)


@conn.on_ready
async def on_ready() -> None:
    await conn.report_status("ok", f"Connected with {len(conn.bindings)} binding(s)")


@conn.on_outbox
async def on_outbox(env: Dict[str, Any]) -> str:
    prefix = str(conn.config.get("prefix") or "[echo]")
    action = env.get("action", "send")
    text = (env.get("payload") or {}).get("text", "")
    ext_id = f"echo_msg_{int(time.time() * 1000)}"
    HISTORY.append({
        "id": ext_id,
        "sender": {"id": "echo-bot", "name": "Echo", "role": "bot"},
        "text": f"{prefix} ({action}) {text}",
        "occurredAt": int(time.time() * 1000),
    })
    sys.stderr.write(f"[example-echo] outbox {action}: {text[:120]}\n")
    sys.stderr.flush()
    return ext_id


@conn.on_context
async def on_context(params: Dict[str, Any]) -> Dict[str, Any]:
    limit = max(1, int(params.get("limit") or 20))
    return {"messages": list(HISTORY)[-limit:]}


@conn.mcp_tool(
    name="echo_ping",
    domain="debug",
    description="Return connector status and current bound Bots (read-only).",
    read_only=True,
    input_schema={"type": "object", "properties": {"note": {"type": "string"}}},
)
async def tool_echo_ping(inp: Dict[str, Any]) -> Dict[str, Any]:
    return {
        "ok": True,
        "connectorId": conn.connector_id,
        "note": inp.get("note", ""),
        "bindings": len(conn.bindings),
        "historyCount": len(HISTORY),
    }


@conn.mcp_tool(
    name="echo_simulate_event",
    domain="debug",
    description="Inject a synthetic inbound message event into bound Bots for testing L1 rules and replies.",
    read_only=False,
    input_schema={
        "type": "object",
        "properties": {
            "text": {"type": "string"},
            "threadId": {"type": "string"},
            "senderId": {"type": "string"},
            "senderName": {"type": "string"},
            "senderRole": {"type": "string", "enum": ["user", "owner", "bot"]},
            "channelType": {"type": "string", "enum": list(SUPPORTED_CHANNEL_TYPES)},
            "addressed": {"type": "boolean"},
            "botId": {"type": "string"},
        },
        "required": ["text"],
    },
)
async def tool_simulate_event(inp: Dict[str, Any]) -> Dict[str, Any]:
    ev_id = f"sim_{int(time.time() * 1000)}"
    raw_channel_type = str(inp.get("channelType") or "group")
    channel_type = raw_channel_type if raw_channel_type in SUPPORTED_CHANNEL_TYPES else "group"
    res = await conn.push_event(
        event_id=ev_id,
        bot_id=inp.get("botId") or None,
        text=str(inp.get("text", "")),
        thread_id=str(inp.get("threadId") or "echo_thread_1"),
        channel_type=channel_type,
        channel_name="Echo Sandbox",
        sender_id=str(inp.get("senderId") or "user_sim"),
        sender_name=str(inp.get("senderName") or "Simulated User"),
        sender_role=str(inp.get("senderRole") or "user"),
        addressed=bool(inp.get("addressed", True)),
    )
    return {"simulated": ev_id, "pushResult": res}


if __name__ == "__main__":
    if "--check-config" in sys.argv:
        import json as _json
        print(_json.dumps({"ok": True, "detail": "Echo sandbox ready"}))
        raise SystemExit(0)
    asyncio.run(conn.run())
