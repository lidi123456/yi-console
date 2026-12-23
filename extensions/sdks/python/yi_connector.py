"""Zero-dependency async Python SDK for the Yi Connector Protocol (YCP v1.0).

Supports BOTH transports transparently:
- Managed Stdio (`YCP_TRANSPORT=stdio`): newline-delimited JSON-RPC 2.0 over stdin/stdout
- Standalone Loopback WebSocket (`ws://127.0.0.1:19800/ycp/v1`): pure-stdlib RFC 6455 asyncio WS client

Environment variables recognized automatically (when running managed or standalone):
- `YCP_TRANSPORT`: `"stdio"` or `"ws"` (auto-detected)
- `YCP_GATEWAY_URL`: WebSocket URL (falls back to `~/.yi-console/connector-gateway.json`)
- `YCP_TOKEN`: connector authentication token (`ycp_v1_<id>.<secret>`)
- `YCP_CONFIG_JSON`: optional JSON configuration object injected by yi-agentd
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import hmac
import json
import os
import random
import re
import secrets
import struct
import sys
import time
from concurrent.futures import Future as ConcurrentFuture
from concurrent.futures import TimeoutError as ConcurrentTimeoutError
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Lock, Thread
from typing import Any, Awaitable, Callable, Dict, List, Optional, Set
from urllib.parse import urlparse

PROTOCOL_VERSION = "1.0"
MCP_PROTOCOL_VERSION = "2025-06-18"
WS_MAGIC = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
WS_MAX_SEND_FRAME_BYTES = 1024 * 1024
_CAPABILITY_ALIASES = {
    "context.read": "resources.context",
    "media.fetch": "resources.media",
}
_TERMINAL_DISCONNECT_TOKENS = ("revoked", "disabled", "deleted", "rotated", "superseded", "switched to managed")
_MCP_SERVER_NAME_BAD_RE = re.compile(r"[^A-Za-z0-9_-]+")
WS_CONNECT_TIMEOUT_SEC = 15.0


def _is_terminal_disconnect_reason(reason: str) -> bool:
    """Return True when a daemon disconnect reason indicates a terminal auth/config shutdown."""
    low = str(reason or "").strip().lower()
    return bool(low) and any(tok in low for tok in _TERMINAL_DISCONNECT_TOKENS)


def _jittered_backoff(backoff: float) -> float:
    """Apply +-25% uniform random jitter to a reconnect backoff duration in seconds."""
    return backoff * random.uniform(0.75, 1.25)


def _sanitize_mcp_server_name(raw: Optional[str], fallback: str = "connector") -> str:
    """Normalize an MCP server name to match ^[A-Za-z0-9_-]{1,64}$ with a non-empty fallback."""
    candidate = _MCP_SERVER_NAME_BAD_RE.sub("_", (raw or "").strip()).strip("_")
    if not candidate or not re.search(r"[A-Za-z0-9]", candidate):
        fb = _MCP_SERVER_NAME_BAD_RE.sub("_", fallback.strip()).strip("_")
        candidate = fb if (fb and re.search(r"[A-Za-z0-9]", fb)) else "connector"
    return candidate[:64]


def _format_host_for_url(host: str) -> str:
    """Wrap raw IPv6 literals in square brackets for HTTP/WS Host headers and URLs."""
    if ":" in host and not (host.startswith("[") and host.endswith("]")):
        return f"[{host}]"
    return host


def discover_gateway_url() -> str:
    env_url = os.environ.get("YCP_GATEWAY_URL", "").strip()
    if env_url:
        return env_url
    home = os.environ.get("YI_CONSOLE_HOME", "").strip()
    base = Path(home) if home else (Path.home() / ".yi-console")
    disc = base / "connector-gateway.json"
    if disc.is_file():
        try:
            data = json.loads(disc.read_text(encoding="utf-8"))
            if data.get("url"):
                return str(data["url"])
        except Exception:
            pass
    return "ws://127.0.0.1:19800/ycp/v1"


def load_injected_config() -> Dict[str, Any]:
    raw = os.environ.get("YCP_CONFIG_JSON", "").strip()
    if not raw:
        return {}
    try:
        parsed = json.loads(raw)
        return parsed if isinstance(parsed, dict) else {}
    except Exception:
        return {}


class OutboxError(Exception):
    """Typed outbox delivery error specifying YCP nack disposition and optional retry backoff."""

    def __init__(
        self,
        message: str,
        *,
        disposition: str = "retryable",
        retry_after_sec: Optional[int] = None,
    ):
        super().__init__(message)
        if disposition not in ("retryable", "permanent", "gone"):
            disposition = "retryable"
        self.disposition = disposition
        self.retry_after_sec = (
            max(1, int(retry_after_sec)) if retry_after_sec is not None else None
        )


class AuthChannel:
    """Zero-dependency JSON-Lines interactive auth channel for `<cmd> --auth` subprocesses.

    Emits newline-delimited JSON events (`qr`, `status`, `input_required`, `confirmed`,
    `expired`, `cancelled`, `error`) to stdout and reads user input lines from stdin.
    """

    def __init__(self, out_stream: Any = None, in_stream: Any = None):
        self._out = out_stream if out_stream is not None else sys.stdout
        self._in = in_stream if in_stream is not None else sys.stdin

    def _emit(self, payload: Dict[str, Any]) -> None:
        self._out.write(json.dumps(payload, ensure_ascii=False) + "\n")
        self._out.flush()

    def emit_qr(
        self,
        *,
        qr_content: Optional[str] = None,
        qr_image_data_url: Optional[str] = None,
        verification_url: Optional[str] = None,
        user_code: Optional[str] = None,
        expires_in_sec: Optional[int] = None,
        hint: Optional[str] = None,
        message: Optional[str] = None,
    ) -> None:
        ev: Dict[str, Any] = {"event": "qr"}
        if qr_content:
            ev["qrContent"] = qr_content
        if qr_image_data_url:
            ev["qrImageDataUrl"] = qr_image_data_url
        if verification_url:
            ev["verificationUrl"] = verification_url
        if user_code:
            ev["userCode"] = user_code
        if expires_in_sec is not None:
            ev["expiresInSec"] = int(expires_in_sec)
        if hint:
            ev["hint"] = hint
        if message:
            ev["message"] = message
        self._emit(ev)

    def emit_status(
        self,
        status: str,
        *,
        account_hint: Optional[str] = None,
        message: Optional[str] = None,
    ) -> None:
        ev: Dict[str, Any] = {"event": "status", "status": status}
        if account_hint:
            ev["accountHint"] = account_hint
        if message:
            ev["message"] = message
        self._emit(ev)

    def request_input(
        self,
        prompt: str,
        fields: Dict[str, Any],
        *,
        message: Optional[str] = None,
    ) -> None:
        ev: Dict[str, Any] = {
            "event": "input_required",
            "prompt": prompt,
            "fields": fields,
        }
        if message:
            ev["message"] = message
        self._emit(ev)

    def read_input(self) -> Optional[Dict[str, Any]]:
        """Read one JSON-line submission from stdin (`{"action": "submit", "input": {...}}`)."""
        line = self._in.readline()
        if not line:
            return None
        try:
            parsed = json.loads(line.strip())
        except Exception:
            return None
        if not isinstance(parsed, dict):
            return None
        inp = parsed.get("input")
        return inp if isinstance(inp, dict) else {}

    def emit_confirmed(
        self,
        config_patch: Dict[str, Any],
        *,
        account_label: Optional[str] = None,
        detail: Optional[str] = None,
        owner_hint: Optional[Dict[str, Any]] = None,
        message: Optional[str] = None,
    ) -> None:
        ev: Dict[str, Any] = {"event": "confirmed", "configPatch": config_patch}
        if account_label:
            ev["accountLabel"] = account_label
        if detail:
            ev["detail"] = detail
        if owner_hint:
            ev["ownerHint"] = owner_hint
        if message:
            ev["message"] = message
        self._emit(ev)

    def emit_expired(self, message: str = "QR code expired") -> None:
        self._emit({"event": "expired", "message": message})

    def emit_cancelled(self, message: str = "Authorization cancelled") -> None:
        self._emit({"event": "cancelled", "message": message})

    def emit_error(self, message: str, *, retryable: bool = True) -> None:
        self._emit({"event": "error", "message": message, "retryable": bool(retryable)})


@dataclass
class RawMcpToolResult:
    """Wrapper telling LocalMcpHttpServer to return an upstream MCP CallToolResult verbatim."""

    payload: Dict[str, Any]


@dataclass
class McpToolSpec:
    """Tool hosted by a connector's embedded standard MCP Streamable HTTP server."""

    name: str
    description: str
    read_only: bool = True
    destructive: bool = False
    input_schema: Dict[str, Any] = field(default_factory=lambda: {"type": "object", "properties": {}})
    handler: Optional[Callable[[Dict[str, Any]], Awaitable[Any]]] = None
    annotations: Optional[Dict[str, Any]] = None
    domain: Optional[str] = None

    def to_mcp_wire(self) -> Dict[str, Any]:
        merged_annotations: Dict[str, Any] = {}
        if isinstance(self.annotations, dict):
            merged_annotations.update(self.annotations)
        if isinstance(self.domain, str) and self.domain.strip():
            existing_dom = merged_annotations.get("yiDomain")
            if not (isinstance(existing_dom, str) and existing_dom.strip()):
                merged_annotations["yiDomain"] = self.domain.strip()
        merged_annotations.setdefault("readOnlyHint", self.read_only)
        merged_annotations.setdefault("destructiveHint", self.destructive)
        return {
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": merged_annotations,
        }


