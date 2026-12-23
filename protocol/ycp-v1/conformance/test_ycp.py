#!/usr/bin/env python3
"""
YCP v1.0 Conformance Test Suite.

Exercises a live `yi-agentd` YCP gateway over loopback WebSocket using only the
Python standard library (RFC 6455 minimal client included, zero third-party deps).

Usage:
  python3 test_ycp.py --url ws://127.0.0.1:19800/ycp/v1 --token ycp_v1_... [--bot-id bot_...]
"""

import argparse
import base64
import hashlib
import json
import os
import socket
import struct
import sys
import time
import urllib.parse


class MinimalWsClient:
    """Tiny RFC 6455 WebSocket client over loopback TCP (no external dependencies)."""

    def __init__(self, url: str, timeout: float = 10.0, origin: str | None = None):
        parsed = urllib.parse.urlparse(url)
        if parsed.scheme != "ws":
            raise ValueError(f"Only ws:// is supported, got {url}")
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or 80
        path = parsed.path or "/"
        if parsed.query:
            path += "?" + parsed.query
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        headers = [
            f"GET {path} HTTP/1.1",
            f"Host: {host}:{port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ]
        if origin is not None:
            headers.append(f"Origin: {origin}")
        req = ("\r\n".join(headers) + "\r\n\r\n").encode("utf-8")
        self.sock.sendall(req)
        self.buf = b""
        while b"\r\n\r\n" not in self.buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise ConnectionError("EOF during WebSocket handshake")
            self.buf += chunk
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        status_line = head.split(b"\r\n", 1)[0].decode("utf-8", "replace")
        if " 101 " not in status_line:
            raise ConnectionError(f"Handshake rejected: {status_line}")
        expected = base64.b64encode(
            hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        ).decode("ascii")
        if expected.encode() not in head:
            raise ConnectionError("Invalid Sec-WebSocket-Accept")

    def _read_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(max(4096, n - len(self.buf)))
            if not chunk:
                raise ConnectionError("Unexpected EOF")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def send_text(self, text: str) -> None:
        payload = text.encode("utf-8")
        mask = os.urandom(4)
        header = bytearray([0x81])
        n = len(payload)
        if n < 126:
            header.append(0x80 | n)
        elif n < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", n))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", n))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def recv_text(self, max_size: int = 8 * 1024 * 1024) -> str:
        chunks: list[bytes] = []
        total = 0
        in_text_fragment = False
        while True:
            b1, b2 = self._read_exact(2)
            fin = (b1 & 0x80) != 0
            opcode = b1 & 0x0F
            masked = (b2 & 0x80) != 0
            length = b2 & 0x7F
            if length == 126:
                (length,) = struct.unpack("!H", self._read_exact(2))
            elif length == 127:
                (length,) = struct.unpack("!Q", self._read_exact(8))
            if length > max_size or (opcode in (0x0, 0x1) and total + length > max_size):
                raise ValueError(f"WebSocket message exceeds max_size ({max_size} bytes)")
            mask = self._read_exact(4) if masked else b""
            data = self._read_exact(length)
            if masked:
                data = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
            if opcode == 0x8:
                raise ConnectionError("WebSocket closed by peer")
            if opcode == 0x9:
                # RFC 6455 control frame: answer Ping with Pong without disrupting fragments
                if len(data) > 125:
                    raise ValueError("WebSocket ping payload exceeds 125 bytes")
                pong_mask = os.urandom(4)
                hdr = bytes([0x8A, 0x80 | len(data)]) + pong_mask
                self.sock.sendall(hdr + bytes(b ^ pong_mask[i & 3] for i, b in enumerate(data)))
                continue
            if opcode == 0xA:
                # Pong control frame
                continue
            if opcode == 0x1:
                if in_text_fragment:
                    raise ValueError("Unexpected text frame while fragmented message is in progress")
                if fin:
                    return data.decode("utf-8")
                in_text_fragment = True
                chunks.append(data)
                total += len(data)
                continue
            if opcode == 0x0:
                if not in_text_fragment:
                    raise ValueError("Unexpected continuation frame without active text message")
                chunks.append(data)
                total += len(data)
                if fin:
                    return b"".join(chunks).decode("utf-8")
                continue
            if opcode == 0x2:
                raise ValueError("Unexpected binary WebSocket frame")
            raise ValueError(f"Unsupported WebSocket opcode: 0x{opcode:x}")

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


