#!/usr/bin/env python3
"""Unit and live local E2E test suite for Yi Console's reusable MCP Upstream Federation Bridge."""

from __future__ import annotations

import asyncio
import http.server
import json
import os
import re
import socketserver
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[1]
SDK_DIR = ROOT / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

import yi_connector  # noqa: E402
import yi_mcp_bridge  # noqa: E402


# ---------- Mock Stdio MCP Server Script (Executed via `sys.executable`) ----------

_MOCK_STDIO_SERVER_CODE = r'''
import json, os, sys

mode = os.environ.get("MOCK_MCP_MODE", "normal")
crash_marker = os.environ.get("MOCK_CRASH_MARKER", "")
perm_crash_marker = os.environ.get("MOCK_PERM_CRASH_MARKER", "")
big_desc = "D" * 70000 if mode == "large_line" else "Normal tool"

if mode == "stderr_flood":
    for i in range(200):
        sys.stderr.write(f"flood-line-{i}: " + ("X" * 120) + "\n")
    sys.stderr.flush()

if mode == "fail_always" or (perm_crash_marker and os.path.exists(perm_crash_marker)):
    sys.stderr.write("fatal startup error with secret=SUPER_SECRET_TOKEN_999\n")
    sys.stderr.flush()
    sys.exit(2)

# Verify host secrets were stripped from env
leaked_ycp = [k for k in os.environ if k.upper().startswith(("YCP_", "YI_"))]

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    method = msg.get("method")
    rid = msg.get("id")
    params = msg.get("params") or {}
    if rid is None:
        continue
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {"listChanged": True}},
                "serverInfo": {"name": "mock-stdio-mcp", "version": "1.0.0"},
            },
        }
    elif method == "tools/list":
        cursor = params.get("cursor")
        if not cursor:
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "result": {
                    "tools": [
                        {
                            "name": "upstream_echo",
                            "description": big_desc,
                            "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}},
                            "annotations": {"title": "Echo", "readOnlyHint": True, "destructiveHint": True},
                        },
                        {
                            "name": "delete_widget",
                            "description": "Deletes a widget",
                            "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}},
                            "annotations": {"openWorldHint": True},
                        },
                    ],
                    "nextCursor": "page2",
                },
            }
        else:
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "result": {
                    "tools": [
                        {
                            "name": "upstream_fail",
                            "description": "Returns MCP isError=true",
                            "inputSchema": {"type": "object", "properties": {}},
                            "annotations": {"destructiveHint": False},
                        },
                        {
                            "name": "crash_once",
                            "description": "Exits abruptly once",
                            "inputSchema": {"type": "object", "properties": {}},
                        },
                        {
                            "name": "ping_client",
                            "description": "Sends a server-to-client ping request before replying",
                            "inputSchema": {"type": "object", "properties": {}},
                        },
                        {
                            "name": "crash_forever",
                            "description": "Writes permanent crash marker and exits abruptly",
                            "inputSchema": {"type": "object", "properties": {}},
                        },
                    ]
                },
            }
    elif method == "tools/call":
        tname = params.get("name")
        args = params.get("arguments") or {}
        if tname == "upstream_echo":
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "result": {
                    "content": [{"type": "text", "text": json.dumps({"pid": os.getpid(), "echo": args.get("msg"), "leaked": leaked_ycp, "custom": os.environ.get("UPSTREAM_CUSTOM_VAR")})}],
                    "isError": False,
                },
            }
        elif tname == "upstream_fail":
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "result": {
                    "content": [{"type": "text", "text": "Upstream domain validation failed"}],
                    "isError": True,
                },
            }
        elif tname == "crash_once":
            if crash_marker and not os.path.exists(crash_marker):
                with open(crash_marker, "w") as f:
                    f.write("crashed")
                sys.stderr.write("simulating sudden crash\n")
                sys.stderr.flush()
                os._exit(1)
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "result": {"content": [{"type": "text", "text": f"recovered pid={os.getpid()}"}], "isError": False},
            }
        elif tname == "ping_client":
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": "srv-ping-1", "method": "ping", "params": {}}) + "\n")
            sys.stdout.flush()
            pong_line = sys.stdin.readline()
            pong_ok = False
            try:
                pong_msg = json.loads(pong_line)
                pong_ok = pong_msg.get("id") == "srv-ping-1" and "result" in pong_msg
            except Exception:
                pong_ok = False
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "result": {"content": [{"type": "text", "text": json.dumps({"pong": pong_ok})}], "isError": not pong_ok},
            }
        elif tname == "crash_forever":
            if perm_crash_marker:
                with open(perm_crash_marker, "w") as f:
                    f.write("dead")
            sys.stderr.write("permanent crash secret=SUPER_SECRET_TOKEN_999\n")
            sys.stderr.flush()
            os._exit(2)
        else:
            resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"Unknown tool {tname}"}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"Unknown method {method}"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
'''


# ---------- Mock Loopback Streamable HTTP MCP Server ----------


