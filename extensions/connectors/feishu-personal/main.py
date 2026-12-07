#!/usr/bin/env python3
"""Personal Feishu Account Bridge Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`).
Designed to bridge messages received by a user's personal Feishu account (e.g. from a local
Playwright/browser hook, desktop RPA script, or notification forwarder) into Yi Console Bots:

- Exposes a strictly loopback-only HTTP bridge on `127.0.0.1:<listenPort>` (default 19820):
  - `POST /ingest`        Push incoming personal Feishu messages into YCP `inbox/push`
  - `GET  /outbox/poll`   Pull pending outbound replies/notifications to send via your personal client
  - `POST /outbox/done`   Acknowledge delivery of a polled outbox message
  - `GET  /health`        Bridge & YCP status
- Anti-bleed DM handling: sets `isThreadScoped: false` on personal DMs unless `replyToId` is present.
- Smart text-code confirmation interception: when a message matches a confirmation command
  (e.g., `approve #int_xxx`, `always #int_xxx`, `reject #int_xxx [reason]`, `option #int_xxx 1`,
  or localized equivalents), the bridge forwards it to `interactions/resolve` for daemon-side owner verification.
"""

from __future__ import annotations

import asyncio
import atexit
import errno
import hmac
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import TimeoutError as ConcurrentTimeoutError
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Lock, Thread
from typing import Any, Dict, List, Optional, Tuple

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import YcpConnector  # noqa: E402

PROMPT_HINT = """Personal Feishu account bridge connector.
- Receives messages forwarded from the owner's personal Feishu account.
- Confirmation requests (`ask_confirm` / `confirm` policy) are delivered as plain text containing a short code like `[int_xxxxxxxxxx]`; the owner can confirm directly from Feishu by replying `approve #int_xxxxxxxxxx` / `always #int_xxxxxxxxxx` / `reject #int_xxxxxxxxxx` (or localized equivalents).
"""

conn = YcpConnector(
    name="feishu-personal",
    version="1.0.0",
    capabilities=["inbox", "outbox", "interactions", "mcp"],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="feishu_personal",
    mcp_description="Personal Feishu local bridge MCP server (bridge status and outbound queue)",
)

MAX_BRIDGE_BODY_BYTES = 2 * 1024 * 1024
INGEST_TIMEOUT_SEC = 20.0
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})

# Pending outbound queue for pull-based personal Feishu sender scripts
_outbox_lock = Lock()
_outbox_queue: List[Dict[str, Any]] = []
_main_loop: Optional[asyncio.AbstractEventLoop] = None

# Match text-code confirmations such as: "approve #int_abcd123456", "always int_abcd123456", "reject #int_abcd123456 too late", "option #int_abcd123456 2" (and localized verbs).
CONFIRM_RE = re.compile(
    r"^\s*(确认|同意|批准|通过|approve|ok|yes|总是允许|永远允许|always|拒绝|取消|reject|no|选择|选|option)\s+#?(int_[a-zA-Z0-9]+)(?:\s+(.*))?$",
    re.IGNORECASE,
)


def parse_text_confirmation(text: str) -> Optional[Tuple[str, str, Optional[str], Optional[str]]]:
    """Return `(interaction_id, decision, option_id, comment)` if `text` is a confirmation command."""
    m = CONFIRM_RE.match(text.strip())
    if not m:
        return None
    verb = m.group(1).lower()
    inter_id = m.group(2)
    rest = (m.group(3) or "").strip()
    if verb in ("总是允许", "永远允许", "always"):
        return inter_id, "allow_always", None, rest or None
    if verb in ("拒绝", "取消", "reject", "no"):
        return inter_id, "reject", None, rest or None
    if verb in ("选择", "选", "option"):
        parts = rest.split(None, 1)
        idx = parts[0] if parts else "1"
        opt_id = f"opt_{idx}" if (idx.isascii() and idx.isdigit()) else idx
        comment = parts[1].strip() if len(parts) > 1 else None
        return inter_id, "option", opt_id, comment
    return inter_id, "allow_once", None, rest or None


def cfg_val(key: str, env_key: str, default: Any = "") -> Any:
    if key in conn.config and conn.config[key] not in (None, ""):
        return conn.config[key]
    return os.environ.get(env_key, default)