class RpcSession:
    def __init__(self, ws: MinimalWsClient):
        self.ws = ws
        self.next_id = 1
        self.notifications: list[dict] = []

    def call(self, method: str, params: dict | None = None) -> dict:
        req_id = self.next_id
        self.next_id += 1
        msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        self.ws.send_text(json.dumps(msg))
        while True:
            raw = self.ws.recv_text()
            frame = json.loads(raw)
            if isinstance(frame, dict) and "method" not in frame and "id" in frame and frame["id"] == req_id:
                return frame
            self.notifications.append(frame)

    def notify(self, method: str, params: dict | None = None) -> None:
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self.ws.send_text(json.dumps(msg))


def assert_eq(actual, expected, label: str) -> None:
    if actual != expected:
        raise AssertionError(f"{label}: expected {expected!r}, got {actual!r}")


def _verify_inbox_push_and_dedupe(rpc: RpcSession, target_bot: str, ev_id: str | None = None) -> str:
    """Execute Test 6 (inbox/push isolation + idempotent deduplication) and return a status message."""
    eid = ev_id or f"conf_{int(time.time() * 1000)}"
    push1 = rpc.call(
        "inbox/push",
        {
            "events": [
                {
                    "eventId": eid,
                    "type": "im.message.created",
                    "botId": target_bot,
                    "thread": {"id": "conf:dm:1", "channelType": "dm", "channelName": "Conformance DM", "isThreadScoped": False},
                    "sender": {"id": "u_test", "name": "Tester", "role": "user"},
                    "routing": {"addressed": True, "priority": "normal"},
                    "content": {"text": "conformance ping"},
                },
                {
                    "eventId": eid + "_unauth",
                    "type": "im.message.created",
                    "botId": "bot_does_not_exist_999",
                    "thread": {"id": "conf:dm:2", "channelType": "dm"},
                    "sender": {"id": "u_test", "role": "user"},
                    "content": {"text": "should reject"},
                },
            ]
        },
    )
    assert "result" in push1, f"inbox/push failed: {push1}"
    results_by_id = {x["eventId"]: x for x in push1["result"]["results"]}
    first_res = results_by_id[eid]
    first_status = first_res["status"]
    assert first_status in ("accepted", "filtered", "held"), f"unexpected status: {results_by_id}"
    assert_eq(results_by_id[eid + "_unauth"]["status"], "rejected", "unauthorized bot must be rejected")

    # Duplicate push must return duplicate when persisted (accepted/held, or L1-filtered with yiEventId).
    # Disabled bots short-circuit before persistence and consistently return "filtered" without yiEventId.
    push2 = rpc.call(
        "inbox/push",
        {
            "events": [
                {
                    "eventId": eid,
                    "type": "im.message.created",
                    "botId": target_bot,
                    "thread": {"id": "conf:dm:1", "channelType": "dm"},
                    "sender": {"id": "u_test", "role": "user"},
                    "content": {"text": "conformance ping"},
                }
            ]
        },
    )
    assert "result" in push2, f"duplicate inbox/push failed: {push2}"
    second_status = push2["result"]["results"][0]["status"]
    if first_status == "filtered" and not first_res.get("yiEventId"):
        assert_eq(
            second_status,
            "filtered",
            "filtered event for disabled bot must consistently return filtered",
        )
        reason = first_res.get("reason") or "bot disabled or filtered before persistence"
        return (
            f"[PASS] 6. Inbox push & bot isolation "
            f"(dedupe skipped: target bot {target_bot!r} returned filtered: {reason})"
        )
    assert_eq(second_status, "duplicate", "duplicate eventId must deduplicate")
    return "[PASS] 6. Inbox push, bot isolation & idempotent deduplication"