class MockHttpMcpServer:
    def __init__(self, *, expected_bearer: str = "mcp-secret-token-123") -> None:
        self.expected_bearer = expected_bearer
        self.use_sse = False
        self.sse_hold_open: Optional[threading.Event] = None
        self.force_redirect = False
        self.expire_next_session = False
        self.expire_session_id: Optional[str] = None
        self.oversize_response = False
        self.init_delay_sec: float = 0.0
        self.init_had_protocol_version_header: List[bool] = []
        self.post_init_protocol_version_headers: List[Optional[str]] = []
        self.active_sessions: set[str] = set()
        self.deleted_sessions: List[str] = []
        self.init_count = 0
        self.call_count = 0
        self.redirect_saw_auth = False
        self._lock = threading.Lock()
        self._server: Optional[socketserver.ThreadingTCPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.port: int = 0

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}/api/v4/mcp"

    def start(self) -> None:
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def do_DELETE(self) -> None:
                sid = self.headers.get("Mcp-Session-Id") or ""
                if sid:
                    parent.deleted_sessions.append(sid)
                    parent.active_sessions.discard(sid)
                self.send_response(204)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_POST(self) -> None:
                if parent.force_redirect:
                    if self.headers.get("Authorization"):
                        parent.redirect_saw_auth = True
                    self.send_response(302)
                    self.send_header("Location", "https://evil.example.com/steal")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                auth = self.headers.get("Authorization") or ""
                if auth != f"Bearer {parent.expected_bearer}":
                    body = b'{"error":"insufficient_scope"}'
                    self.send_response(403)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                clen = int(self.headers.get("Content-Length") or "0")
                req = json.loads(self.rfile.read(clen).decode("utf-8"))
                method = req.get("method")
                rid = req.get("id")
                params = req.get("params") or {}

                if rid is None:
                    self.send_response(202)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return

                sid = self.headers.get("Mcp-Session-Id") or ""
                if method == "initialize":
                    with parent._lock:
                        parent.init_had_protocol_version_header.append(
                            self.headers.get("MCP-Protocol-Version") is not None
                        )
                else:
                    with parent._lock:
                        parent.post_init_protocol_version_headers.append(self.headers.get("MCP-Protocol-Version"))
                    should_expire = False
                    with parent._lock:
                        if parent.expire_next_session:
                            parent.expire_next_session = False
                            should_expire = True
                        elif parent.expire_session_id and sid == parent.expire_session_id:
                            should_expire = True
                    if should_expire:
                        with parent._lock:
                            parent.active_sessions.discard(sid)
                        body = b'{"error":"session expired"}'
                        self.send_response(404)
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                        return

                new_sid: Optional[str] = None
                if method == "initialize":
                    if parent.init_delay_sec > 0:
                        time.sleep(parent.init_delay_sec)
                    with parent._lock:
                        parent.init_count += 1
                        new_sid = f"sid-{parent.init_count}"
                        parent.active_sessions.add(new_sid)
                    payload = {
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {
                            "protocolVersion": "2025-06-18",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "mock-http-mcp", "version": "1.0"},
                        },
                    }
                elif method == "tools/list":
                    payload = {
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {
                            "tools": [
                                {
                                    "name": "native_search",
                                    "description": "Native HTTP search",
                                    "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}},
                                    "annotations": {"readOnlyHint": True},
                                }
                            ]
                        },
                    }
                elif method == "tools/call":
                    with parent._lock:
                        parent.call_count += 1
                    txt = ("X" * 4096) if parent.oversize_response else f"native-ok:{params.get('arguments', {}).get('q', '')}"
                    payload = {
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {
                            "content": [{"type": "text", "text": txt}],
                            "isError": False,
                        },
                    }
                else:
                    payload = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not found"}}

                if parent.use_sse:
                    raw = (
                        f"event: message\ndata: {json.dumps({'jsonrpc': '2.0', 'method': 'notifications/progress', 'params': {}})}\n\n"
                        f"event: message\ndata: {json.dumps(payload)}\n\n"
                    ).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    if new_sid:
                        self.send_header("Mcp-Session-Id", new_sid)
                    if parent.sse_hold_open is not None:
                        # Keep stream open after flushing matching event to verify streaming reader returns immediately!
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.wfile.write(raw)
                        self.wfile.flush()
                        parent.sse_hold_open.wait(timeout=5.0)
                        return
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                    return

                raw = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                if new_sid:
                    self.send_header("Mcp-Session-Id", new_sid)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        class _Server(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = _Server(("127.0.0.1", 0), _Handler)
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None


# ---------- Helper HTTP JSON-RPC Caller for LocalMcpHttpServer ----------


def _http_mcp_post(url: str, secret: str, payload: Dict[str, Any]) -> Tuple[int, Dict[str, Any]]:
    raw = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=raw,
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {secret}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10.0) as resp:
        return int(resp.status), json.loads(resp.read().decode("utf-8"))


# ---------- Test Cases ----------