@dataclass(frozen=True)
class _McpRouteSnapshot:
    """Immutable route snapshot read lock-free by ThreadingHTTPServer worker threads."""

    path: str
    server_name: str
    version: str
    description: str
    tools: Dict[str, McpToolSpec]
    mount: str = "bot_and_tasks"
    risk_default: str = "write"
    source: Optional[str] = None


class _McpThreadingHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    block_on_close = False
    timeout = 1.0


class LocalMcpHttpServer:
    """Zero-dependency standard MCP Streamable HTTP server bound strictly to 127.0.0.1:<ephemeral-port>.

    Secured with a per-process random Bearer token passed to yi-agentd inside `initialize.mcpServers`.
    Supports multiple logical MCP routes (e.g. `/mcp` for built-in tools and `/mcp/upstream` for a
    federated upstream MCP server) via atomic immutable route snapshots.
    """

    def __init__(
        self,
        server_name: str,
        version: str,
        description: str,
        tools: Dict[str, McpToolSpec],
        *,
        tool_timeout: float = 55.0,
    ):
        self.server_name = _sanitize_mcp_server_name(server_name)
        self.version = version
        self.description = description
        self.tools = tools
        self._tool_timeout = tool_timeout
        self.secret = secrets.token_hex(24)
        self._bind_host = "127.0.0.1"
        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self._httpd: Optional[ThreadingHTTPServer] = None
        self._active_futures_lock = Lock()
        self._active_futures: Set[ConcurrentFuture[Any]] = set()
        self._closing = False
        self._close_lock = Lock()
        self._routes_lock = Lock()
        self._routes: Dict[str, _McpRouteSnapshot] = {}
        self.port: int = 0
        if tools:
            self._routes["/mcp"] = _McpRouteSnapshot(
                path="/mcp",
                server_name=self.server_name,
                version=self.version,
                description=self.description,
                tools=dict(tools),
                source="builtin",
            )

    @staticmethod
    def _normalize_route_path(path: str) -> str:
        clean = "/" + str(path or "").strip().lstrip("/")
        if clean == "/":
            return "/"
        return clean.rstrip("/")

    def set_route(
        self,
        path: str,
        *,
        server_name: str,
        description: str,
        tools: Dict[str, McpToolSpec],
        version: Optional[str] = None,
        mount: str = "bot_and_tasks",
        risk_default: str = "write",
        source: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Atomically install or replace an immutable route snapshot on this loopback HTTP server."""
        norm_path = self._normalize_route_path(path)
        if norm_path == "/":
            raise ValueError("MCP route path must not be root '/' (use '/mcp' or '/mcp/<name>')")
        effective_source = source if source is not None else ("builtin" if norm_path == "/mcp" else None)
        snap = _McpRouteSnapshot(
            path=norm_path,
            server_name=_sanitize_mcp_server_name(server_name),
            version=version or self.version,
            description=description,
            tools=dict(tools),
            mount=mount,
            risk_default=risk_default,
            source=effective_source,
        )
        with self._routes_lock:
            new_routes = dict(self._routes)
            new_routes[norm_path] = snap
            self._routes = new_routes
        return self._route_to_ycp_ref(snap)

    def remove_route(self, path: str) -> bool:
        norm_path = self._normalize_route_path(path)
        with self._routes_lock:
            if norm_path not in self._routes:
                return False
            new_routes = dict(self._routes)
            del new_routes[norm_path]
            self._routes = new_routes
            return True

    def _get_route(self, path: str) -> Optional[_McpRouteSnapshot]:
        norm_path = self._normalize_route_path(path)
        routes = self._routes
        snap = routes.get(norm_path)
        if snap is not None:
            return snap
        if norm_path == "/mcp" and self.tools:
            return _McpRouteSnapshot(
                path="/mcp",
                server_name=self.server_name,
                version=self.version,
                description=self.description,
                tools=dict(self.tools),
                source="builtin",
            )
        return None

    def _route_to_ycp_ref(self, snap: _McpRouteSnapshot) -> Dict[str, Any]:
        host = _format_host_for_url(self._bind_host)
        ref: Dict[str, Any] = {
            "name": snap.server_name,
            "description": snap.description,
            "transport": "http",
            "url": f"http://{host}:{self.port}{snap.path}",
            "headers": {"Authorization": f"Bearer {self.secret}"},
            "mount": snap.mount,
            "riskDefault": snap.risk_default,
        }
        if snap.source:
            ref["source"] = snap.source
        return ref

    def list_ycp_refs(self) -> List[Dict[str, Any]]:
        routes = self._routes
        refs: List[Dict[str, Any]] = []
        primary = routes.get("/mcp")
        if primary is None and self.tools:
            primary = _McpRouteSnapshot(
                path="/mcp",
                server_name=self.server_name,
                version=self.version,
                description=self.description,
                tools=dict(self.tools),
                source="builtin",
            )
        if primary is not None:
            refs.append(self._route_to_ycp_ref(primary))
        for p in sorted(k for k in routes.keys() if k != "/mcp"):
            refs.append(self._route_to_ycp_ref(routes[p]))
        return refs

    def start(self, loop: asyncio.AbstractEventLoop) -> Dict[str, Any]:
        if self._httpd is not None:
            return self.to_ycp_ref()
        with self._active_futures_lock:
            self._closing = False
        if self.tools:
            with self._routes_lock:
                if "/mcp" not in self._routes:
                    new_routes = dict(self._routes)
                    new_routes["/mcp"] = _McpRouteSnapshot(
                        path="/mcp",
                        server_name=self.server_name,
                        version=self.version,
                        description=self.description,
                        tools=dict(self.tools),
                        source="builtin",
                    )
                    self._routes = new_routes
        self._loop = loop
        parent = self

        class _Handler(BaseHTTPRequestHandler):
            timeout = 5.0

            def log_message(self, fmt: str, *args: Any) -> None:
                return  # Keep stdout clean for Managed Stdio transport!

            def _send(self, code: int, payload: Optional[Dict[str, Any]] = None, session_id: Optional[str] = None) -> None:
                raw = json.dumps(payload, ensure_ascii=False).encode("utf-8") if payload is not None else b""
                self.send_response(code)
                if payload is not None:
                    self.send_header("Content-Type", "application/json; charset=utf-8")
                if session_id:
                    self.send_header("Mcp-Session-Id", session_id)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                if raw:
                    self.wfile.write(raw)

            def _check_auth_and_route(self) -> Optional[_McpRouteSnapshot]:
                if "Origin" in self.headers:
                    self._send(403, {"jsonrpc": "2.0", "id": None, "error": {"code": -32001, "message": "Forbidden: Origin header not allowed"}})
                    return None
                got_auth = str(self.headers.get("Authorization") or "")
                expected_auth = f"Bearer {parent.secret}"
                if not hmac.compare_digest(got_auth.encode("utf-8"), expected_auth.encode("utf-8")):
                    self._send(401, {"jsonrpc": "2.0", "id": None, "error": {"code": -32001, "message": "Unauthorized"}})
                    return None
                req_path = self.path.split("?", 1)[0]
                route = parent._get_route(req_path)
                if route is None:
                    self._send(404, {"jsonrpc": "2.0", "id": None, "error": {"code": -32601, "message": "Not found"}})
                    return None
                return route

            def do_DELETE(self) -> None:
                route = self._check_auth_and_route()
                if route is None:
                    return
                self._send(204, None)

            def do_POST(self) -> None:
                route = self._check_auth_and_route()
                if route is None:
                    return
                raw_len = self.headers.get("Content-Length")
                if raw_len is None or not raw_len.strip():
                    length = 0
                else:
                    try:
                        length = int(raw_len.strip())
                    except ValueError:
                        self._send(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Invalid Content-Length"}})
                        return
                if length < 0:
                    self._send(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Invalid Content-Length"}})
                    return
                if length > 4 * 1024 * 1024:
                    self._send(413, {"jsonrpc": "2.0", "id": None, "error": {"code": -32000, "message": "Payload too large"}})
                    return
                raw = self.rfile.read(length) if length > 0 else b""
                try:
                    req = json.loads(raw.decode("utf-8"))
                except Exception:
                    self._send(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}})
                    return
                if not isinstance(req, dict):
                    self._send(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "Invalid Request"}})
                    return
                req_id = req.get("id")
                method = req.get("method")
                if req_id is None:
                    self._send(202, None)
                    return
                if not isinstance(method, str) or not method:
                    self._send(400, {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32600, "message": "Invalid Request"}})
                    return
                raw_params = req.get("params")
                if raw_params is None:
                    params: Dict[str, Any] = {}
                elif isinstance(raw_params, dict):
                    params = raw_params
                else:
                    self._send(
                        200,
                        {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32602, "message": "Invalid params: expected JSON object"}},
                    )
                    return
                if method == "initialize":
                    sid = secrets.token_hex(8)
                    self._send(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "protocolVersion": params.get("protocolVersion") or MCP_PROTOCOL_VERSION,
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": route.server_name, "version": route.version},
                            },
                        },
                        session_id=sid,
                    )
                    return
                if method == "ping":
                    self._send(200, {"jsonrpc": "2.0", "id": req_id, "result": {}})
                    return
                if method == "tools/list":
                    self._send(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {"tools": [t.to_mcp_wire() for t in route.tools.values()]},
                        },
                    )
                    return
                if method == "tools/call":
                    raw_name = params.get("name")
                    if not isinstance(raw_name, str) or not raw_name:
                        self._send(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": {"code": -32602, "message": "Invalid params: 'name' must be a non-empty string"},
                            },
                        )
                        return
                    raw_args = params.get("arguments")
                    if raw_args is None:
                        arguments: Dict[str, Any] = {}
                    elif isinstance(raw_args, dict):
                        arguments = raw_args
                    else:
                        self._send(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": {"code": -32602, "message": "Invalid params: 'arguments' must be a JSON object"},
                            },
                        )
                        return
                    spec = route.tools.get(raw_name)
                    if not spec or not spec.handler:
                        self._send(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": {"code": -32601, "message": f"Unknown MCP tool: {raw_name}"},
                            },
                        )
                        return
                    try:
                        fut: ConcurrentFuture[Any] = asyncio.run_coroutine_threadsafe(
                            spec.handler(arguments), parent._loop  # type: ignore[arg-type]
                        )
                        with parent._active_futures_lock:
                            if parent._closing:
                                fut.cancel()
                                raise RuntimeError("MCP server is shutting down")
                            parent._active_futures.add(fut)
                        try:
                            out = fut.result(timeout=parent._tool_timeout)
                        except (ConcurrentTimeoutError, TimeoutError):
                            fut.cancel()
                            raise TimeoutError(f"MCP tool '{raw_name}' timed out after {parent._tool_timeout}s")
                        finally:
                            if not fut.done():
                                fut.cancel()
                            with parent._active_futures_lock:
                                parent._active_futures.discard(fut)
                        if isinstance(out, RawMcpToolResult) and isinstance(out.payload, dict):
                            result_payload = out.payload
                        else:
                            text = out if isinstance(out, str) else json.dumps(out, ensure_ascii=False)
                            result_payload = {
                                "content": [{"type": "text", "text": text}],
                                "isError": False,
                            }
                        self._send(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": result_payload,
                            },
                        )
                    except Exception as exc:
                        self._send(
                            200,
                            {
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "content": [{"type": "text", "text": str(exc)}],
                                    "isError": True,
                                },
                            },
                        )
                    return
                self._send(
                    200,
                    {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": f"Method not found: {method}"}},
                )

        self._httpd = _McpThreadingHTTPServer((self._bind_host, 0), _Handler)
        self._httpd.socket.settimeout(1.0)
        self.port = int(self._httpd.server_address[1])
        Thread(target=self._httpd.serve_forever, kwargs={"poll_interval": 0.2}, daemon=True).start()
        return self.to_ycp_ref()

    def to_ycp_ref(self) -> Dict[str, Any]:
        host = _format_host_for_url(self._bind_host)
        return {
            "name": self.server_name,
            "description": self.description,
            "transport": "http",
            "url": f"http://{host}:{self.port}/mcp",
            "headers": {"Authorization": f"Bearer {self.secret}"},
            "mount": "bot_and_tasks",
            "riskDefault": "write",
            "source": "builtin",
        }

    def cancel_active_futures(self) -> None:
        with self._active_futures_lock:
            self._closing = True
            futs = list(self._active_futures)
            self._active_futures.clear()
        for fut in futs:
            try:
                fut.cancel()
            except Exception:
                pass

    def close(self) -> None:
        self.cancel_active_futures()
        with self._close_lock:
            httpd = self._httpd
            self._httpd = None
        if httpd is not None:
            try:
                httpd.shutdown()
                httpd.server_close()
            except Exception:
                pass


class _StdlibWsClient:
    """Minimal pure-stdlib async RFC 6455 text WebSocket client for loopback connections."""

    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        self._reader = reader
        self._writer = writer
        self._write_lock = asyncio.Lock()

    @classmethod
    async def connect(cls, url: str, *, timeout: float = WS_CONNECT_TIMEOUT_SEC) -> "_StdlibWsClient":
        async def _connect_impl() -> "_StdlibWsClient":
            parsed = urlparse(url)
            host = parsed.hostname or "127.0.0.1"
            port = parsed.port or (443 if parsed.scheme == "wss" else 80)
            path = parsed.path or "/ycp/v1"
            if parsed.query:
                path += "?" + parsed.query
            use_ssl = parsed.scheme == "wss"
            reader, writer = await asyncio.open_connection(host, port, ssl=use_ssl)
            host_header = _format_host_for_url(host)
            try:
                key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
                req = (
                    f"GET {path} HTTP/1.1\r\n"
                    f"Host: {host_header}:{port}\r\n"
                    f"Upgrade: websocket\r\n"
                    f"Connection: Upgrade\r\n"
                    f"Sec-WebSocket-Key: {key}\r\n"
                    f"Sec-WebSocket-Version: 13\r\n\r\n"
                )
                writer.write(req.encode("ascii"))
                await writer.drain()
                header_blob = await reader.readuntil(b"\r\n\r\n")
                status_line = header_blob.split(b"\r\n", 1)[0].decode("latin1", errors="replace")
                status_parts = status_line.split(" ", 2)
                if (
                    " 101 " not in status_line
                    or len(status_parts) < 2
                    or not status_parts[0].startswith("HTTP/")
                    or status_parts[1] != "101"
                ):
                    raise ConnectionError(f"WebSocket handshake failed: {status_line}")
                expected_accept = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode("ascii")).digest()).decode("ascii")
                if expected_accept.encode("ascii") not in header_blob:
                    raise ConnectionError("Invalid Sec-WebSocket-Accept header")
                return cls(reader, writer)
            except BaseException:
                writer.close()
                with contextlib.suppress(Exception):
                    await writer.wait_closed()
                raise

        return await asyncio.wait_for(_connect_impl(), timeout=timeout)

    @staticmethod
    def _encode_frame(opcode: int, payload: bytes, *, fin: bool = True) -> bytes:
        mask = secrets.token_bytes(4)
        length = len(payload)
        first_byte = (0x80 if fin else 0x00) | (opcode & 0x0F)
        head = bytearray([first_byte])
        if length < 126:
            head.append(0x80 | length)
        elif length < 65536:
            head.append(0x80 | 126)
            head.extend(struct.pack("!H", length))
        else:
            head.append(0x80 | 127)
            head.extend(struct.pack("!Q", length))
        if length:
            mask_rep = (mask * ((length + 3) // 4))[:length]
            masked = (int.from_bytes(payload, "big") ^ int.from_bytes(mask_rep, "big")).to_bytes(length, "big")
        else:
            masked = b""
        return bytes(head) + mask + masked

    async def send_text(self, text: str) -> None:
        payload = text.encode("utf-8")
        if len(payload) <= WS_MAX_SEND_FRAME_BYTES:
            await self._send_frame(0x1, payload, fin=True)
            return
        # Hold _write_lock across all RFC 6455 fragments so concurrent sends never interleave data frames.
        async with self._write_lock:
            total = len(payload)
            for offset in range(0, total, WS_MAX_SEND_FRAME_BYTES):
                end = min(offset + WS_MAX_SEND_FRAME_BYTES, total)
                opcode = 0x1 if offset == 0 else 0x0
                fin = end >= total
                self._writer.write(self._encode_frame(opcode, payload[offset:end], fin=fin))
                await self._writer.drain()

    async def _send_frame(self, opcode: int, payload: bytes, *, fin: bool = True) -> None:
        frame = self._encode_frame(opcode, payload, fin=fin)
        async with self._write_lock:
            self._writer.write(frame)
            await self._writer.drain()

    async def recv_text(self, max_size: int = 8 * 1024 * 1024) -> Optional[str]:
        chunks: List[bytes] = []
        total = 0
        in_text_fragment = False
        while True:
            hdr = await self._reader.readexactly(2)
            fin = (hdr[0] & 0x80) != 0
            opcode = hdr[0] & 0x0F
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
            if length == 126:
                length = struct.unpack("!H", await self._reader.readexactly(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", await self._reader.readexactly(8))[0]
            if opcode == 0x2:
                with contextlib.suppress(Exception):
                    await self._send_frame(0x8, struct.pack("!H", 1003))
                raise ValueError("Unexpected binary WebSocket frame")
            if opcode not in (0x0, 0x1, 0x8, 0x9, 0xA):
                with contextlib.suppress(Exception):
                    await self._send_frame(0x8, struct.pack("!H", 1002))
                raise ValueError(f"Unsupported WebSocket opcode: 0x{opcode:x}")
            if length > max_size or (opcode in (0x1, 0x0) and total + length > max_size):
                raise ValueError(f"WebSocket message exceeds max_size ({max_size} bytes)")
            mask = await self._reader.readexactly(4) if masked else b""
            data = await self._reader.readexactly(length)
            if masked:
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
            if opcode == 0x8:  # close
                return None
            if opcode == 0x9:  # ping -> pong
                if len(data) > 125:
                    raise ValueError("WebSocket ping payload exceeds 125 bytes")
                await self._send_frame(0xA, data)
                continue
            if opcode == 0xA:  # pong
                continue
            if opcode == 0x1:
                if in_text_fragment:
                    with contextlib.suppress(Exception):
                        await self._send_frame(0x8, struct.pack("!H", 1002))
                    raise ValueError("Unexpected text frame while fragmented message is in progress")
                if fin:
                    return data.decode("utf-8", errors="replace")
                in_text_fragment = True
                chunks.append(data)
                total += len(data)
                continue
            if opcode == 0x0:
                if not in_text_fragment:
                    with contextlib.suppress(Exception):
                        await self._send_frame(0x8, struct.pack("!H", 1002))
                    raise ValueError("Unexpected continuation frame without active text message")
                chunks.append(data)
                total += len(data)
                if fin:
                    return b"".join(chunks).decode("utf-8", errors="replace")

    async def close(self) -> None:
        try:
            await self._send_frame(0x8, b"")
        except Exception:
            pass
        try:
            self._writer.close()
            await self._writer.wait_closed()
        except Exception:
            pass


class YcpConnector:
    """High-level bidirectional YCP v1.0 connector client."""

    def __init__(
        self,
        name: str,
        version: str = "1.0.0",
        capabilities: Optional[List[str]] = None,
        prompt_hint: Optional[str] = None,
        token: Optional[str] = None,
        gateway_url: Optional[str] = None,
        transport: Optional[str] = None,
        mcp_server_name: Optional[str] = None,
        mcp_description: str = "",
    ):
        self.name = name
        self.version = version
        raw_caps = list(capabilities) if capabilities is not None else ["inbox", "outbox"]
        self.capabilities: List[str] = []
        for cap in raw_caps:
            canon = _CAPABILITY_ALIASES.get(cap, cap)
            if canon not in self.capabilities:
                self.capabilities.append(canon)
        self.prompt_hint = prompt_hint
        self.token = token or os.environ.get("YCP_TOKEN", "").strip()
        self.gateway_url = gateway_url or discover_gateway_url()
        self.transport = (transport or os.environ.get("YCP_TRANSPORT", "ws")).strip().lower()
        self.config: Dict[str, Any] = load_injected_config()

        self.connector_id: str = os.environ.get("YCP_CONNECTOR_ID", "")
        self.session_id: str = ""
        self.bindings: List[Dict[str, Any]] = []
        self.heartbeat_sec: float = 30.0

        raw_mcp_name = mcp_server_name if mcp_server_name is not None else name.replace("-", "_")
        self._mcp_server_name = _sanitize_mcp_server_name(raw_mcp_name, fallback=name.replace("-", "_"))
        self._mcp_description = mcp_description or f"MCP server exposed by {name}"
        self._mcp_tools: Dict[str, McpToolSpec] = {}
        self._local_mcp: Optional[LocalMcpHttpServer] = None
        self._extra_mcp_servers: List[Dict[str, Any]] = []
        self._dynamic_mcp_routes: Dict[str, Dict[str, Any]] = {}
        self._shutdown_handlers: List[Callable[[], Awaitable[None]]] = []
        self._outbox_handler: Optional[Callable[[Dict[str, Any]], Awaitable[Optional[str]]]] = None
        self._stream_handler: Optional[Callable[[Dict[str, Any]], Awaitable[None]]] = None
        self._react_handler: Optional[Callable[[Dict[str, Any]], Awaitable[None]]] = None
        self._auth_updated_handler: Optional[Callable[[Dict[str, Any]], Awaitable[None]]] = None
        self._context_handler: Optional[Callable[[Dict[str, Any]], Awaitable[Dict[str, Any]]]] = None
        self._media_handler: Optional[Callable[[Dict[str, Any]], Awaitable[Dict[str, Any]]]] = None
        self._bindings_handler: Optional[Callable[[List[Dict[str, Any]]], Awaitable[None]]] = None
        self._on_ready_handler: Optional[Callable[[], Awaitable[None]]] = None

        self._next_id = 1
        self._pending: Dict[int, asyncio.Future] = {}
        self._send_fn: Optional[Callable[[str], Awaitable[None]]] = None
        self._stop = asyncio.Event()
        self._terminal_disconnect_reason: Optional[str] = None
        self._running = False
        self._active_ws: Optional[_StdlibWsClient] = None
        self._reader_task: Optional[asyncio.Task[Any]] = None
        self._heartbeat_task: Optional[asyncio.Task[Any]] = None
        self._bg_tasks: Set[asyncio.Task[Any]] = set()

    # ---------- Decorators ----------

    def on_ready(self, fn: Callable[[], Awaitable[None]]):
        self._on_ready_handler = fn
        return fn

    def on_outbox(self, fn: Callable[[Dict[str, Any]], Awaitable[Optional[str]]]):
        """Handle an outbound `OutboxEnvelope`. Return an optional `externalMessageId` to auto-ack,
        or raise an exception to auto-nack with retryable error."""
        self._outbox_handler = fn
        return fn

    def on_stream(self, fn: Callable[[Dict[str, Any]], Awaitable[None]]):
        """Handle transient `notifications/outbox/stream` streaming card updates."""
        self._stream_handler = fn
        if "outbox.stream" not in self.capabilities:
            self.capabilities.append("outbox.stream")
        return fn

    def on_react(self, fn: Callable[[Dict[str, Any]], Awaitable[None]]):
        """Handle transient `notifications/outbox/react` reaction toggle notifications."""
        self._react_handler = fn
        if "outbox.react" not in self.capabilities:
            self.capabilities.append("outbox.react")
        return fn

    def on_auth_updated(self, fn: Callable[[Dict[str, Any]], Awaitable[None]]):
        """Handle `notifications/auth/updated` pushes after secondary OAuth/UAT changes."""
        self._auth_updated_handler = fn
        return fn

    def on_context(self, fn: Callable[[Dict[str, Any]], Awaitable[Dict[str, Any]]]):
        self._context_handler = fn
        if "resources.context" not in self.capabilities:
            self.capabilities.append("resources.context")
        return fn

    def on_media(self, fn: Callable[[Dict[str, Any]], Awaitable[Dict[str, Any]]]):
        self._media_handler = fn
        if "resources.media" not in self.capabilities:
            self.capabilities.append("resources.media")
        return fn

    def on_bindings_updated(self, fn: Callable[[List[Dict[str, Any]]], Awaitable[None]]):
        self._bindings_handler = fn
        return fn

    def mcp_tool(
        self,
        name: str,
        description: str,
        *,
        read_only: bool = True,
        destructive: bool = False,
        input_schema: Optional[Dict[str, Any]] = None,
        annotations: Optional[Dict[str, Any]] = None,
        domain: Optional[str] = None,
    ):
        """Register a standard MCP tool served by this connector's embedded loopback Streamable HTTP MCP server."""

        def decorator(fn: Callable[[Dict[str, Any]], Awaitable[Any]]):
            self._mcp_tools[name] = McpToolSpec(
                name=name,
                description=description,
                read_only=read_only,
                destructive=destructive,
                input_schema=input_schema or {"type": "object", "properties": {}},
                annotations=dict(annotations) if isinstance(annotations, dict) else None,
                domain=domain.strip() if isinstance(domain, str) and domain.strip() else None,
                handler=fn,
            )
            if "mcp" not in self.capabilities:
                self.capabilities.append("mcp")
            return fn

        return decorator

    def on_shutdown(self, fn: Callable[[], Awaitable[None]]):
        """Register an async cleanup callback awaited when `run()` exits."""
        self._shutdown_handlers.append(fn)
        return fn

    def expose_mcp_server(self, spec: Dict[str, Any]) -> None:
        """Declare an external standard MCP server (http / stdio) to expose to bound Bots."""
        copied = dict(spec)
        raw_src = copied.get("source")
        norm_src = raw_src.strip() if isinstance(raw_src, str) else ""
        copied["source"] = norm_src or "external"
        self._extra_mcp_servers.append(copied)
        if "mcp" not in self.capabilities:
            self.capabilities.append("mcp")

    def _ensure_local_mcp_started(self) -> LocalMcpHttpServer:
        if self._local_mcp is None:
            self._local_mcp = LocalMcpHttpServer(
                self._mcp_server_name,
                self.version,
                self._mcp_description,
                self._mcp_tools,
            )
        self._local_mcp.start(asyncio.get_running_loop())
        return self._local_mcp

    def mount_dynamic_mcp_route(
        self,
        path: str,
        *,
        server_name: str,
        description: str,
        tools: Dict[str, McpToolSpec],
        mount: str = "bot_and_tasks",
        risk_default: str = "write",
        source: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Mount or atomically update a secondary MCP server route on this connector's loopback HTTP listener."""
        norm_path = LocalMcpHttpServer._normalize_route_path(path)
        self._dynamic_mcp_routes[norm_path] = {
            "server_name": server_name,
            "description": description,
            "tools": dict(tools),
            "mount": mount,
            "risk_default": risk_default,
            "source": source,
        }
        if "mcp" not in self.capabilities:
            self.capabilities.append("mcp")
        mcp = self._ensure_local_mcp_started()
        return mcp.set_route(
            norm_path,
            server_name=server_name,
            description=description,
            tools=tools,
            mount=mount,
            risk_default=risk_default,
            source=source,
        )

    def unmount_dynamic_mcp_route(self, path: str) -> bool:
        """Remove a previously mounted secondary MCP route."""
        norm_path = LocalMcpHttpServer._normalize_route_path(path)
        removed = self._dynamic_mcp_routes.pop(norm_path, None) is not None
        if self._local_mcp is not None:
            removed = self._local_mcp.remove_route(norm_path) or removed
        return removed

    def _collect_mcp_servers(self) -> List[Dict[str, Any]]:
        servers: List[Dict[str, Any]] = []
        seen_names: Set[str] = set()
        if self._mcp_tools or self._dynamic_mcp_routes:
            mcp = self._ensure_local_mcp_started()
            for rpath, rmeta in self._dynamic_mcp_routes.items():
                mcp.set_route(
                    rpath,
                    server_name=rmeta["server_name"],
                    description=rmeta["description"],
                    tools=rmeta["tools"],
                    mount=rmeta["mount"],
                    risk_default=rmeta["risk_default"],
                    source=rmeta.get("source"),
                )
            for ref in mcp.list_ycp_refs():
                rname = str(ref.get("name") or "")
                if rname:
                    seen_names.add(rname)
                servers.append(ref)
        for extra in self._extra_mcp_servers:
            ename = str(extra.get("name") or "").strip() if isinstance(extra, dict) else ""
            if ename and ename in seen_names:
                sys.stderr.write(
                    f"[{self.name}] warning: skipping extraMcpServers entry {ename!r} (conflicts with built-in/upstream MCP server name)\n"
                )
                sys.stderr.flush()
                continue
            if ename:
                seen_names.add(ename)
            servers.append(extra)
        return servers

    async def notify_mcp_changed(self) -> None:
        """Push `notifications/mcp/list_changed` so running Bot/Task sessions hot-reload MCP servers."""
        if self._send_fn:
            await self._send_fn(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/mcp/list_changed",
                        "params": {"mcpServers": self._collect_mcp_servers()},
                    },
                    ensure_ascii=False,
                )
            )

    # ---------- Outbound RPC helpers ----------

    async def call(self, method: str, params: Optional[Dict[str, Any]] = None, timeout: float = 30.0) -> Any:
        send_fn = self._send_fn
        if not send_fn:
            raise RuntimeError("Connector is not connected")
        rid = self._next_id
        self._next_id += 1
        frame = json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or {}}, ensure_ascii=False)
        loop = asyncio.get_running_loop()
        fut = loop.create_future()
        self._pending[rid] = fut
        try:
            await send_fn(frame)
            return await asyncio.wait_for(fut, timeout=timeout)
        finally:
            self._pending.pop(rid, None)

    async def push_events(self, events: List[Dict[str, Any]]) -> Dict[str, Any]:
        return await self.call("inbox/push", {"events": events})

    async def push_event(
        self,
        *,
        event_id: str,
        text: str,
        thread_id: str,
        sender_id: str,
        sender_name: Optional[str] = None,
        sender_role: str = "user",
        channel_id: Optional[str] = None,
        channel_type: str = "group",
        channel_name: Optional[str] = None,
        reply_to_id: Optional[str] = None,
        is_thread_scoped: bool = False,
        addressed: bool = False,
        priority: str = "normal",
        event_type: str = "im.message.created",
        bot_id: Optional[str] = None,
        attachments: Optional[List[Dict[str, Any]]] = None,
        url: Optional[str] = None,
        meta: Optional[Dict[str, Any]] = None,
        occurred_at: Optional[int] = None,
    ) -> Dict[str, Any]:
        ev: Dict[str, Any] = {
            "eventId": event_id,
            "type": event_type,
            "thread": {
                "id": thread_id,
                "channelType": channel_type,
                "isThreadScoped": is_thread_scoped,
            },
            "sender": {
                "id": sender_id,
                "role": sender_role,
            },
            "content": {
                "text": text,
                "attachments": attachments or [],
            },
            "routing": {
                "addressed": addressed,
                "priority": priority if priority in ("low", "normal", "high", "urgent") else "normal",
            },
            "occurredAt": occurred_at or int(time.time() * 1000),
            "meta": meta or {},
        }
        if bot_id:
            ev["botId"] = bot_id
        if channel_id:
            ev["thread"]["channelId"] = channel_id
        if channel_name:
            ev["thread"]["channelName"] = channel_name
        if reply_to_id:
            ev["thread"]["replyToId"] = reply_to_id
        if sender_name:
            ev["sender"]["name"] = sender_name
        if url:
            ev["url"] = url
        return await self.push_events([ev])

    async def resolve_interaction(
        self,
        *,
        interaction_id: str,
        bot_id: str,
        decision: str,
        actor_id: str,
        actor_name: Optional[str] = None,
        actor_role: str = "owner",
        option_id: Optional[str] = None,
        edited_text: Optional[str] = None,
        comment: Optional[str] = None,
    ) -> Dict[str, Any]:
        params: Dict[str, Any] = {
            "interactionId": interaction_id,
            "botId": bot_id,
            "decision": decision,
            "actor": {"id": actor_id, "role": actor_role},
        }
        if actor_name:
            params["actor"]["name"] = actor_name
        if option_id:
            params["optionId"] = option_id
        if edited_text is not None:
            params["editedText"] = edited_text
        if comment is not None:
            params["comment"] = comment
        return await self.call("interactions/resolve", params)

    async def abort_stream(
        self,
        *,
        stream_id: str,
        bot_id: str,
        actor_id: str,
        actor_name: Optional[str] = None,
        actor_role: str = "owner",
        reason: Optional[str] = None,
    ) -> Dict[str, Any]:
        params: Dict[str, Any] = {
            "streamId": stream_id,
            "botId": bot_id,
            "actor": {"id": actor_id, "role": actor_role},
        }
        if actor_name:
            params["actor"]["name"] = actor_name
        if reason:
            params["reason"] = reason
        return await self.call("stream/abort", params)

    async def outbox_pull(
        self,
        bot_id: Optional[str] = None,
        limit: int = 20,
        lease_sec: int = 60,
    ) -> Dict[str, Any]:
        params: Dict[str, Any] = {
            "limit": max(1, min(50, int(limit))),
            "leaseSec": max(5, min(600, int(lease_sec))),
        }
        if bot_id and str(bot_id).strip():
            params["botId"] = str(bot_id).strip()
        return await self.call("outbox/pull", params)

    async def outbox_extend(
        self,
        outbox_id: str,
        lease_token: str,
        extend_sec: int = 60,
        *,
        lease_sec: Optional[int] = None,
    ) -> Dict[str, Any]:
        sec = lease_sec if lease_sec is not None else extend_sec
        params: Dict[str, Any] = {
            "outboxId": outbox_id,
            "leaseToken": lease_token,
            "leaseSec": max(5, min(600, int(sec))),
        }
        return await self.call("outbox/extend", params)

    async def outbox_ack(self, outbox_id: str, lease_token: str, external_message_id: Optional[str] = None) -> Dict[str, Any]:
        params: Dict[str, Any] = {"outboxId": outbox_id, "leaseToken": lease_token}
        if external_message_id:
            params["externalMessageId"] = external_message_id
        return await self.call("outbox/ack", params)

    async def outbox_nack(
        self,
        outbox_id: str,
        lease_token: str,
        error: str,
        disposition: str = "retryable",
        retry_after_sec: Optional[int] = None,
    ) -> Dict[str, Any]:
        norm = {"retry": "retryable", "failed": "permanent"}.get(disposition, disposition)
        params: Dict[str, Any] = {
            "outboxId": outbox_id,
            "leaseToken": lease_token,
            "disposition": norm,
            "error": error,
        }
        if retry_after_sec is not None:
            params["retryAfterSec"] = retry_after_sec
        return await self.call("outbox/nack", params)

    async def report_status(self, state: str = "ok", detail: str = "", metrics: Optional[Dict[str, Any]] = None) -> None:
        norm = "ok" if state == "healthy" else state
        params: Dict[str, Any] = {"state": norm, "detail": detail}
        if metrics is not None:
            params["metrics"] = metrics
        await self.call("status/report", params)

    async def kv_get(self, key: str) -> Optional[str]:
        res = await self.call("kv/get", {"key": key})
        return res.get("value") if isinstance(res, dict) else None

    async def kv_set(self, key: str, value: Optional[str]) -> None:
        if value is None:
            await self.call("kv/delete", {"key": key})
        else:
            await self.call("kv/set", {"key": key, "value": value})

    # ---------- Frame dispatch & lifecycle ----------

    def _spawn_task(self, coro: Awaitable[Any]) -> asyncio.Task[Any]:
        task = asyncio.create_task(coro)  # type: ignore[arg-type]
        self._bg_tasks.add(task)

        def _done(t: asyncio.Task[Any]) -> None:
            self._bg_tasks.discard(t)
            if t.cancelled():
                return
            exc = t.exception()
            if exc is not None:
                sys.stderr.write(f"[{self.name}] background task error: {exc}\n")
                sys.stderr.flush()

        task.add_done_callback(_done)
        return task

    def _fail_pending(self, exc: Exception) -> None:
        futs = list(self._pending.values())
        self._pending.clear()
        try:
            running_loop = asyncio.get_running_loop()
        except RuntimeError:
            running_loop = None
        for fut in futs:
            if fut.done():
                continue
            fut_loop = fut.get_loop()
            if running_loop is fut_loop or not fut_loop.is_running():
                with contextlib.suppress(Exception):
                    fut.set_exception(exc)
            else:
                with contextlib.suppress(Exception):
                    fut_loop.call_soon_threadsafe(lambda f=fut, e=exc: (not f.done()) and f.set_exception(e))

    async def _handle_request(self, req_id: Any, method: str, params: Any) -> None:
        try:
            if not isinstance(params, dict):
                await self._send_error(req_id, -32602, "Invalid params: expected JSON object")
                return
            if method == "context/read":
                if not self._context_handler:
                    await self._send_error(req_id, -32601, "context/read is not implemented")
                    return
                res = await self._context_handler(params)
                await self._send_response(req_id, res)
            elif method == "media/fetch":
                if not self._media_handler:
                    await self._send_error(req_id, -32601, "media/fetch is not implemented")
                    return
                res = await self._media_handler(params)
                await self._send_response(req_id, res)
            else:
                await self._send_error(req_id, -32601, f"Method not found: {method}")
        except Exception as exc:
            try:
                await self._send_error(req_id, -32000, str(exc))
            except Exception:
                pass

    async def _dispatch_frame(self, raw: str) -> None:
        try:
            msg = json.loads(raw)
        except Exception:
            return
        if not isinstance(msg, dict):
            return

        # Response to one of our outgoing requests
        if "id" in msg and "method" not in msg:
            rid = msg["id"]
            fut = self._pending.get(rid)
            if fut and not fut.done():
                if "error" in msg and msg["error"] is not None:
                    err = msg["error"]
                    if isinstance(err, dict):
                        fut.set_exception(RuntimeError(f"YCP RPC error {err.get('code')}: {err.get('message')}"))
                    else:
                        fut.set_exception(RuntimeError(f"YCP RPC error: {err}"))
                else:
                    fut.set_result(msg.get("result"))
            return

        method = msg.get("method")
        req_id = msg.get("id")
        if not isinstance(method, str) or not method:
            if req_id is not None:
                self._spawn_task(self._send_error(req_id, -32600, "Invalid Request: missing method"))
            return

        raw_params = msg.get("params")
        if raw_params is None:
            params: Dict[str, Any] = {}
        elif isinstance(raw_params, dict):
            params = raw_params
        else:
            if req_id is not None:
                self._spawn_task(self._send_error(req_id, -32602, "Invalid params: expected JSON object"))
            return

        if req_id is None:
            # Daemon -> Connector notification
            if method == "notifications/outbox/deliver":
                self._spawn_task(self._handle_outbox_deliver(params))
            elif method == "notifications/outbox/stream":
                if self._stream_handler:
                    self._spawn_task(self._stream_handler(params))
            elif method == "notifications/outbox/react":
                if self._react_handler:
                    self._spawn_task(self._react_handler(params))
            elif method == "notifications/auth/updated":
                if self._auth_updated_handler:
                    self._spawn_task(self._auth_updated_handler(params))
            elif method == "notifications/bindings/updated":
                raw_bindings = params.get("bindings")
                self.bindings = raw_bindings if isinstance(raw_bindings, list) else []
                if self._bindings_handler:
                    self._spawn_task(self._bindings_handler(self.bindings))
            elif method == "notifications/disconnect":
                reason = str(params.get("reason", "") or "")
                if _is_terminal_disconnect_reason(reason):
                    self._terminal_disconnect_reason = reason
                    sys.stderr.write(
                        f"[{self.name}] terminal disconnect from daemon ({reason}); stopping reconnect loop\n"
                    )
                    sys.stderr.flush()
                    self._stop.set()
                else:
                    sys.stderr.write(f"[{self.name}] disconnected by daemon: {reason}\n")
                    sys.stderr.flush()
            return

        # Daemon -> Connector request: dispatch as a task so handlers invoking YCP RPCs never deadlock read_loop
        self._spawn_task(self._handle_request(req_id, method, params))

    async def _handle_outbox_deliver(self, env: Dict[str, Any]) -> None:
        outbox_id = env.get("outboxId", "")
        lease_token = env.get("leaseToken", "")
        if not self._outbox_handler:
            try:
                await self.outbox_nack(outbox_id, lease_token, "Connector has no outbox handler", disposition="permanent")
            except Exception as exc:
                sys.stderr.write(f"[{self.name}] outbox/nack failed for {outbox_id}: {exc}\n")
                sys.stderr.flush()
            return
        try:
            ext_id = await self._outbox_handler(env)
        except OutboxError as exc:
            try:
                await self.outbox_nack(
                    outbox_id,
                    lease_token,
                    str(exc),
                    disposition=exc.disposition,
                    retry_after_sec=exc.retry_after_sec,
                )
            except Exception as nack_exc:
                sys.stderr.write(f"[{self.name}] outbox/nack failed for {outbox_id}: {nack_exc}\n")
                sys.stderr.flush()
            return
        except Exception as exc:
            try:
                await self.outbox_nack(outbox_id, lease_token, str(exc), disposition="retryable")
            except Exception as nack_exc:
                sys.stderr.write(f"[{self.name}] outbox/nack failed for {outbox_id}: {nack_exc}\n")
                sys.stderr.flush()
            return
        # Delivery already succeeded; never call outbox/nack if outbox/ack fails.
        try:
            await self.outbox_ack(outbox_id, lease_token, external_message_id=ext_id)
        except Exception as ack_exc:
            sys.stderr.write(f"[{self.name}] warning: outbox/ack failed after delivery for {outbox_id}: {ack_exc}\n")
            sys.stderr.flush()

    async def _send_response(self, req_id: Any, result: Any) -> None:
        if self._send_fn:
            await self._send_fn(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": result}, ensure_ascii=False))

    async def _send_error(self, req_id: Any, code: int, message: str) -> None:
        if self._send_fn:
            await self._send_fn(
                json.dumps({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}}, ensure_ascii=False)
            )

    async def _handshake(self) -> None:
        mcp_servers = self._collect_mcp_servers()
        if mcp_servers and "mcp" not in self.capabilities:
            self.capabilities.append("mcp")
        init_params: Dict[str, Any] = {
            "protocolVersion": PROTOCOL_VERSION,
            "token": self.token,
            "clientInfo": {"name": self.name, "version": self.version, "language": "python", "pid": os.getpid()},
            "capabilities": self.capabilities,
            "mcpServers": mcp_servers,
        }
        if self.prompt_hint:
            init_params["promptHint"] = self.prompt_hint
        res = await self.call("initialize", init_params, timeout=15.0)
        self.connector_id = res.get("connectorId", self.connector_id)
        self.session_id = res.get("sessionId", "")
        self.bindings = res.get("bindings", [])
        self.heartbeat_sec = max(10.0, float(res.get("heartbeatMs", 30000)) / 1000.0)
        if self._send_fn:
            await self._send_fn(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}))

    async def _heartbeat_loop(
        self,
        on_failure: Optional[Callable[[], Awaitable[None]]] = None,
    ) -> None:
        while not self._stop.is_set():
            try:
                await asyncio.wait_for(self._stop.wait(), timeout=self.heartbeat_sec)
                return
            except asyncio.TimeoutError:
                pass
            try:
                await self.call("ping", {}, timeout=10.0)
            except Exception as exc:
                sys.stderr.write(f"[{self.name}] heartbeat failed: {exc}\n")
                sys.stderr.flush()
                if on_failure is not None:
                    try:
                        await on_failure()
                    except Exception:
                        pass
                return

    async def _run_stdio(self) -> None:
        for stream in (sys.stdin, sys.stdout, sys.stderr):
            reconf = getattr(stream, "reconfigure", None)
            if callable(reconf):
                try:
                    reconf(encoding="utf-8", errors="replace")
                except Exception:
                    pass
        loop = asyncio.get_running_loop()
        write_lock = asyncio.Lock()

        async def send_line(line: str) -> None:
            async with write_lock:
                sys.stdout.write(line + "\n")
                sys.stdout.flush()

        self._send_fn = send_line
        reader_task: Optional[asyncio.Task[Any]] = None
        hb: Optional[asyncio.Task[Any]] = None

        line_queue: asyncio.Queue[Optional[str]] = asyncio.Queue()

        def _stdin_reader() -> None:
            def _push(item: Optional[str]) -> None:
                if not loop.is_closed():
                    with contextlib.suppress(RuntimeError):
                        loop.call_soon_threadsafe(line_queue.put_nowait, item)

            try:
                while not self._stop.is_set():
                    line = sys.stdin.readline()
                    if not line:
                        break
                    _push(line)
            except Exception as exc:
                sys.stderr.write(f"[{self.name}] stdin read error: {exc}\n")
                sys.stderr.flush()
            finally:
                _push(None)

        Thread(target=_stdin_reader, name=f"{self.name}-stdin", daemon=True).start()

        async def read_loop() -> None:
            try:
                while not self._stop.is_set():
                    line = await line_queue.get()
                    if line is None:
                        break
                    text = line.strip()
                    if text:
                        await self._dispatch_frame(text)
            finally:
                self._fail_pending(ConnectionError("Stdio disconnected"))

        async def _on_hb_fail() -> None:
            if reader_task is not None and not reader_task.done():
                reader_task.cancel()

        try:
            reader_task = asyncio.create_task(read_loop())
            self._reader_task = reader_task
            await self._handshake()
            hb = asyncio.create_task(self._heartbeat_loop(on_failure=_on_hb_fail))
            self._heartbeat_task = hb
            if self._on_ready_handler:
                self._spawn_task(self._on_ready_handler())
            stop_task = asyncio.create_task(self._stop.wait())
            try:
                await asyncio.wait({reader_task, stop_task}, return_when=asyncio.FIRST_COMPLETED)
            finally:
                stop_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await stop_task
        finally:
            self._send_fn = None
            if hb is not None:
                hb.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await hb
            if reader_task is not None:
                reader_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await reader_task
            self._reader_task = None
            self._heartbeat_task = None
            self._fail_pending(ConnectionError("Disconnected"))

    async def _run_ws(self) -> None:
        backoff = 1.0
        while not self._stop.is_set():
            ws: Optional[_StdlibWsClient] = None
            reader_task: Optional[asyncio.Task[Any]] = None
            hb: Optional[asyncio.Task[Any]] = None
            hb_failed = False
            try:
                ws = await _StdlibWsClient.connect(self.gateway_url)
                if self._stop.is_set():
                    break
                self._active_ws = ws
                self._send_fn = ws.send_text

                async def read_loop() -> None:
                    assert ws is not None
                    fail_exc: Exception = ConnectionError("WebSocket disconnected")
                    try:
                        while not self._stop.is_set():
                            txt = await ws.recv_text()
                            if txt is None:
                                break
                            await self._dispatch_frame(txt)
                    except Exception as exc:
                        fail_exc = exc
                        raise
                    finally:
                        self._fail_pending(fail_exc)

                async def _on_hb_fail() -> None:
                    nonlocal hb_failed
                    hb_failed = True
                    if ws is not None:
                        await ws.close()
                    if reader_task is not None and not reader_task.done():
                        reader_task.cancel()

                reader_task = asyncio.create_task(read_loop())
                self._reader_task = reader_task
                await self._handshake()
                backoff = 1.0
                hb = asyncio.create_task(self._heartbeat_loop(on_failure=_on_hb_fail))
                self._heartbeat_task = hb
                if self._on_ready_handler:
                    self._spawn_task(self._on_ready_handler())
                try:
                    await reader_task
                except asyncio.CancelledError:
                    if not hb_failed and not self._stop.is_set():
                        raise
            except Exception as exc:
                sys.stderr.write(f"[{self.name}] WS connection error ({self.gateway_url}): {exc}\n")
                sys.stderr.flush()
            finally:
                self._send_fn = None
                if hb is not None:
                    hb.cancel()
                    with contextlib.suppress(asyncio.CancelledError, Exception):
                        await hb
                if reader_task is not None:
                    reader_task.cancel()
                    with contextlib.suppress(asyncio.CancelledError, Exception):
                        await reader_task
                self._reader_task = None
                self._heartbeat_task = None
                self._active_ws = None
                self._fail_pending(ConnectionError("Disconnected"))
                if ws is not None:
                    await ws.close()
            if self._stop.is_set() or self._terminal_disconnect_reason is not None:
                break
            delay = _jittered_backoff(backoff)
            try:
                await asyncio.wait_for(self._stop.wait(), timeout=delay)
                break
            except asyncio.TimeoutError:
                pass
            backoff = min(backoff * 2.0, 30.0)

    async def run(self) -> None:
        if self._stop.is_set():
            return
        self._running = True
        try:
            if self.transport == "stdio":
                await self._run_stdio()
            else:
                await self._run_ws()
        finally:
            self._stop.set()
            if self._heartbeat_task is not None:
                self._heartbeat_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await self._heartbeat_task
                self._heartbeat_task = None
            if self._reader_task is not None:
                self._reader_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await self._reader_task
                self._reader_task = None
            for task in list(self._bg_tasks):
                task.cancel()
            if self._bg_tasks:
                await asyncio.gather(*list(self._bg_tasks), return_exceptions=True)
                self._bg_tasks.clear()
            for cb in list(self._shutdown_handlers):
                with contextlib.suppress(Exception):
                    await cb()
            if self._active_ws is not None:
                ws = self._active_ws
                self._active_ws = None
                await ws.close()
            self._send_fn = None
            self._fail_pending(ConnectionError("Connector stopped"))
            if self._local_mcp is not None:
                mcp = self._local_mcp
                self._local_mcp = None
                await asyncio.to_thread(mcp.close)
            self._running = False

    def stop(self) -> None:
        self._stop.set()
        self._send_fn = None
        self._fail_pending(ConnectionError("Connector stopped"))
        if self._heartbeat_task is not None and not self._heartbeat_task.done():
            self._heartbeat_task.cancel()
        if self._reader_task is not None and not self._reader_task.done():
            self._reader_task.cancel()
        if self._active_ws is not None:
            try:
                self._active_ws._writer.close()
            except Exception:
                pass
        if self._local_mcp is not None:
            self._local_mcp.cancel_active_futures()
            if not self._running:
                mcp = self._local_mcp
                self._local_mcp = None
                mcp.close()