def run_conformance(url: str, token: str, bot_id: str | None) -> None:
    # 1. Browser Origin header must be rejected
    origin_rejected = False
    try:
        ws = MinimalWsClient(url, origin="https://evil.example")
        ws.close()
    except ConnectionError:
        origin_rejected = True
    assert_eq(origin_rejected, True, "Browser Origin header must be rejected")
    print("[PASS] 1. Rejects browser Origin header")

    # 2. Unauthenticated call must fail with -32008
    ws = MinimalWsClient(url)
    rpc = RpcSession(ws)
    res = rpc.call("ping")
    assert "error" in res and res["error"]["code"] == -32008, f"Expected -32008, got {res}"
    ws.close()
    print("[PASS] 2. Rejects unauthenticated calls (-32008)")

    # 3. Bad token fails initialize
    ws = MinimalWsClient(url)
    rpc = RpcSession(ws)
    res = rpc.call(
        "initialize",
        {
            "protocolVersion": "1.0",
            "token": "ycp_v1_invalid.00000000",
            "clientInfo": {"name": "conformance", "version": "1.0.0"},
            "capabilities": ["inbox", "outbox"],
        },
    )
    assert "error" in res, f"Expected auth error, got {res}"
    ws.close()
    print("[PASS] 3. Rejects invalid token")

    # 4. Valid initialize + initialized + ping + status/report
    ws = MinimalWsClient(url)
    rpc = RpcSession(ws)
    init = rpc.call(
        "initialize",
        {
            "protocolVersion": "1.0",
            "token": token,
            "clientInfo": {"name": "ycp-conformance", "version": "1.0.0", "language": "python", "pid": os.getpid()},
            "capabilities": ["inbox", "outbox", "outbox.interactive", "outbox.update", "interactions", "mcp", "resources.context"],
            "mcpServers": [
                {
                    "name": "conformance_mcp",
                    "description": "Conformance loopback MCP server",
                    "transport": "http",
                    "url": "http://127.0.0.1:19899/mcp",
                    "mount": "bot_and_tasks",
                    "riskDefault": "read",
                }
            ],
            "promptHint": "Conformance test connector.",
        },
    )
    assert "result" in init, f"initialize failed: {init}"
    r = init["result"]
    assert_eq(r["protocolVersion"], "1.0", "protocolVersion")
    assert r["connectorId"], "connectorId missing"
    rpc.notify("notifications/initialized")
    rpc.notify("notifications/mcp/list_changed", {"mcpServers": []})
    ping = rpc.call("ping")
    assert "result" in ping and isinstance(ping["result"]["serverTime"], int), f"ping failed: {ping}"
    st = rpc.call("status/report", {"state": "ok", "detail": "conformance active"})
    assert "result" in st, f"status/report failed: {st}"
    print(f"[PASS] 4. Handshake, heartbeat & status/report (connectorId={r['connectorId']}, bindings={len(r['bindings'])})")

    # 5. KV round-trip
    kv_key = f"conformance_{int(time.time())}"
    assert "result" in rpc.call("kv/set", {"key": kv_key, "value": "hello-ycp"})
    got = rpc.call("kv/get", {"key": kv_key})
    assert_eq(got["result"]["value"], "hello-ycp", "kv/get")
    assert "result" in rpc.call("kv/delete", {"key": kv_key})
    got2 = rpc.call("kv/get", {"key": kv_key})
    assert_eq(got2["result"]["value"], None, "kv/delete")
    print("[PASS] 5. Connector KV set/get/delete")

    # 6. Inbox push + idempotent dedupe + unauthorized bot rejection
    target_bot = bot_id or (r["bindings"][0]["botId"] if r["bindings"] else None)
    if target_bot:
        print(_verify_inbox_push_and_dedupe(rpc, target_bot))
    else:
        print("[SKIP] 6. No bound Bot on this connector; skipped inbox delivery check")

    # 7. Outbox pull
    pull = rpc.call("outbox/pull", {"limit": 10, "leaseSec": 30})
    assert "result" in pull and isinstance(pull["result"]["items"], list), f"outbox/pull failed: {pull}"
    print(f"[PASS] 7. Outbox pull (pending leased items={len(pull['result']['items'])})")

    ws.close()
    print("\nALL YCP v1.0 CONFORMANCE CHECKS PASSED")


def main() -> int:
    ap = argparse.ArgumentParser(description="YCP v1.0 conformance test suite")
    ap.add_argument("--url", default="ws://127.0.0.1:19800/ycp/v1")
    ap.add_argument("--token", required=True)
    ap.add_argument("--bot-id", default=None)
    args = ap.parse_args()
    run_conformance(args.url, args.token, args.bot_id)
    return 0


if __name__ == "__main__":
    sys.exit(main())