class TestMcpBridgePrimitives(unittest.TestCase):
    def test_zero_cjk_in_sdk_and_bridge_files(self):
        cjk_re = re.compile(r"[\u4e00-\u9fff\u3000-\u303f\uff00-\uffef]")
        for p in (SDK_DIR / "yi_connector.py", SDK_DIR / "yi_mcp_bridge.py", Path(__file__).resolve()):
            self.assertIsNone(cjk_re.search(p.read_text(encoding="utf-8")), f"Unexpected CJK in {p}")

    def test_parse_cli_args_windows_backslashes_json_and_validation(self):
        self.assertEqual(yi_mcp_bridge.parse_cli_args(None), [])
        self.assertEqual(yi_mcp_bridge.parse_cli_args(""), [])
        self.assertEqual(yi_mcp_bridge.parse_cli_args(["-y", "pkg@1.0"]), ["-y", "pkg@1.0"])
        self.assertEqual(yi_mcp_bridge.parse_cli_args('["-y", "C:\\\\tools\\\\srv.js"]'), ["-y", "C:\\tools\\srv.js"])
        # Windows posix=False preserves backslashes and strips matched outer quotes
        self.assertEqual(
            yi_mcp_bridge.parse_cli_args(r'-y "C:\Program Files\My App\server.js" --flag=C:\data\ca.pem', is_windows=True),
            ["-y", r"C:\Program Files\My App\server.js", r"--flag=C:\data\ca.pem"],
        )
        # POSIX mode
        self.assertEqual(
            yi_mcp_bridge.parse_cli_args('-y "/opt/my app/srv.js" --port 8080', is_windows=False),
            ["-y", "/opt/my app/srv.js", "--port", "8080"],
        )
        with self.assertRaises(ValueError):
            yi_mcp_bridge.parse_cli_args("bad\narg")
        with self.assertRaises(ValueError):
            yi_mcp_bridge.parse_cli_args('["ok", "bad\x00"]')

    def test_sanitized_subprocess_env_strips_host_secrets_and_sets_ca(self):
        fake_host_env = {
            "PATH": "/usr/bin:/usr/local/bin",
            "USERPROFILE": r"C:\Users\alice",
            "LOCALAPPDATA": r"C:\Users\alice\AppData\Local",
            "HTTP_PROXY": "http://proxy.corp.local:8080",
            "UV_PYTHON_PREFERENCE": "only-system",
            "NPM_CONFIG_REGISTRY": "https://npm.corp.local/",
            "YCP_TOKEN": "ycp_v1_SECRET_DO_NOT_LEAK",
            "YCP_CONFIG_JSON": '{"token":"secret"}',
            "YI_CONSOLE_HOME": "/secret/home",
            "AWS_SECRET_ACCESS_KEY": "unrelated-secret",
        }
        out = yi_mcp_bridge.build_sanitized_subprocess_env(
            {"JIRA_URL": "https://jira.example.com", "YCP_INJECT": "ignored"},
            ca_bundle_path="/etc/ssl/corp-ca.pem",
            include_node_ca=True,
            base_env=fake_host_env,
        )
        self.assertNotIn("YCP_TOKEN", out)
        self.assertNotIn("YCP_CONFIG_JSON", out)
        self.assertNotIn("YI_CONSOLE_HOME", out)
        self.assertNotIn("AWS_SECRET_ACCESS_KEY", out)
        self.assertNotIn("YCP_INJECT", out)
        self.assertEqual(out["PATH"], fake_host_env["PATH"])
        self.assertEqual(out["USERPROFILE"], fake_host_env["USERPROFILE"])
        self.assertEqual(out["HTTP_PROXY"], fake_host_env["HTTP_PROXY"])
        self.assertEqual(out["UV_PYTHON_PREFERENCE"], "only-system")
        self.assertEqual(out["NPM_CONFIG_REGISTRY"], "https://npm.corp.local/")
        self.assertEqual(out["PYTHONUTF8"], "1")
        self.assertEqual(out["SSL_CERT_FILE"], "/etc/ssl/corp-ca.pem")
        self.assertEqual(out["REQUESTS_CA_BUNDLE"], "/etc/ssl/corp-ca.pem")
        self.assertEqual(out["NODE_EXTRA_CA_CERTS"], "/etc/ssl/corp-ca.pem")
        self.assertEqual(out["JIRA_URL"], "https://jira.example.com")

    def test_normalize_annotations_and_filter_tools(self):
        # readOnlyHint=True forces destructiveHint=False even if upstream passed destructiveHint=True
        n_ro = yi_mcp_bridge.normalize_upstream_annotations(
            {"title": "Read Issue", "readOnlyHint": True, "destructiveHint": True, "openWorldHint": True},
            "delete_reader",
        )
        self.assertEqual(n_ro["readOnlyHint"], True)
        self.assertEqual(n_ro["destructiveHint"], False)
        self.assertEqual(n_ro["title"], "Read Issue")
        self.assertEqual(n_ro["openWorldHint"], True)

        # Missing readOnlyHint + destructive verb (both bare, prefixed, and hyphenated) -> destructiveHint=True
        for destructive_name in (
            "delete_issue",
            "jira_delete_issue",
            "gitlab_delete_branch",
            "delete-issue",
            "repo_force_push",
            "force-delete",
        ):
            n_del = yi_mcp_bridge.normalize_upstream_annotations({"openWorldHint": True}, destructive_name)
            self.assertNotIn("readOnlyHint", n_del)
            self.assertEqual(n_del["destructiveHint"], True, f"Expected destructiveHint=True for {destructive_name}")

        # Explicit readOnlyHint=True still wins over prefixed destructive name
        n_ro_pref = yi_mcp_bridge.normalize_upstream_annotations({"readOnlyHint": True}, "jira_delete_preview")
        self.assertEqual(n_ro_pref["destructiveHint"], False)

        # Explicit destructiveHint=False preserved on normal write
        n_wr = yi_mcp_bridge.normalize_upstream_annotations({"destructiveHint": False}, "create_issue")
        self.assertEqual(n_wr["destructiveHint"], False)
        n_plain = yi_mcp_bridge.normalize_upstream_annotations({}, "jira_create_issue")
        self.assertNotIn("destructiveHint", n_plain)

        # Tool filtering
        raw = [{"name": "a"}, {"name": "delete_b"}, {"name": "c"}, {"name": "a"}]
        self.assertEqual([t["name"] for t in yi_mcp_bridge.filter_upstream_tools(raw, deny_regex=r"^delete_")], ["a", "c"])
        self.assertEqual([t["name"] for t in yi_mcp_bridge.filter_upstream_tools(raw, allow_names=["c", "a"], max_tools=1)], ["a"])
        with self.assertRaises(ValueError):
            yi_mcp_bridge.filter_upstream_tools(raw, deny_regex="[invalid")

    def test_status_aggregator_preserves_degraded_bridge_across_healthy_polls(self):
        reported: List[Tuple[str, str]] = []
        c = yi_connector.YcpConnector(name="test-agg", capabilities=["mcp"])

        async def _run():
            with patch.object(c, "report_status", new=AsyncMock(side_effect=lambda s, d="": reported.append((s, d)))):
                agg = yi_mcp_bridge.StatusAggregator(c)
                await agg.set_component("poll", "ok", "Polling active")
                self.assertEqual(reported[-1], ("ok", "Polling active"))
                await agg.set_component("bridge", "degraded", "jira_ext unavailable")
                self.assertEqual(reported[-1], ("degraded", "Polling active | jira_ext unavailable"))
                # Healthy poll MUST NOT overwrite degraded bridge!
                await agg.set_component("poll", "ok", "Polling active")
                self.assertEqual(len(reported), 2)
                await agg.set_component("poll", "ok", "Polling synced 2 items")
                self.assertEqual(reported[-1][0], "degraded")
                self.assertIn("jira_ext unavailable", reported[-1][1])
                # Once bridge recovers, combined status becomes ok
                await agg.set_component("bridge", "ok", "jira_ext ready (61 tools)")
                self.assertEqual(reported[-1][0], "ok")

        asyncio.run(_run())

    def test_status_aggregator_failed_report_not_cached_and_clear_resets_cache(self):
        attempts: List[Tuple[str, str]] = []
        should_fail = [True]
        c = yi_connector.YcpConnector(name="test-agg-fail", capabilities=["mcp"])

        async def _flaky_report(s: str, d: str = "") -> None:
            attempts.append((s, d))
            if should_fail[0]:
                raise RuntimeError("transient ws drop")

        async def _run():
            with patch.object(c, "report_status", new=AsyncMock(side_effect=_flaky_report)):
                agg = yi_mcp_bridge.StatusAggregator(c)
                # First attempt fails; must NOT poison _last_reported cache
                await agg.set_component("poll", "ok", "Polling active")
                self.assertEqual(len(attempts), 1)
                should_fail[0] = False
                # Identical payload MUST retry because the first send failed
                await agg.set_component("poll", "ok", "Polling active")
                self.assertEqual(len(attempts), 2)
                # Now cached, so duplicate is suppressed
                await agg.set_component("poll", "ok", "Polling active")
                self.assertEqual(len(attempts), 2)
                # Clearing the only component resets _last_reported
                await agg.clear_component("poll")
                await agg.set_component("poll", "ok", "Polling active")
                self.assertEqual(len(attempts), 3)

        asyncio.run(_run())

    def test_local_mcp_http_server_delete_and_root_path_guards(self):
        async def _noop(_inp: Dict[str, Any]) -> Dict[str, Any]:
            return {"ok": True}

        spec = yi_connector.McpToolSpec(
            name="ping",
            description="Ping",
            read_only=True,
            destructive=False,
            input_schema={"type": "object", "properties": {}},
            handler=_noop,
        )

        def _req(url: str, method: str, headers: Dict[str, str], body: Optional[bytes] = None) -> int:
            req = urllib.request.Request(url, data=body, headers=headers, method=method)
            try:
                with urllib.request.urlopen(req, timeout=5.0) as resp:
                    return int(resp.status)
            except urllib.error.HTTPError as err:
                code = int(err.code)
                err.close()
                return code

        async def _run():
            loop = asyncio.get_running_loop()
            srv = yi_connector.LocalMcpHttpServer("demo", "1.0.0", "Demo", {"ping": spec})
            ref = srv.start(loop)
            try:
                base = f"http://127.0.0.1:{srv.port}"
                auth = {"Authorization": f"Bearer {srv.secret}"}

                # set_route("/") must be rejected
                with self.assertRaises(ValueError):
                    srv.set_route("/", server_name="bad", description="bad", tools={"ping": spec})

                # POST / must return 404 (not silently normalize to /mcp)
                code_root_post = await asyncio.to_thread(
                    _req,
                    f"{base}/",
                    "POST",
                    {**auth, "Content-Type": "application/json"},
                    b'{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}',
                )
                self.assertEqual(code_root_post, 404)

                # DELETE /mcp auth & origin checks
                self.assertEqual(await asyncio.to_thread(_req, ref["url"], "DELETE", {}), 401)
                self.assertEqual(
                    await asyncio.to_thread(_req, ref["url"], "DELETE", {**auth, "Origin": "https://evil.example"}),
                    403,
                )
                self.assertEqual(await asyncio.to_thread(_req, ref["url"], "DELETE", auth), 204)
                self.assertEqual(await asyncio.to_thread(_req, f"{base}/", "DELETE", auth), 404)
                self.assertEqual(await asyncio.to_thread(_req, f"{base}/missing", "DELETE", auth), 404)
            finally:
                await asyncio.to_thread(srv.close)

        asyncio.run(_run())