def parse_bridge_port(raw: Any) -> int:
    """Validate and return the configured loopback bridge port in 1024..=65535."""
    if isinstance(raw, bool):
        raise TypeError("Port must be an integer, not bool")
    if isinstance(raw, int):
        port = raw
    elif isinstance(raw, str):
        cleaned = raw.strip()
        if not cleaned:
            raise ValueError("Port must be an integer between 1024 and 65535")
        port = int(cleaned)
    else:
        raise TypeError(f"Port must be an integer, got {type(raw).__name__}")
    if not (1024 <= port <= 65535):
        raise ValueError(f"Port must be between 1024 and 65535, got {port}")
    return port


def validate_outbound_webhook_url(url: str) -> str:
    """Validate that an optional outbound webhook targets http/https on loopback only."""
    cleaned = url.strip()
    if not cleaned:
        return ""
    parsed = urllib.parse.urlparse(cleaned)
    scheme = (parsed.scheme or "").lower()
    if scheme not in ("http", "https"):
        raise ValueError(f"Invalid outboundWebhookUrl scheme {parsed.scheme!r}: only http/https allowed")
    host = (parsed.hostname or "").lower().rstrip(".")
    if host not in _LOOPBACK_HOSTS:
        raise ValueError(
            f"outboundWebhookUrl must target a loopback host (127.0.0.1, localhost, ::1), got {parsed.hostname!r}"
        )
    # Trigger port range validation when an explicit port is present.
    _ = parsed.port
    return cleaned


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disallow HTTP redirects so X-Bridge-Secret is never forwarded to another endpoint."""

    def redirect_request(self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    def http_error_302(self, req: Any, fp: Any, code: int, msg: str, headers: Any) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


# Disable system proxies and redirects so X-Bridge-Secret never leaves loopback.
_WEBHOOK_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirectHandler)


async def dispatch_to_webhook(url: str, secret: str, envelope: Dict[str, Any]) -> None:
    safe_url = validate_outbound_webhook_url(url)

    def _post() -> None:
        headers = {"Content-Type": "application/json; charset=utf-8"}
        if secret:
            headers["X-Bridge-Secret"] = secret
        req = urllib.request.Request(
            safe_url,
            data=json.dumps(envelope, ensure_ascii=False).encode("utf-8"),
            headers=headers,
            method="POST",
        )
        with _WEBHOOK_OPENER.open(req, timeout=15) as resp:
            resp.read(65536)

    await asyncio.to_thread(_post)


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> str:
    item = {
        "outboxId": env.get("outboxId"),
        "action": env.get("action"),
        "bot": env.get("bot"),
        "target": env.get("target"),
        "payload": env.get("payload"),
        "queuedAt": int(time.time() * 1000),
    }
    webhook = str(cfg_val("outboundWebhookUrl", "FEISHU_PERSONAL_OUTBOUND_URL", "")).strip()
    secret = str(cfg_val("bridgeSecret", "FEISHU_PERSONAL_BRIDGE_SECRET", "")).strip()
    if webhook:
        await dispatch_to_webhook(webhook, secret, item)
    else:
        with _outbox_lock:
            _outbox_queue.append(item)
            if len(_outbox_queue) > 200:
                del _outbox_queue[: len(_outbox_queue) - 200]
    return f"personal_{env.get('outboxId', int(time.time() * 1000))}"


@conn.mcp_tool(
    name="feishu_personal_bridge_status",
    description="Inspect the personal Feishu bridge queue length and bound Bots.",
    read_only=True,
)
async def tool_bridge_status(inp: Dict[str, Any]) -> Dict[str, Any]:
    with _outbox_lock:
        queued = len(_outbox_queue)
    try:
        listen_port: Any = parse_bridge_port(cfg_val("listenPort", "FEISHU_PERSONAL_PORT", 19820))
    except (ValueError, TypeError, OverflowError):
        listen_port = None
    return {
        "ok": True,
        "listenPort": listen_port,
        "pendingOutboundForClient": queued,
        "bindings": len(conn.bindings),
    }


@conn.mcp_tool(
    name="feishu_personal_send",
    description="Queue a message for delivery through the owner's personal Feishu bridge.",
    read_only=False,
    input_schema={
        "type": "object",
        "properties": {
            "chatId": {"type": "string"},
            "text": {"type": "string"},
        },
        "required": ["chatId", "text"],
    },
)
async def tool_personal_send(inp: Dict[str, Any]) -> Dict[str, Any]:
    env = {
        "outboxId": f"tool_{int(time.time() * 1000)}",
        "action": "send",
        "target": {"channelId": str(inp.get("chatId") or "")},
        "payload": {"text": str(inp.get("text") or ""), "format": "plain"},
    }
    ext_id = await handle_outbox(env)
    return {"queued": True, "externalId": ext_id}


async def process_ingest(body: Dict[str, Any]) -> Dict[str, Any]:
    text = str(body.get("text") or "").strip()
    sender_id = str(body.get("senderId") or "unknown")
    sender_name = str(body.get("senderName") or "")
    owner_cfg = str(
        cfg_val("ownerId", "FEISHU_PERSONAL_OWNER_ID", "")
        or cfg_val("ownerOpenId", "FEISHU_OWNER_OPEN_ID", "")
    ).strip()
    # Never trust client-supplied isOwner or senderRole="owner"; require configured ownerId/ownerOpenId match.
    is_owner = bool(owner_cfg) and sender_id == owner_cfg
    raw_role = str(body.get("senderRole") or "user").strip().lower()
    if is_owner:
        sender_role = "owner"
    elif raw_role in ("user", "bot", "system"):
        sender_role = raw_role
    else:
        sender_role = "user"
    bot_id = body.get("botId") or None

    # Always forward text-code confirmations to the daemon; daemon-side owner verification
    # (including identities added via claim_owner) is the single source of truth.
    if text:
        parsed = parse_text_confirmation(text)
        if parsed:
            inter_id, decision, option_id, comment = parsed
            target_bots = [bot_id] if bot_id else [str(b.get("botId")) for b in conn.bindings if b.get("enabled")]
            for bid in target_bots:
                try:
                    res = await conn.resolve_interaction(
                        interaction_id=inter_id,
                        bot_id=bid,
                        decision=decision,
                        option_id=option_id,
                        comment=comment,
                        actor_id=sender_id,
                        actor_name=sender_name or None,
                        actor_role=sender_role,
                    )
                except Exception as exc:
                    sys.stderr.write(f"[feishu-personal] resolve_interaction failed for bot {bid}: {exc}\n")
                    sys.stderr.flush()
                    continue
                if isinstance(res, dict) and res.get("status") in ("resolved", "already_handled", "expired"):
                    return {"interceptedConfirmation": True, "interactionId": inter_id, "result": res}

    chat_id = str(body.get("chatId") or f"dm:{sender_id}")
    chat_type = str(body.get("chatType") or "dm")
    reply_to = body.get("replyToId") or None
    # Prevent DM messages from bleeding into older unrelated tasks unless explicitly replying
    is_thread_scoped = bool(body.get("isThreadScoped")) if "isThreadScoped" in body else bool(reply_to)
    ev_id = str(body.get("eventId") or f"fp_{int(time.time() * 1000)}_{os.urandom(3).hex()}")

    push_res = await conn.push_event(
        event_id=ev_id,
        bot_id=bot_id,
        event_type=str(body.get("eventType") or "im.message.created"),
        thread_id=str(body.get("threadId") or chat_id),
        channel_id=chat_id,
        channel_type=chat_type,
        channel_name=body.get("chatName") or None,
        reply_to_id=str(reply_to) if reply_to else None,
        is_thread_scoped=is_thread_scoped,
        sender_id=sender_id,
        sender_name=sender_name or None,
        sender_role=sender_role,
        addressed=bool(body.get("addressed", chat_type == "dm")),
        text=text,
        attachments=body.get("attachments") or [],
        occurred_at=int(body.get("occurredAt") or int(time.time() * 1000)),
        meta=body.get("meta") or {},
    )
    return {"ingested": ev_id, "pushResult": push_res}


class BridgeHttpServer(ThreadingHTTPServer):
    daemon_threads = True
    block_on_close = False
    timeout = 1.0
    allow_reuse_address = not (sys.platform == "win32" or os.name == "nt")


class BridgeHttpHandler(BaseHTTPRequestHandler):
    timeout = 15.0

    def log_message(self, fmt: str, *args: Any) -> None:
        return  # Keep stdout clean for Managed Stdio transport!

    def _has_origin(self) -> bool:
        return "Origin" in self.headers

    def _check_secret(self) -> bool:
        expected = str(cfg_val("bridgeSecret", "FEISHU_PERSONAL_BRIDGE_SECRET", "")).strip()
        if not expected:
            return False
        got = str(self.headers.get("X-Bridge-Secret") or "")
        return hmac.compare_digest(got.encode("utf-8"), expected.encode("utf-8"))

    def _write_json(self, code: int, obj: Any) -> None:
        raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        if self._has_origin():
            self._write_json(403, {"error": "Forbidden: Origin header not allowed"})
            return
        if not self._check_secret():
            self._write_json(401, {"error": "Unauthorized"})
            return
        path = self.path.split("?", 1)[0]
        if path == "/health":
            self._write_json(
                200,
                {
                    "ok": True,
                    "connector": "feishu-personal",
                    "connectorId": conn.connector_id,
                    "bindings": len(conn.bindings),
                },
            )
            return
        if path == "/outbox/poll":
            with _outbox_lock:
                items = list(_outbox_queue)
            self._write_json(200, {"items": items})
            return
        self._write_json(404, {"error": "Not found"})

    def do_POST(self) -> None:
        if self._has_origin():
            self._write_json(403, {"error": "Forbidden: Origin header not allowed"})
            return
        if not self._check_secret():
            self._write_json(401, {"error": "Unauthorized"})
            return
        ct = str(self.headers.get("Content-Type") or "").split(";", 1)[0].strip().lower()
        if ct != "application/json":
            self._write_json(415, {"error": "Unsupported Media Type: expected application/json"})
            return
        transfer_enc = str(self.headers.get("Transfer-Encoding") or "").strip().lower()
        if transfer_enc:
            self._write_json(411, {"error": "Length Required: chunked Transfer-Encoding is not supported"})
            return
        raw_len = self.headers.get("Content-Length")
        if raw_len is None or not raw_len.strip():
            self._write_json(400, {"error": "Empty request body"})
            return
        try:
            length = int(raw_len.strip())
        except ValueError:
            self._write_json(400, {"error": "Invalid Content-Length"})
            return
        if length < 0:
            self._write_json(400, {"error": "Invalid Content-Length"})
            return
        if length == 0:
            self._write_json(400, {"error": "Empty request body"})
            return
        if length > MAX_BRIDGE_BODY_BYTES:
            self._write_json(413, {"error": "Payload Too Large"})
            return
        raw = self.rfile.read(length)
        if len(raw) < length or not raw.strip():
            self._write_json(400, {"error": "Empty or truncated request body"})
            return
        try:
            body = json.loads(raw.decode("utf-8"))
        except Exception:
            self._write_json(400, {"error": "Invalid JSON"})
            return
        if not isinstance(body, dict):
            self._write_json(400, {"error": "JSON body must be an object"})
            return

        path = self.path.split("?", 1)[0]
        if path == "/outbox/done":
            oid = str(body.get("outboxId") or "")
            with _outbox_lock:
                before = len(_outbox_queue)
                _outbox_queue[:] = [x for x in _outbox_queue if x.get("outboxId") != oid]
                removed = before - len(_outbox_queue)
            self._write_json(200, {"ok": True, "removed": removed})
            return

        if path == "/ingest":
            if _main_loop is None:
                self._write_json(503, {"error": "YCP loop not ready"})
                return
            fut = None
            try:
                fut = asyncio.run_coroutine_threadsafe(process_ingest(body), _main_loop)
                res = fut.result(timeout=INGEST_TIMEOUT_SEC)
                self._write_json(200, res)
            except (ConcurrentTimeoutError, TimeoutError):
                if fut is not None:
                    fut.cancel()
                self._write_json(504, {"error": f"Ingest timed out after {INGEST_TIMEOUT_SEC}s"})
            except Exception as exc:
                if fut is not None and not fut.done():
                    fut.cancel()
                self._write_json(500, {"error": str(exc)})
            return

        self._write_json(404, {"error": "Not found"})


_http_lock = Lock()
_http_started = False
_http_server: Optional[BridgeHttpServer] = None


def shutdown_http_server() -> None:
    global _http_started, _http_server
    with _http_lock:
        srv = _http_server
        _http_server = None
        _http_started = False
    if srv is not None:
        try:
            srv.shutdown()
        except Exception:
            pass
        try:
            srv.server_close()
        except Exception:
            pass


atexit.register(shutdown_http_server)


@conn.on_ready
async def on_ready() -> None:
    global _main_loop, _http_started, _http_server
    _main_loop = asyncio.get_running_loop()
    try:
        port = parse_bridge_port(cfg_val("listenPort", "FEISHU_PERSONAL_PORT", 19820))
    except (ValueError, TypeError, OverflowError) as exc:
        sys.stderr.write(f"[feishu-personal] invalid listenPort: {exc}\n")
        sys.stderr.flush()
        await conn.report_status("error", f"Invalid listenPort: {exc}")
        return
    bind_err: Optional[OSError] = None
    with _http_lock:
        if not _http_started:
            try:
                server = BridgeHttpServer(("127.0.0.1", port), BridgeHttpHandler)
                server.socket.settimeout(1.0)
            except OSError as exc:
                bind_err = exc
            else:
                _http_server = server
                _http_started = True
                Thread(target=server.serve_forever, kwargs={"poll_interval": 0.2}, daemon=True).start()
    if bind_err is not None:
        sys.stderr.write(f"[feishu-personal] failed to bind 127.0.0.1:{port}: {bind_err}\n")
        sys.stderr.flush()
        await conn.report_status("error", f"Failed to bind bridge on 127.0.0.1:{port}: {bind_err}")
        return
    await conn.report_status("ok", f"Bridge listening on http://127.0.0.1:{port}")


def _check_config() -> int:
    import socket

    secret = str(cfg_val("bridgeSecret", "FEISHU_PERSONAL_BRIDGE_SECRET", "")).strip()
    if not secret:
        print(json.dumps({"ok": False, "error": "bridgeSecret is required"}))
        return 1
    webhook = str(cfg_val("outboundWebhookUrl", "FEISHU_PERSONAL_OUTBOUND_URL", "")).strip()
    if webhook:
        try:
            validate_outbound_webhook_url(webhook)
        except ValueError as exc:
            print(json.dumps({"ok": False, "error": str(exc)}))
            return 1
    raw_port = cfg_val("listenPort", "FEISHU_PERSONAL_PORT", 19820)
    try:
        port = parse_bridge_port(raw_port)
    except (ValueError, TypeError, OverflowError) as exc:
        print(json.dumps({"ok": False, "error": f"Invalid listenPort: {exc}"}))
        return 1
    host = "127.0.0.1"
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            if sys.platform == "win32" or os.name == "nt":
                excl = getattr(socket, "SO_EXCLUSIVEADDRUSE", None)
                if excl is not None:
                    s.setsockopt(socket.SOL_SOCKET, excl, 1)
            else:
                s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind((host, port))
    except OSError as exc:
        if exc.errno in (errno.EADDRINUSE, getattr(errno, "WSAEADDRINUSE", 10048)):
            health_url = f"http://{host}:{port}/health"
            req = urllib.request.Request(
                health_url,
                headers={"X-Bridge-Secret": secret},
                method="GET",
            )
            try:
                with _WEBHOOK_OPENER.open(req, timeout=5) as resp:
                    status = getattr(resp, "status", None) or resp.getcode()
                    raw_body = resp.read(65536)
                    if status == 200:
                        try:
                            health_data = json.loads(raw_body.decode("utf-8"))
                        except Exception:
                            health_data = None
                        if (
                            isinstance(health_data, dict)
                            and health_data.get("ok") is True
                            and health_data.get("connector") == "feishu-personal"
                        ):
                            print(
                                json.dumps(
                                    {
                                        "ok": True,
                                        "detail": f"Loopback bridge already running and healthy on {host}:{port}",
                                    }
                                )
                            )
                            return 0
                        print(
                            json.dumps(
                                {
                                    "ok": False,
                                    "error": f"Port {host}:{port} is already in use by another service (unexpected /health response)",
                                }
                            )
                        )
                        return 1
                    print(
                        json.dumps(
                            {
                                "ok": False,
                                "error": f"Port {host}:{port} already in use and health probe returned HTTP {status}",
                            }
                        )
                    )
                    return 1
            except Exception as probe_exc:
                print(
                    json.dumps(
                        {
                            "ok": False,
                            "error": f"Port {host}:{port} already in use and health probe failed: {probe_exc}",
                        }
                    )
                )
                return 1
        print(json.dumps({"ok": False, "error": f"Port {host}:{port} unavailable: {exc}"}))
        return 1
    print(json.dumps({"ok": True, "detail": f"Loopback bridge port {host}:{port} is ready"}))
    return 0


async def _run_main() -> None:
    try:
        await conn.run()
    finally:
        await asyncio.to_thread(shutdown_http_server)


if __name__ == "__main__":
    if "--check-config" in sys.argv:
        raise SystemExit(_check_config())
    try:
        asyncio.run(_run_main())
    finally:
        shutdown_http_server()