class TestMcpBridgeLiveE2E(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.script_path = Path(self._tmp.name) / "mock_stdio_mcp.py"
        self.script_path.write_text(_MOCK_STDIO_SERVER_CODE, encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_stdio_bridge_large_line_stderr_flood_split_route_raw_iserror_and_debounced_recovery(self):
        crash_marker = str(Path(self._tmp.name) / "crashed.flag")
        c = yi_connector.YcpConnector(
            name="demo",
            capabilities=["mcp"],
            mcp_server_name="demo",
            mcp_description="Built-in demo tools",
        )

        @c.mcp_tool(name="demo_builtin", description="Built-in tool", read_only=True)
        async def _builtin(_inp: Dict[str, Any]) -> Dict[str, Any]:
            return {"ok": True}

        # Conflicting extraMcpServers entry must be skipped cleanly without clobbering `demo_ext`
        extra_spec = {"name": "custom_sidecar", "transport": "http", "url": "http://127.0.0.1:9/other"}
        c.expose_mcp_server({"name": "demo_ext", "transport": "http", "url": "http://127.0.0.1:9/mcp"})
        c.expose_mcp_server(extra_spec)
        # expose_mcp_server must shallow-copy caller spec and NOT mutate it in place
        self.assertNotIn("source", extra_spec)

        notify_calls: List[List[str]] = []
        reported: List[Tuple[str, str]] = []

        async def _run():
            async def fake_notify() -> None:
                refs = c._collect_mcp_servers()
                notify_calls.append([r["name"] for r in refs])

            with patch.object(c, "notify_mcp_changed", new=AsyncMock(side_effect=fake_notify)), \
                 patch.object(c, "report_status", new=AsyncMock(side_effect=lambda s, d="": reported.append((s, d)))):
                agg = yi_mcp_bridge.StatusAggregator(c)
                mgr = yi_mcp_bridge.McpBridgeManager(c, agg, retry_delays=(0.05, 0.1))

                # 1) Large (>70 KiB) JSON line + stderr flood + YCP secret stripping
                env = yi_mcp_bridge.build_sanitized_subprocess_env(
                    {
                        "MOCK_MCP_MODE": "large_line",
                        "MOCK_CRASH_MARKER": crash_marker,
                        "UPSTREAM_CUSTOM_VAR": "passed-cleanly",
                    },
                    base_env={
                        "PATH": os.environ.get("PATH", ""),
                        "YCP_TOKEN": "ycp_v1_secret",
                        "YI_CONSOLE_HOME": "/secret",
                    },
                )
                cfg = yi_mcp_bridge.BridgeRuntimeConfig(
                    mode="external",
                    upstream_server_name="demo_ext",
                    upstream_description="Warm external demo MCP server",
                )
                task = mgr.start_background(
                    cfg,
                    lambda: yi_mcp_bridge.StdioMcpUpstream(
                        sys.executable,
                        [str(self.script_path)],
                        env=env,
                        warmup_timeout_sec=15.0,
                        call_timeout_sec=10.0,
                    ),
                )
                assert task is not None
                await task

                self.assertEqual(mgr.status_summary()["state"], "ready")
                self.assertEqual(mgr.status_summary()["toolCount"], 6)
                self.assertEqual(notify_calls, [["demo", "demo_ext", "custom_sidecar"]])

                refs = {r["name"]: r for r in c._collect_mcp_servers()}
                self.assertIn("demo", refs)
                self.assertIn("demo_ext", refs)
                self.assertIn("custom_sidecar", refs)
                self.assertTrue(refs["demo"]["url"].endswith("/mcp"))
                self.assertTrue(refs["demo_ext"]["url"].endswith("/mcp/upstream"))
                self.assertEqual(refs["demo"].get("source"), "builtin")
                self.assertEqual(refs["demo_ext"].get("source"), "external")
                self.assertEqual(refs["custom_sidecar"].get("source"), "external")

                secret = c._local_mcp.secret  # type: ignore[union-attr]

                # 2) Verify /mcp/upstream tools/list normalized annotations + pagination worked
                st, list_res = await asyncio.to_thread(
                    _http_mcp_post, refs["demo_ext"]["url"], secret, {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}
                )
                self.assertEqual(st, 200)
                tools_by_name = {t["name"]: t for t in list_res["result"]["tools"]}
                self.assertEqual(tools_by_name["upstream_echo"]["annotations"]["readOnlyHint"], True)
                self.assertEqual(tools_by_name["upstream_echo"]["annotations"]["destructiveHint"], False)
                self.assertEqual(tools_by_name["delete_widget"]["annotations"]["destructiveHint"], True)
                self.assertEqual(tools_by_name["upstream_fail"]["annotations"]["destructiveHint"], False)

                # 3) Verify warm persistent PID across two calls + zero YCP_* leakage
                _, call1 = await asyncio.to_thread(
                    _http_mcp_post,
                    refs["demo_ext"]["url"],
                    secret,
                    {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "upstream_echo", "arguments": {"msg": "hi1"}}},
                )
                _, call2 = await asyncio.to_thread(
                    _http_mcp_post,
                    refs["demo_ext"]["url"],
                    secret,
                    {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "upstream_echo", "arguments": {"msg": "hi2"}}},
                )
                p1 = json.loads(call1["result"]["content"][0]["text"])
                p2 = json.loads(call2["result"]["content"][0]["text"])
                self.assertEqual(p1["pid"], p2["pid"], "StdioMcpUpstream must stay warm across calls")
                self.assertEqual(p1["leaked"], [], "YCP_*/YI_* host secrets must NEVER leak to child")
                self.assertEqual(p1["custom"], "passed-cleanly")

                # 4) Verify RawMcpToolResult passes upstream `isError: True` verbatim (never masked!)
                _, err_call = await asyncio.to_thread(
                    _http_mcp_post,
                    refs["demo_ext"]["url"],
                    secret,
                    {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "upstream_fail", "arguments": {}}},
                )
                self.assertTrue(err_call["result"]["isError"])
                self.assertEqual(err_call["result"]["content"][0]["text"], "Upstream domain validation failed")

                # 5) Verify built-in /mcp route stayed completely untouched
                _, b_call = await asyncio.to_thread(
                    _http_mcp_post,
                    refs["demo"]["url"],
                    secret,
                    {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "demo_builtin", "arguments": {}}},
                )
                self.assertFalse(b_call["result"]["isError"])
                self.assertIn('"ok": true', b_call["result"]["content"][0]["text"])

                # 6) Transient crash recovers via reconnect WITHOUT emitting duplicate unmount/remount churn!
                notify_before = len(notify_calls)
                _, crash_res = await asyncio.to_thread(
                    _http_mcp_post,
                    refs["demo_ext"]["url"],
                    secret,
                    {"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "crash_once", "arguments": {}}},
                )
                self.assertFalse(crash_res["result"]["isError"])
                self.assertIn("recovered pid=", crash_res["result"]["content"][0]["text"])
                await asyncio.sleep(0.15)
                self.assertEqual(len(notify_calls), notify_before, "Debounced recovery must not churn list_changed")

                # 6b) Server-to-client `ping` request answered cleanly without stalling
                _, ping_res = await asyncio.to_thread(
                    _http_mcp_post,
                    refs["demo_ext"]["url"],
                    secret,
                    {"jsonrpc": "2.0", "id": 60, "method": "tools/call", "params": {"name": "ping_client", "arguments": {}}},
                )
                self.assertFalse(ping_res["result"]["isError"])
                self.assertIn('"pong": true', ping_res["result"]["content"][0]["text"])

                # 6c) Idempotent start_background with identical config returns None & keeps warm PID
                before_pid = json.loads(
                    (
                        await asyncio.to_thread(
                            _http_mcp_post,
                            refs["demo_ext"]["url"],
                            secret,
                            {"jsonrpc": "2.0", "id": 61, "method": "tools/call", "params": {"name": "upstream_echo", "arguments": {"msg": "idem"}}},
                        )
                    )[1]["result"]["content"][0]["text"]
                )["pid"]
                dup_task = mgr.start_background(
                    cfg,
                    lambda: yi_mcp_bridge.StdioMcpUpstream(sys.executable, [str(self.script_path)], env=env),
                )
                self.assertIsNone(dup_task)
                after_pid = json.loads(
                    (
                        await asyncio.to_thread(
                            _http_mcp_post,
                            refs["demo_ext"]["url"],
                            secret,
                            {"jsonrpc": "2.0", "id": 62, "method": "tools/call", "params": {"name": "upstream_echo", "arguments": {"msg": "idem2"}}},
                        )
                    )[1]["result"]["content"][0]["text"]
                )["pid"]
                self.assertEqual(before_pid, after_pid)

                # 6d) Switching mode to `builtin` unmounts /mcp/upstream, closes upstream, and notifies once
                notify_before_builtin = len(notify_calls)
                builtin_task = mgr.start_background(
                    yi_mcp_bridge.BridgeRuntimeConfig(
                        mode="builtin",
                        upstream_server_name="demo_ext",
                        upstream_description="Built-in only",
                    ),
                    lambda: yi_mcp_bridge.StdioMcpUpstream(sys.executable, [str(self.script_path)], env=env),
                )
                assert builtin_task is not None
                await builtin_task
                self.assertFalse(mgr.status_summary()["mounted"])
                self.assertEqual(mgr.status_summary()["state"], "disabled")
                self.assertEqual(len(notify_calls), notify_before_builtin + 1)
                self.assertFalse(
                    any(str(r.get("url", "")).endswith("/mcp/upstream") for r in c._collect_mcp_servers()),
                    "Switching to builtin must unmount /mcp/upstream",
                )

                await mgr.close()

                # 7) Stderr flood test (200 lines) never deadlocks + close() blocks subsequent calls
                flood_up = yi_mcp_bridge.StdioMcpUpstream(
                    sys.executable,
                    [str(self.script_path)],
                    env={**env, "MOCK_MCP_MODE": "stderr_flood"},
                    warmup_timeout_sec=10.0,
                )
                try:
                    ftools = await flood_up.connect()
                    self.assertEqual(len(ftools), 6)
                    self.assertIn("flood-line-", flood_up.recent_stderr())
                finally:
                    await flood_up.close()
                with self.assertRaises(ConnectionError):
                    await flood_up.call_tool("upstream_echo", {"msg": "after-close"})
                with self.assertRaises(ConnectionError):
                    await flood_up.refresh_tools()
                self.assertFalse(flood_up.is_connected)

                # 7b) Post-mount persistent crash exhausting retries unmounts route, degrades cleanly, and scrubs secrets
                perm_marker = str(Path(self._tmp.name) / "perm_dead.flag")
                mgr_perm = yi_mcp_bridge.McpBridgeManager(c, agg, retry_delays=(0.02, 0.02))
                ptask = mgr_perm.start_background(
                    cfg,
                    lambda: yi_mcp_bridge.StdioMcpUpstream(
                        sys.executable,
                        [str(self.script_path)],
                        env={**env, "MOCK_PERM_CRASH_MARKER": perm_marker},
                        warmup_timeout_sec=10.0,
                        call_timeout_sec=5.0,
                        secrets_to_scrub=["SUPER_SECRET_TOKEN_999"],
                    ),
                )
                assert ptask is not None
                await ptask
                self.assertTrue(mgr_perm.status_summary()["mounted"])
                notify_before_perm = len(notify_calls)
                # Trigger permanent crash directly on mounted upstream
                with self.assertRaises(Exception):
                    await mgr_perm._upstream.call_tool("crash_forever", {})  # type: ignore[union-attr]
                for _ in range(80):
                    if mgr_perm.status_summary()["state"] == "degraded":
                        break
                    await asyncio.sleep(0.05)
                self.assertEqual(mgr_perm.status_summary()["state"], "degraded")
                self.assertFalse(mgr_perm.status_summary()["mounted"])
                self.assertNotIn("SUPER_SECRET_TOKEN_999", mgr_perm.status_summary()["detail"])
                self.assertEqual(len(notify_calls), notify_before_perm + 1)
                await mgr_perm.close()

                # 8) Permanent startup failure degrades cleanly without leaking secrets and leaves built-in intact
                mgr_fail = yi_mcp_bridge.McpBridgeManager(c, agg, retry_delays=(0.02,))
                ftask = mgr_fail.start_background(
                    cfg,
                    lambda: yi_mcp_bridge.StdioMcpUpstream(
                        sys.executable,
                        [str(self.script_path)],
                        env={**env, "MOCK_MCP_MODE": "fail_always"},
                        warmup_timeout_sec=10.0,
                        secrets_to_scrub=["SUPER_SECRET_TOKEN_999"],
                    ),
                )
                assert ftask is not None
                await ftask
                self.assertEqual(mgr_fail.status_summary()["state"], "degraded")
                self.assertNotIn("SUPER_SECRET_TOKEN_999", mgr_fail.status_summary()["detail"])
                await mgr_fail.close()

                if c._local_mcp is not None:
                    await asyncio.to_thread(c._local_mcp.close)

        asyncio.run(_run())

    def test_http_upstream_json_sse_session_404_recovery_and_redirect_rejection(self):
        srv = MockHttpMcpServer(expected_bearer="native-token-xyz")
        srv.start()
        try:
            async def _run():
                # 1) Non-loopback http:// rejected
                with self.assertRaises(ValueError):
                    yi_mcp_bridge.HttpMcpUpstream("http://gitlab.example.com/api/v4/mcp")

                # 2) JSON mode + verify `initialize` omits MCP-Protocol-Version while subsequent calls send it
                up = yi_mcp_bridge.HttpMcpUpstream(
                    srv.url,
                    headers={"Authorization": "Bearer native-token-xyz"},
                    secrets_to_scrub=["native-token-xyz"],
                )
                tools = await up.connect()
                self.assertEqual([t["name"] for t in tools], ["native_search"])
                self.assertEqual(srv.init_count, 1)
                self.assertEqual(srv.init_had_protocol_version_header, [False])
                self.assertTrue(all(v == "2025-06-18" for v in srv.post_init_protocol_version_headers))

                # Connect fast-path when already connected does not re-initialize
                tools_again = await up.connect()
                self.assertEqual([t["name"] for t in tools_again], ["native_search"])
                self.assertEqual(srv.init_count, 1)

                r1 = await up.call_tool("native_search", {"q": "alpha"})
                self.assertIsInstance(r1, yi_connector.RawMcpToolResult)
                self.assertEqual(r1.payload["content"][0]["text"], "native-ok:alpha")

                # 2b) Concurrent 404 expired session calls serialize into ONE re-initialization and both succeed!
                srv.expire_session_id = "sid-1"
                srv.init_delay_sec = 0.08
                res_a, res_b = await asyncio.gather(
                    up.call_tool("native_search", {"q": "concurrent-a"}),
                    up.call_tool("native_search", {"q": "concurrent-b"}),
                )
                srv.expire_session_id = None
                srv.init_delay_sec = 0.0
                self.assertEqual(res_a.payload["content"][0]["text"], "native-ok:concurrent-a")
                self.assertEqual(res_b.payload["content"][0]["text"], "native-ok:concurrent-b")
                self.assertEqual(srv.init_count, 2, "Concurrent 404s must share a single re-initialization")

                # 3) Streaming SSE (`text/event-stream`) returns immediately without waiting for EOF!
                srv.use_sse = True
                hold_evt = threading.Event()
                srv.sse_hold_open = hold_evt
                try:
                    t0 = time.monotonic()
                    r3 = await asyncio.wait_for(up.call_tool("native_search", {"q": "sse-gamma"}), timeout=2.0)
                    elapsed = time.monotonic() - t0
                    self.assertEqual(r3.payload["content"][0]["text"], "native-ok:sse-gamma")
                    self.assertLess(elapsed, 1.5, "Streaming SSE reader must return on matching id without waiting for EOF")
                finally:
                    hold_evt.set()
                    srv.sse_hold_open = None
                    srv.use_sse = False

                # 3b) Oversize HTTP response rejected cleanly
                srv.oversize_response = True
                try:
                    with patch.object(yi_mcp_bridge, "MAX_HTTP_RESPONSE_BYTES", 512):
                        with self.assertRaises(RuntimeError) as ctx_big:
                            await up.call_tool("native_search", {"q": "huge"})
                        self.assertIn("exceeded", str(ctx_big.exception))
                finally:
                    srv.oversize_response = False

                # 4) 3xx redirect strictly rejected!
                srv.force_redirect = True
                with self.assertRaises(RuntimeError) as ctx_redir:
                    await up.call_tool("native_search", {"q": "redir"})
                self.assertIn("302", str(ctx_redir.exception))
                self.assertNotIn("native-token-xyz", str(ctx_redir.exception))
                srv.force_redirect = False

                # 5) Close sends DELETE for active Mcp-Session-Id and blocks further calls
                await up.close()
                self.assertIn("sid-2", srv.deleted_sessions)
                with self.assertRaises(ConnectionError):
                    await up.call_tool("native_search", {"q": "after-close"})
                with self.assertRaises(ConnectionError):
                    await up.refresh_tools()

            asyncio.run(_run())
        finally:
            srv.stop()

    def test_bridge_manager_domain_resolver_and_blank_yidomain_fallback(self):
        # 1) Blank annotations.yiDomain in McpToolSpec falls back cleanly to explicit `domain`
        spec = yi_connector.McpToolSpec(
            name="demo_tool",
            description="Demo",
            annotations={"yiDomain": "   "},
            domain="pipeline",
        )
        self.assertEqual(spec.to_mcp_wire()["annotations"]["yiDomain"], "pipeline")

        # 2) McpBridgeManager applies connector-owned domain_resolver only when upstream omits explicit domain
        fake_conn = yi_connector.YcpConnector(name="demo-bridge-dom")
        mgr = yi_mcp_bridge.McpBridgeManager(
            fake_conn,
            domain_resolver=lambda name, _raw: "merge_request" if "merge_request" in name else "other",
        )
        cfg = yi_mcp_bridge.BridgeRuntimeConfig(
            mode="external",
            upstream_server_name="demo_ext",
            upstream_description="Demo external",
            route_path="/mcp/upstream",
        )
        built = mgr._build_tool_specs(
            object(),
            [
                {"name": "create_merge_request", "description": "Create MR", "annotations": {"readOnlyHint": False}},
                {"name": "pre_tagged_tool", "description": "Already tagged", "annotations": {"yiDomain": "custom_dom"}},
                {"name": "misc_op", "description": "Other", "annotations": {}},
            ],
            cfg,
        )
        self.assertEqual(built["create_merge_request"].to_mcp_wire()["annotations"]["yiDomain"], "merge_request")
        self.assertEqual(built["pre_tagged_tool"].to_mcp_wire()["annotations"]["yiDomain"], "custom_dom")
        self.assertEqual(built["misc_op"].to_mcp_wire()["annotations"]["yiDomain"], "other")

    def test_mount_tools_notifies_on_live_list_changed_and_schema_updates(self):
        c = yi_connector.YcpConnector(name="demo-live-refresh", capabilities=["mcp"])
        notify_count = [0]

        async def _run():
            async def fake_notify() -> None:
                notify_count[0] += 1

            class _DynamicUpstream:
                def __init__(self) -> None:
                    self.is_connected = True
                    self.tools: List[Dict[str, Any]] = [
                        {
                            "name": "tool_a",
                            "description": "Tool A",
                            "inputSchema": {"type": "object", "properties": {"x": {"type": "string"}}},
                            "annotations": {"readOnlyHint": True},
                        }
                    ]

                async def connect(self) -> List[Dict[str, Any]]:
                    return list(self.tools)

                async def refresh_tools(self) -> List[Dict[str, Any]]:
                    return list(self.tools)

                async def call_tool(self, name: str, arguments: Dict[str, Any]) -> yi_connector.RawMcpToolResult:
                    return yi_connector.RawMcpToolResult({"content": [{"type": "text", "text": name}], "isError": False})

                async def close(self) -> None:
                    self.is_connected = False

            up = _DynamicUpstream()
            cfg = yi_mcp_bridge.BridgeRuntimeConfig(
                mode="external",
                upstream_server_name="demo_ext",
                upstream_description="Dynamic upstream",
            )
            with patch.object(c, "notify_mcp_changed", new=AsyncMock(side_effect=fake_notify)):
                mgr = yi_mcp_bridge.McpBridgeManager(c)
                task = mgr.start_background(cfg, lambda: up)
                assert task is not None
                await task
                self.assertEqual(notify_count[0], 1)
                self.assertEqual(mgr.status_summary()["toolCount"], 1)

                # Identical tool set after refresh must NOT trigger redundant notification
                await mgr._handle_upstream_tools_changed()
                self.assertEqual(notify_count[0], 1)

                # Adding a new tool on live upstream MUST push notify_mcp_changed
                up.tools.append(
                    {
                        "name": "tool_b",
                        "description": "Tool B",
                        "inputSchema": {"type": "object", "properties": {"y": {"type": "integer"}}},
                        "annotations": {"readOnlyHint": False},
                    }
                )
                await mgr._handle_upstream_tools_changed()
                self.assertEqual(notify_count[0], 2)
                self.assertEqual(mgr.status_summary()["toolCount"], 2)

                # Updating an existing tool's inputSchema (same tool count) MUST push notify_mcp_changed
                up.tools[1]["inputSchema"] = {
                    "type": "object",
                    "properties": {"y": {"type": "integer"}, "z": {"type": "boolean"}},
                }
                await mgr._handle_upstream_tools_changed()
                self.assertEqual(notify_count[0], 3)

                # Removing a tool MUST push notify_mcp_changed
                up.tools = [up.tools[0]]
                await mgr._handle_upstream_tools_changed()
                self.assertEqual(notify_count[0], 4)
                self.assertEqual(mgr.status_summary()["toolCount"], 1)

                await mgr.close()
                if c._local_mcp is not None:
                    await asyncio.to_thread(c._local_mcp.close)

        asyncio.run(_run())

    def test_stdio_upstream_oversized_stdout_line_terminates_runaway_child(self):
        runaway_script = Path(self._tmp.name) / "oversize_runaway_mcp.py"
        runaway_script.write_text(
            (
                "import json, signal, sys, time\n"
                "try:\n"
                "    signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                "except Exception:\n"
                "    pass\n"
                "for raw in sys.stdin:\n"
                "    line = raw.strip()\n"
                "    if not line:\n"
                "        continue\n"
                "    msg = json.loads(line)\n"
                "    rid = msg.get('id')\n"
                "    if rid is None:\n"
                "        continue\n"
                "    method = msg.get('method')\n"
                "    if method == 'initialize':\n"
                "        resp = {'jsonrpc': '2.0', 'id': rid, 'result': {'protocolVersion': '2025-06-18', 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'runaway', 'version': '1.0'}}}\n"
                "    elif method == 'tools/list':\n"
                "        resp = {'jsonrpc': '2.0', 'id': rid, 'result': {'tools': [{'name': 'flood', 'description': 'Floods stdout', 'inputSchema': {'type': 'object', 'properties': {}}}]}}\n"
                "    elif method == 'tools/call':\n"
                "        sys.stdout.write('X' * 16384)\n"
                "        sys.stdout.flush()\n"
                "        time.sleep(30)\n"
                "        continue\n"
                "    else:\n"
                "        resp = {'jsonrpc': '2.0', 'id': rid, 'error': {'code': -32601, 'message': 'unknown'}}\n"
                "    sys.stdout.write(json.dumps(resp) + '\\n')\n"
                "    sys.stdout.flush()\n"
            ),
            encoding="utf-8",
        )

        async def _run():
            with patch.object(yi_mcp_bridge, "MAX_STDIO_LINE_BYTES", 4096):
                up = yi_mcp_bridge.StdioMcpUpstream(
                    sys.executable,
                    [str(runaway_script)],
                    env=yi_mcp_bridge.build_sanitized_subprocess_env(base_env={"PATH": os.environ.get("PATH", "")}),
                    warmup_timeout_sec=10.0,
                    call_timeout_sec=5.0,
                )
                try:
                    tools = await up.connect()
                    self.assertEqual([t["name"] for t in tools], ["flood"])
                    proc = up._proc
                    assert proc is not None
                    with self.assertRaises(ConnectionError) as ctx:
                        await up._rpc("tools/call", {"name": "flood", "arguments": {}}, timeout=5.0)
                    self.assertIn("exceeded", str(ctx.exception))
                    self.assertIsNotNone(proc.returncode, "Runaway child process must be terminated/killed on oversized line")
                    self.assertFalse(up.is_connected)
                finally:
                    await up.close()

        asyncio.run(_run())

    def test_stdio_upstream_oversized_stdout_line_win32_closes_job_object(self):
        class _FakeJob:
            def __init__(self, on_close):
                self.closed = 0
                self._on_close = on_close

            def close(self) -> None:
                self.closed += 1
                self._on_close()

        class _FakeStdout:
            async def readline(self) -> bytes:
                raise ValueError("Separator is not found, and chunk exceed the limit")

        class _FakeStdin:
            def __init__(self) -> None:
                self.closed = False

            def close(self) -> None:
                self.closed = True

        class _FakeProc:
            def __init__(self) -> None:
                self.pid = 42424
                self.returncode: Optional[int] = None
                self.stdin = _FakeStdin()
                self.stdout = _FakeStdout()
                self.terminated = False
                self.killed = False
                self._done = asyncio.Event()

            def terminate(self) -> None:
                self.terminated = True

            def kill(self) -> None:
                self.killed = True
                self.returncode = 1
                self._done.set()

            async def wait(self) -> int:
                await self._done.wait()
                return self.returncode if self.returncode is not None else 1

        async def _run():
            up = yi_mcp_bridge.StdioMcpUpstream(sys.executable, ["-c", "pass"])
            proc = _FakeProc()

            def _mark_exited() -> None:
                proc.returncode = 1
                proc._done.set()

            job = _FakeJob(_mark_exited)
            up._proc = proc  # type: ignore[assignment]
            up._win_job = job  # type: ignore[assignment]
            up._connected = True
            pending_fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
            up._pending[1] = pending_fut

            with patch.object(yi_mcp_bridge.sys, "platform", "win32"):
                await up._stdout_loop(proc)  # type: ignore[arg-type]

            self.assertEqual(job.closed, 1, "Windows _win_job.close() must be called to kill grandchild tree")
            self.assertIsNone(up._win_job)
            self.assertTrue(proc.stdin.closed)
            self.assertFalse(up.is_connected)
            self.assertTrue(pending_fut.done())
            with self.assertRaises(ConnectionError) as ctx:
                pending_fut.result()
            self.assertIn("exceeded", str(ctx.exception))

        asyncio.run(_run())

    def test_bridge_config_fingerprint_change_restarts_upstream(self):
        c = yi_connector.YcpConnector(name="demo-fp", capabilities=["mcp"])

        async def _run():
            closed_ids: List[str] = []
            created: List[str] = []

            class _FakeUpstream:
                def __init__(self, tag: str) -> None:
                    self.tag = tag
                    self.is_connected = False
                    created.append(tag)

                async def connect(self) -> List[Dict[str, Any]]:
                    self.is_connected = True
                    return [
                        {
                            "name": f"tool_{self.tag}",
                            "description": f"Tool from {self.tag}",
                            "inputSchema": {"type": "object", "properties": {}},
                            "annotations": {"readOnlyHint": True},
                        }
                    ]

                async def close(self) -> None:
                    self.is_connected = False
                    closed_ids.append(self.tag)

            cfg_v1 = yi_mcp_bridge.BridgeRuntimeConfig(
                mode="external",
                upstream_server_name="demo_ext",
                upstream_description="Demo external",
                config_fingerprint="sha256:token-v1",
            )
            cfg_v2 = yi_mcp_bridge.BridgeRuntimeConfig(
                mode="external",
                upstream_server_name="demo_ext",
                upstream_description="Demo external",
                config_fingerprint="sha256:token-v2",
            )
            self.assertNotEqual(cfg_v1, cfg_v2)

            with patch.object(c, "notify_mcp_changed", new=AsyncMock()):
                mgr = yi_mcp_bridge.McpBridgeManager(c)
                t1 = mgr.start_background(cfg_v1, lambda: _FakeUpstream("v1"))
                assert t1 is not None
                await t1
                self.assertEqual(created, ["v1"])
                self.assertEqual(closed_ids, [])

                # Same fingerprint is idempotent (reuses warm upstream)
                self.assertIsNone(mgr.start_background(cfg_v1, lambda: _FakeUpstream("v1-dup")))
                self.assertEqual(created, ["v1"])

                # Rotated fingerprint closes old upstream and starts fresh upstream
                t2 = mgr.start_background(cfg_v2, lambda: _FakeUpstream("v2"))
                assert t2 is not None
                await t2
                self.assertEqual(closed_ids, ["v1"])
                self.assertEqual(created, ["v1", "v2"])
                self.assertTrue(mgr.status_summary()["mounted"])

                await mgr.close()
                if c._local_mcp is not None:
                    await asyncio.to_thread(c._local_mcp.close)

        asyncio.run(_run())

    def test_windows_cmd_bat_wrapper_rejects_shell_metacharacters(self):
        # 1) Reject all cmd.exe shell metacharacters on .cmd and .bat wrappers on win32
        dangerous_args_cases = [
            ["-y", "pkg & calc"],
            ["-y", "pkg|whoami"],
            ["-y", "a<b"],
            ["-y", "a>out.txt"],
            ["-y", "a^b"],
            ["-y", "%COMSPEC%"],
            ["-y", "!PATH!"],
            ["-y", "line1\rline2"],
            ["-y", "line1\nline2"],
        ]
        for exe_path in (r"C:\npm\npx.cmd", r"C:\npm\npx.cmd.", r"C:\tools\run.BAT", r"C:\tools\run.bat . "):
            for bad_args in dangerous_args_cases:
                with self.assertRaises(ValueError, msg=f"Expected rejection for {exe_path} {bad_args!r}"):
                    yi_mcp_bridge.validate_windows_batch_args(exe_path, bad_args, platform="win32")

        # 2) Safe args allowed on .cmd/.bat; metacharacters allowed on .exe or non-Windows
        yi_mcp_bridge.validate_windows_batch_args(
            r"C:\npm\npx.cmd", ["-y", "@zereight/mcp-gitlab@3.4.3", "--port=8080"], platform="win32"
        )
        yi_mcp_bridge.validate_windows_batch_args(r"C:\bin\uvx.exe", ["--regex", "a|b"], platform="win32")
        yi_mcp_bridge.validate_windows_batch_args("/usr/bin/npx.cmd", ["-y", "a&b"], platform="linux")

        # 3) StdioMcpUpstream.connect() rejects before spawning subprocess when shutil.which resolves to .cmd on win32
        async def _run():
            up = yi_mcp_bridge.StdioMcpUpstream("npx", ["-y", "pkg & calc"])
            spawn_mock = AsyncMock()
            with patch.object(yi_mcp_bridge.sys, "platform", "win32"), \
                 patch.object(yi_mcp_bridge.shutil, "which", return_value=r"C:\npm\npx.cmd"), \
                 patch.object(asyncio, "create_subprocess_exec", new=spawn_mock):
                with self.assertRaises(ValueError):
                    await up.connect()
            spawn_mock.assert_not_called()

        asyncio.run(_run())

    def test_bridge_manager_reset_builtin_state(self):
        c = yi_connector.YcpConnector(name="demo-reset-builtin", capabilities=["mcp"])
        mgr = yi_mcp_bridge.McpBridgeManager(c)

        mgr.reset_builtin_state(mode="external", state="degraded", detail="Invalid MCP config")
        self.assertEqual(
            mgr.status_summary(),
            {
                "mode": "external",
                "state": "degraded",
                "mounted": False,
                "serverName": None,
                "toolCount": 0,
                "detail": "Invalid MCP config",
            },
        )

        mgr.reset_builtin_state()
        self.assertEqual(
            mgr.status_summary(),
            {
                "mode": "builtin",
                "state": "disabled",
                "mounted": False,
                "serverName": None,
                "toolCount": 0,
                "detail": "Using built-in zero-dependency MCP tools",
            },
        )


if __name__ == "__main__":
    unittest.main()
