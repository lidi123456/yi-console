#!/usr/bin/env python3
"""Unit and local E2E tests for the Universal Webhook Gateway connector (`extensions/connectors/webhook`)."""

from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import hmac
import http.client
import importlib.util
import json
import os
import re
import socket
import struct
import subprocess
import sys
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple
from unittest.mock import MagicMock, patch

ROOT = Path(__file__).resolve().parents[1]
WEBHOOK_DIR = ROOT / "connectors" / "webhook"
SDK_DIR = ROOT / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError, WS_MAGIC  # noqa: E402


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


webhook = _load_module("webhook_connector_main", WEBHOOK_DIR / "main.py")


class _MockOutboundServer:
    """Real local HTTP server recording requests and returning configurable responses."""

    def __init__(self) -> None:
        self.requests: List[Dict[str, Any]] = []
        self.next_status = 200
        self.next_body = b'{"ok":true}'
        self.next_headers: Dict[str, str] = {"Content-Type": "application/json", "X-Request-Id": "req-mock-1"}
        self.redirect_target_hits: List[Dict[str, Any]] = []
        self._srv: Optional[ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None

    def start(self) -> int:
        parent = self

        class _Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length") or "0")
                raw = self.rfile.read(length) if length > 0 else b""
                rec = {
                    "method": "POST",
                    "path": self.path,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "body": raw,
                }
                if self.path.startswith("/redirect-target"):
                    parent.redirect_target_hits.append(rec)
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(b"ok")
                    return
                parent.requests.append(rec)
                if self.path.startswith("/redirect"):
                    self.send_response(302)
                    self.send_header(
                        "Location",
                        f"http://127.0.0.1:{self.server.server_address[1]}/redirect-target",
                    )
                    self.end_headers()
                    return
                self.send_response(parent.next_status)
                for k, v in parent.next_headers.items():
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(parent.next_body)))
                self.end_headers()
                self.wfile.write(parent.next_body)

            def do_GET(self) -> None:
                if self.path.startswith("/redirect-target"):
                    parent.redirect_target_hits.append({"method": "GET", "path": self.path})
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"ok")

        self._srv = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self._srv.daemon_threads = True
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)
        self._thread.start()
        return int(self._srv.server_address[1])

    def stop(self) -> None:
        if self._srv is not None:
            self._srv.shutdown()
            self._srv.server_close()
            self._srv = None


class _MockYcpWsGateway:
    """Minimal RFC 6455 asyncio WebSocket server speaking YCP v1.0 for end-to-end tests."""

    def __init__(self) -> None:
        self.initialized_params: Optional[Dict[str, Any]] = None
        self.status_reports: List[Dict[str, Any]] = []
        self.pushed_events: List[Dict[str, Any]] = []
        self.outbox_acks: List[Dict[str, Any]] = []
        self.outbox_nacks: List[Dict[str, Any]] = []
        self.ready_ev = asyncio.Event()
        self.push_ev = asyncio.Event()
        self.ack_ev = asyncio.Event()
        self._writer: Optional[asyncio.StreamWriter] = None
        self._server: Optional[asyncio.base_events.Server] = None
        self.port: int = 0

    @staticmethod
    def _encode_server_text(text: str) -> bytes:
        payload = text.encode("utf-8")
        n = len(payload)
        head = bytearray([0x81])
        if n < 126:
            head.append(n)
        elif n < 65536:
            head.append(126)
            head.extend(struct.pack("!H", n))
        else:
            head.append(127)
            head.extend(struct.pack("!Q", n))
        return bytes(head) + payload

    @staticmethod
    async def _recv_client_text(reader: asyncio.StreamReader) -> Optional[str]:
        while True:
            try:
                hdr = await reader.readexactly(2)
            except asyncio.IncompleteReadError:
                return None
            opcode = hdr[0] & 0x0F
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
            if length == 126:
                length = struct.unpack("!H", await reader.readexactly(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", await reader.readexactly(8))[0]
            mask = await reader.readexactly(4) if masked else b""
            data = await reader.readexactly(length)
            if masked:
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
            if opcode == 0x8:
                return None
            if opcode in (0x9, 0xA):
                continue
            if opcode == 0x1:
                return data.decode("utf-8")

    async def send_json(self, obj: Dict[str, Any]) -> None:
        assert self._writer is not None
        self._writer.write(self._encode_server_text(json.dumps(obj)))
        await self._writer.drain()

    async def _handle_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self._writer = writer
        try:
            hdr = await reader.readuntil(b"\r\n\r\n")
            key = ""
            for line in hdr.decode("latin1").split("\r\n"):
                if line.lower().startswith("sec-websocket-key:"):
                    key = line.split(":", 1)[1].strip()
            accept = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode("ascii")).digest()).decode("ascii")
            writer.write(
                (
                    "HTTP/1.1 101 Switching Protocols\r\n"
                    "Upgrade: websocket\r\n"
                    "Connection: Upgrade\r\n"
                    f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
                ).encode("ascii")
            )
            await writer.drain()

            while True:
                raw = await self._recv_client_text(reader)
                if raw is None:
                    break
                msg = json.loads(raw)
                method = msg.get("method")
                rid = msg.get("id")
                params = msg.get("params") or {}
                if method == "initialize":
                    self.initialized_params = params
                    await self.send_json({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {
                            "protocolVersion": "1.0",
                            "serverInfo": {"name": "mock-ycp", "version": "1.0.0"},
                            "connectorId": "conn_webhook_e2e",
                            "sessionId": "sess_e2e_1",
                            "heartbeatMs": 30000,
                            "bindings": [
                                {
                                    "bindingId": "bind_1",
                                    "botId": "bot_ops",
                                    "botName": "Ops Bot",
                                    "enabled": True,
                                    "scopes": ["inbox:write", "outbox:write", "mcp:expose"],
                                }
                            ],
                            "pendingOutbox": 0,
                        },
                    })
                elif method == "status/report":
                    self.status_reports.append(params)
                    await self.send_json({"jsonrpc": "2.0", "id": rid, "result": {"ok": True}})
                    if params.get("state") == "ok":
                        self.ready_ev.set()
                elif method == "inbox/push":
                    evs = params.get("events") or []
                    self.pushed_events.extend(evs)
                    await self.send_json({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {"results": [{"eventId": e.get("eventId"), "status": "accepted"} for e in evs]},
                    })
                    self.push_ev.set()
                elif method == "outbox/ack":
                    self.outbox_acks.append(params)
                    await self.send_json({"jsonrpc": "2.0", "id": rid, "result": {"ok": True}})
                    self.ack_ev.set()
                elif method == "outbox/nack":
                    self.outbox_nacks.append(params)
                    await self.send_json({"jsonrpc": "2.0", "id": rid, "result": {"ok": True}})
                elif method == "ping":
                    await self.send_json({"jsonrpc": "2.0", "id": rid, "result": {"serverTime": int(time.time() * 1000)}})
                elif rid is not None:
                    await self.send_json({"jsonrpc": "2.0", "id": rid, "result": {}})
        finally:
            writer.close()
            with contextlib.suppress(Exception):
                await writer.wait_closed()

    async def start(self) -> int:
        self._server = await asyncio.start_server(self._handle_client, "127.0.0.1", 0)
        self.port = int(self._server.sockets[0].getsockname()[1])
        return self.port

    async def close(self) -> None:
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()
            self._server = None


def _http_request(
    port: int,
    method: str,
    path: str,
    body: bytes = b"",
    headers: Optional[Dict[str, str]] = None,
) -> Tuple[int, Dict[str, str], bytes]:
    conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn_http.request(method, path, body=body, headers=headers or {})
        resp = conn_http.getresponse()
        data = resp.read()
        return resp.status, {k.lower(): v for k, v in resp.getheaders()}, data
    finally:
        conn_http.close()


class TestManifestAndEnglishOnly(unittest.TestCase):
    def test_manifest_structure_and_schema(self):
        manifest = json.loads((WEBHOOK_DIR / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["id"], "webhook")
        self.assertEqual(manifest["name"], "Universal Webhook Gateway")
        self.assertEqual(manifest["version"], "1.0.0")
        self.assertEqual(manifest["category"], "automation")
        self.assertEqual(manifest["icon"], "webhook")
        self.assertEqual(manifest["group"], "webhook")
        self.assertEqual(manifest["groupName"], "Webhook")
        self.assertEqual(manifest["language"], "python")
        self.assertEqual(manifest["command"], ["python3", "main.py"])
        self.assertEqual(manifest["capabilities"], ["inbox", "outbox", "mcp"])
        self.assertEqual(manifest["setup"]["authType"], "credentials")
        self.assertTrue(manifest["setup"]["recommended"])
        self.assertEqual(len(manifest["setup"]["steps"]), 3)

        props = manifest["configSchema"]["properties"]
        primary = ("listenEnabled", "listenPort", "inboundSecret", "outboundUrl", "outboundPreset")
        advanced = (
            "listenHost",
            "listenPath",
            "payloadPreset",
            "outboundSecret",
            "outboundHeadersJson",
            "allowPrivateOutbound",
            "maxBodyBytes",
        )
        for k in primary:
            self.assertIn(k, props)
            self.assertFalse(props[k].get("x-advanced", False), f"{k} should be a primary field")
        for k in advanced:
            self.assertIn(k, props)
            self.assertTrue(props[k].get("x-advanced", False), f"{k} should be marked x-advanced")

        self.assertTrue(props["inboundSecret"].get("x-secret"))
        self.assertTrue(props["outboundSecret"].get("x-secret"))
        self.assertEqual(
            props["outboundPreset"]["enum"],
            ["generic_json", "feishu_webhook", "wecom_webhook", "dingtalk_webhook", "slack_webhook", "bark", "ntfy"],
        )
        self.assertEqual(
            props["payloadPreset"]["enum"],
            ["auto", "generic", "sentry", "alertmanager", "grafana", "github", "gitlab"],
        )

    def test_zero_cjk_in_code_and_manifest(self):
        cjk_re = re.compile(r"[\u4e00-\u9fff]")
        for path in (WEBHOOK_DIR / "main.py", Path(__file__)):
            text = path.read_text(encoding="utf-8")
            self.assertIsNone(cjk_re.search(text), f"Unexpected CJK character found in {path}")
        # Base manifest fields (outside explicit i18n / x-i18n overlays) must remain canonical English.
        manifest = json.loads((WEBHOOK_DIR / "manifest.json").read_text(encoding="utf-8"))
        manifest.pop("i18n", None)
        for prop in manifest.get("configSchema", {}).get("properties", {}).values():
            if isinstance(prop, dict):
                prop.pop("x-i18n", None)
        self.assertIsNone(
            cjk_re.search(json.dumps(manifest, ensure_ascii=False)),
            "Unexpected CJK character found in base webhook manifest fields",
        )


class TestCheckConfig(unittest.TestCase):
    def _run_cli(self, cfg: Dict[str, Any]) -> Tuple[int, Dict[str, Any]]:
        env = dict(os.environ)
        env["YCP_CONFIG_JSON"] = json.dumps(cfg)
        proc = subprocess.run(
            [sys.executable, str(WEBHOOK_DIR / "main.py"), "--check-config"],
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        out = json.loads(proc.stdout.strip().splitlines()[-1])
        return proc.returncode, out

    def test_valid_inbound_only_and_outbound_only(self):
        rc1, out1 = self._run_cli({"listenEnabled": True, "listenPort": 19881})
        self.assertEqual(rc1, 0)
        self.assertTrue(out1["ok"])

        rc2, out2 = self._run_cli({
            "listenEnabled": False,
            "outboundUrl": "https://hooks.example.com/services/abc",
            "outboundPreset": "slack_webhook",
        })
        self.assertEqual(rc2, 0)
        self.assertTrue(out2["ok"])

    def test_neither_enabled_fails(self):
        rc, out = self._run_cli({"listenEnabled": False, "outboundUrl": ""})
        self.assertEqual(rc, 1)
        self.assertFalse(out["ok"])
        self.assertIn("listenEnabled", out["error"])

    def test_bad_port_and_bad_path_fail(self):
        for bad_port in (0, -1, 65536, "not-a-port", True):
            rc, out = webhook.validate_config_report({"listenEnabled": True, "listenPort": bad_port})
            self.assertEqual(rc, 1, f"port={bad_port!r} should fail")
            self.assertFalse(out["ok"])

        for bad_path in ("webhook", "no-leading-slash", "/bad?query=1", "/bad path"):
            rc, out = webhook.validate_config_report({"listenEnabled": True, "listenPath": bad_path})
            self.assertEqual(rc, 1, f"path={bad_path!r} should fail")
            self.assertFalse(out["ok"])

    def test_ssrf_outbound_urls_fail_unless_allow_private(self):
        blocked_urls = [
            "http://127.0.0.1:8080/hook",
            "http://localhost:8080/hook",
            "http://[::1]:8080/hook",
            "http://[::ffff:127.0.0.1]:8080/hook",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/hook",
            "http://0.0.0.0/hook",
            "http://10.0.0.5/hook",
            "http://192.168.1.10/hook",
            "http://[fd12::1]/hook",
            "http://[fe80::1]/hook",
            "http://user:pass@hooks.example.com/hook",
            "ftp://hooks.example.com/hook",
        ]
        for url in blocked_urls:
            rc, out = webhook.validate_config_report({
                "listenEnabled": False,
                "outboundUrl": url,
                "allowPrivateOutbound": False,
            })
            self.assertEqual(rc, 1, f"SSRF url should be rejected: {url}")
            self.assertFalse(out["ok"])

        # Private IP allowed when allowPrivateOutbound=True
        rc_ok, out_ok = webhook.validate_config_report({
            "listenEnabled": False,
            "outboundUrl": "http://127.0.0.1:8080/hook",
            "allowPrivateOutbound": True,
        })
        self.assertEqual(rc_ok, 0)
        self.assertTrue(out_ok["ok"])

    def test_outbound_headers_json_validation(self):
        for bad_hdrs in (
            "{not-json",
            '["not", "an", "object"]',
            '{"Bad Header": "v"}',
            '{"X-Bad\\r\\n": "v"}',
            '{"X-Test": "line1\\r\\nInjected: yes"}',
            '{"X-Test": "line1\\nInjected: yes"}',
            '{"X-Test": 123}',
        ):
            rc, out = webhook.validate_config_report({
                "listenEnabled": True,
                "outboundHeadersJson": bad_hdrs,
            })
            self.assertEqual(rc, 1, f"headers should fail: {bad_hdrs!r}")
            self.assertFalse(out["ok"])

        rc_ok, out_ok = webhook.validate_config_report({
            "listenEnabled": True,
            "outboundHeadersJson": '{"X-Team": "sre", "X-Env": "prod"}',
        })
        self.assertEqual(rc_ok, 0)
        self.assertTrue(out_ok["ok"])

    def test_already_bound_port_does_not_fail_check_config(self):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind(("127.0.0.1", 0))
        sock.listen(1)
        busy_port = sock.getsockname()[1]
        try:
            rc, out = self._run_cli({"listenEnabled": True, "listenHost": "127.0.0.1", "listenPort": busy_port})
            self.assertEqual(rc, 0)
            self.assertTrue(out["ok"])
            self.assertIn("already in use", out["detail"])
        finally:
            sock.close()


class TestInboundPayloadPresets(unittest.TestCase):
    def test_sentry_classic_and_integration(self):
        classic = {
            "id": "issue_77",
            "project_name": "Checkout API",
            "level": "fatal",
            "culprit": "payments/charge.py in capture",
            "message": "DatabaseError: connection lost",
            "url": "https://sentry.io/organizations/acme/issues/77/",
            "event": {"event_id": "evt_sentry_001", "title": "DatabaseError: connection lost", "level": "fatal"},
        }
        preset, evs = webhook.parse_inbound_webhook(
            json.dumps(classic).encode("utf-8"),
            {"Content-Type": "application/json"},
            preset="auto",
            now_ms=1_700_000_000_000,
        )
        self.assertEqual(preset, "sentry")
        self.assertEqual(len(evs), 1)
        ev = evs[0]
        self.assertEqual(ev["eventId"], "sentry:evt_sentry_001")
        self.assertEqual(ev["routing"]["priority"], "urgent")
        self.assertTrue(ev["routing"]["addressed"])
        self.assertEqual(ev["meta"]["severity"], "fatal")
        self.assertEqual(ev["sender"]["role"], "system")
        self.assertEqual(ev["url"], "https://sentry.io/organizations/acme/issues/77/")
        self.assertIn("Checkout API", ev["content"]["text"])
        self.assertIn("payments/charge.py", ev["content"]["text"])

        # Integration shape with error level -> high priority
        integration = {
            "action": "created",
            "data": {
                "issue": {
                    "id": "9001",
                    "title": "KeyError: 'user_id'",
                    "culprit": "auth/session.py",
                    "level": "error",
                    "permalink": "https://sentry.io/issues/9001/",
                    "project": {"slug": "auth-svc", "name": "Auth Service"},
                }
            },
        }
        p2, evs2 = webhook.parse_inbound_webhook(
            json.dumps(integration).encode("utf-8"),
            {"Sentry-Hook-Resource": "issue"},
            preset="auto",
            now_ms=1_700_000_000_000,
        )
        self.assertEqual(p2, "sentry")
        self.assertEqual(evs2[0]["routing"]["priority"], "high")
        self.assertEqual(evs2[0]["meta"]["severity"], "error")
        self.assertIn("Auth Service", evs2[0]["content"]["text"])

    def test_alertmanager_multi_alert_and_firing_resolved_thread_correlation(self):
        firing_payload = {
            "version": "4",
            "groupKey": '{}:{alertname="High5xx"}',
            "status": "firing",
            "receiver": "yi-ops",
            "commonLabels": {"env": "prod"},
            "externalURL": "http://alertmanager:9093",
            "alerts": [
                {
                    "status": "firing",
                    "labels": {"alertname": "High5xx", "severity": "critical", "instance": "api-1"},
                    "annotations": {"summary": "5xx rate above 5%"},
                    "startsAt": "2026-12-20T10:00:00Z",
                    "endsAt": "0001-01-01T00:00:00Z",
                    "generatorURL": "http://prom:9090/graph?g0.expr=up",
                    "fingerprint": "fp_aaa111",
                },
                {
                    "status": "firing",
                    "labels": {"alertname": "DiskAlmostFull", "severity": "warning", "instance": "db-2"},
                    "annotations": {"summary": "Disk > 85%"},
                    "startsAt": "2026-12-20T10:01:00Z",
                    "endsAt": "0001-01-01T00:00:00Z",
                    "fingerprint": "fp_bbb222",
                },
            ],
        }
        preset, evs = webhook.parse_inbound_webhook(
            json.dumps(firing_payload).encode("utf-8"),
            {"Content-Type": "application/json"},
            preset="auto",
        )
        self.assertEqual(preset, "alertmanager")
        self.assertEqual(len(evs), 2)
        ev_crit, ev_warn = evs[0], evs[1]
        self.assertEqual(ev_crit["routing"]["priority"], "urgent")
        self.assertEqual(ev_crit["meta"]["severity"], "critical")
        self.assertEqual(ev_warn["routing"]["priority"], "high")
        self.assertEqual(ev_warn["meta"]["severity"], "warning")
        self.assertEqual(ev_crit["thread"]["id"], "alertmanager:fp_aaa111")
        self.assertEqual(ev_warn["thread"]["id"], "alertmanager:fp_bbb222")

        # Deterministic eventId on duplicate delivery
        _, evs_dup = webhook.parse_inbound_webhook(json.dumps(firing_payload).encode("utf-8"), {}, preset="auto")
        self.assertEqual(evs_dup[0]["eventId"], ev_crit["eventId"])
        self.assertEqual(evs_dup[1]["eventId"], ev_warn["eventId"])

        # Resolved alert for fp_aaa111 correlates into the SAME thread.id with a DIFFERENT eventId!
        resolved_payload = {
            "version": "4",
            "status": "resolved",
            "receiver": "yi-ops",
            "alerts": [
                {
                    "status": "resolved",
                    "labels": {"alertname": "High5xx", "severity": "critical", "instance": "api-1"},
                    "annotations": {"summary": "5xx rate recovered"},
                    "startsAt": "2026-12-20T10:00:00Z",
                    "endsAt": "2026-12-20T10:15:00Z",
                    "fingerprint": "fp_aaa111",
                }
            ],
        }
        _, res_evs = webhook.parse_inbound_webhook(json.dumps(resolved_payload).encode("utf-8"), {}, preset="auto")
        self.assertEqual(len(res_evs), 1)
        self.assertEqual(res_evs[0]["thread"]["id"], ev_crit["thread"]["id"])
        self.assertNotEqual(res_evs[0]["eventId"], ev_crit["eventId"])
        self.assertEqual(res_evs[0]["meta"]["severity"], "resolved")
        self.assertEqual(res_evs[0]["routing"]["priority"], "normal")

    def test_grafana_alert(self):
        grafana_payload = {
            "ruleId": 42,
            "ruleName": "High CPU Usage",
            "state": "alerting",
            "message": "CPU above 90% for 5m",
            "ruleUrl": "https://grafana.example.com/d/abc/cpu?tab=alert",
            "evalMatches": [{"metric": "cpu_usage", "value": 94.2}],
        }
        preset, evs = webhook.parse_inbound_webhook(json.dumps(grafana_payload).encode("utf-8"), {}, preset="auto")
        self.assertEqual(preset, "grafana")
        self.assertEqual(len(evs), 1)
        self.assertEqual(evs[0]["routing"]["priority"], "high")
        self.assertEqual(evs[0]["meta"]["severity"], "alerting")
        self.assertEqual(evs[0]["url"], grafana_payload["ruleUrl"])
        self.assertIn("High CPU Usage", evs[0]["content"]["text"])
        self.assertIn("cpu_usage=94.2", evs[0]["content"]["text"])

        # OK state correlates into same thread
        ok_payload = dict(grafana_payload, state="ok", message="Recovered")
        _, ok_evs = webhook.parse_inbound_webhook(json.dumps(ok_payload).encode("utf-8"), {}, preset="auto")
        self.assertEqual(ok_evs[0]["thread"]["id"], evs[0]["thread"]["id"])
        self.assertEqual(ok_evs[0]["meta"]["severity"], "resolved")

    def test_github_webhook(self):
        wf_payload = {
            "action": "completed",
            "repository": {"full_name": "acme/yi-console", "html_url": "https://github.com/acme/yi-console"},
            "sender": {"login": "octocat"},
            "workflow_run": {
                "name": "CI",
                "status": "completed",
                "conclusion": "failure",
                "head_branch": "main",
                "html_url": "https://github.com/acme/yi-console/actions/runs/99",
            },
        }
        preset, evs = webhook.parse_inbound_webhook(
            json.dumps(wf_payload).encode("utf-8"),
            {"X-GitHub-Event": "workflow_run", "X-GitHub-Delivery": "deliv-123"},
            preset="auto",
        )
        self.assertEqual(preset, "github")
        self.assertEqual(evs[0]["eventId"], "github:deliv-123")
        self.assertEqual(evs[0]["routing"]["priority"], "high")
        self.assertEqual(evs[0]["meta"]["severity"], "error")
        self.assertEqual(evs[0]["sender"]["role"], "bot")
        self.assertIn("CI", evs[0]["content"]["text"])
        self.assertEqual(evs[0]["url"], "https://github.com/acme/yi-console/actions/runs/99")

        # Pull request event
        pr_payload = {
            "action": "opened",
            "repository": {"full_name": "acme/yi-console"},
            "sender": {"login": "alice"},
            "pull_request": {
                "number": 12,
                "title": "Add webhook gateway",
                "body": "Implements universal webhook connector",
                "html_url": "https://github.com/acme/yi-console/pull/12",
            },
        }
        _, pr_evs = webhook.parse_inbound_webhook(
            json.dumps(pr_payload).encode("utf-8"),
            {"X-GitHub-Event": "pull_request", "X-GitHub-Delivery": "deliv-124"},
            preset="auto",
        )
        self.assertEqual(pr_evs[0]["thread"]["id"], "github:acme-yi-console:pr:12")
        self.assertIn("PR #12", pr_evs[0]["content"]["text"])

    def test_gitlab_webhook(self):
        gl_payload = {
            "object_kind": "pipeline",
            "project": {"path_with_namespace": "infra/deploy", "web_url": "https://gitlab.example.com/infra/deploy"},
            "user": {"username": "devops"},
            "object_attributes": {
                "id": 505,
                "status": "failed",
                "ref": "release/v2",
                "url": "https://gitlab.example.com/infra/deploy/-/pipelines/505",
            },
        }
        preset, evs = webhook.parse_inbound_webhook(
            json.dumps(gl_payload).encode("utf-8"),
            {"X-Gitlab-Event": "Pipeline Hook", "X-Gitlab-Event-UUID": "gl-uuid-55"},
            preset="auto",
        )
        self.assertEqual(preset, "gitlab")
        self.assertEqual(evs[0]["eventId"], "gitlab:gl-uuid-55")
        self.assertEqual(evs[0]["routing"]["priority"], "high")
        self.assertEqual(evs[0]["meta"]["severity"], "error")
        self.assertIn("Pipeline #505", evs[0]["content"]["text"])

    def test_generic_json_and_plain_text(self):
        generic_payload = {
            "eventId": "ev_custom_1",
            "threadId": "deploy-prod",
            "title": "Release Ready",
            "message": "Build #412 passed all checks",
            "sender": "release-bot",
            "severity": "warning",
            "priority": "high",
            "url": "https://ci.example.com/builds/412",
            "meta": {"env": "prod", "build": 412},
        }
        preset, evs = webhook.parse_inbound_webhook(
            json.dumps(generic_payload).encode("utf-8"),
            {"Content-Type": "application/json"},
            preset="auto",
        )
        self.assertEqual(preset, "generic")
        ev = evs[0]
        self.assertEqual(ev["eventId"], "ev_custom_1")
        self.assertEqual(ev["thread"]["id"], "deploy-prod")
        self.assertEqual(ev["sender"]["name"], "release-bot")
        self.assertEqual(ev["sender"]["role"], "bot")
        self.assertTrue(ev["routing"]["addressed"])
        self.assertEqual(ev["routing"]["priority"], "high")
        self.assertEqual(ev["meta"]["severity"], "warning")
        self.assertEqual(ev["meta"]["build"], 412)
        self.assertEqual(ev["url"], "https://ci.example.com/builds/412")
        self.assertIn("Release Ready", ev["content"]["text"])
        self.assertIn("Build #412", ev["content"]["text"])

        # Plain text payload with deterministic timestamp-bucket eventId
        p_txt, evs_txt1 = webhook.parse_inbound_webhook(
            b"Backup completed successfully on node-3",
            {"Content-Type": "text/plain"},
            preset="auto",
            now_ms=1_700_000_010_000,
        )
        _, evs_txt2 = webhook.parse_inbound_webhook(
            b"Backup completed successfully on node-3",
            {"Content-Type": "text/plain"},
            preset="auto",
            now_ms=1_700_000_020_000,  # same 60s bucket
        )
        self.assertEqual(p_txt, "generic")
        self.assertEqual(evs_txt1[0]["content"]["text"], "Backup completed successfully on node-3")
        self.assertEqual(evs_txt1[0]["eventId"], evs_txt2[0]["eventId"])
        self.assertEqual(evs_txt1[0]["routing"]["priority"], "normal")
        self.assertEqual(evs_txt1[0]["meta"]["severity"], "info")

    def test_max_body_bytes_clamping_and_malformed_payload_guards(self):
        self.assertEqual(webhook.load_config({"maxBodyBytes": 100}).max_body_bytes, 4096)
        self.assertEqual(webhook.load_config({"maxBodyBytes": 99_999_999}).max_body_bytes, 4194304)
        self.assertEqual(webhook.load_config({}).max_body_bytes, 1048576)

        # Forced preset with non-JSON body raises ValueError cleanly
        with self.assertRaises(ValueError):
            webhook.parse_inbound_webhook(b"plain text", {}, preset="sentry")

        # Malformed nested structures must never raise AttributeError
        for preset, raw in (
            ("alertmanager", json.dumps({"alerts": ["bad", None, {"labels": "bad", "annotations": 123}]}).encode()),
            ("sentry", json.dumps({"project": 123, "data": "bad", "event": ["bad"]}).encode()),
            ("grafana", json.dumps({"ruleName": "R", "evalMatches": ["bad", None], "tags": "bad"}).encode()),
            ("github", json.dumps({"repository": "bad", "sender": 99, "commits": ["bad"]}).encode()),
            ("gitlab", json.dumps({"project": "bad", "object_attributes": "bad", "user": []}).encode()),
        ):
            used, evs = webhook.parse_inbound_webhook(raw, {}, preset=preset)
            self.assertEqual(used, preset)
            self.assertGreaterEqual(len(evs), 1)
            self.assertIn(evs[0]["routing"]["priority"], ("low", "normal", "high", "urgent"))
            self.assertTrue(evs[0]["meta"].get("severity"))


class TestInboundHttpServerAuthAndLimits(unittest.TestCase):
    def test_auth_methods_origin_and_size_limit(self):
        async def _run():
            received: List[Dict[str, Any]] = []

            async def fake_push(events: List[Dict[str, Any]]) -> Dict[str, Any]:
                received.extend(events)
                return {"results": [{"status": "accepted"} for _ in events]}

            secret = "super-inbound-secret-xyz"
            srv = webhook.InboundWebhookServer(
                host="127.0.0.1",
                port=0,
                path="/webhook",
                secret=secret,
                payload_preset="auto",
                max_body_bytes=4096,
                push_events_fn=fake_push,
                stats=webhook.GatewayStats(),
            )
            port = srv.start(asyncio.get_running_loop())
            try:
                body = json.dumps({"title": "Ping", "text": "hello"}).encode("utf-8")
                sig_hex = hmac.new(secret.encode("utf-8"), body, hashlib.sha256).hexdigest()

                # 1. Missing auth -> 401
                code, _, _ = await asyncio.to_thread(_http_request, port, "POST", "/webhook", body, {"Content-Type": "application/json"})
                self.assertEqual(code, 401)

                # 2. Wrong Bearer -> 401
                code, _, _ = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", body, {"Authorization": "Bearer wrong-secret"}
                )
                self.assertEqual(code, 401)

                # 3. Wrong HMAC -> 401
                code, _, _ = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", body, {"X-Webhook-Signature": "sha256=" + ("0" * 64)}
                )
                self.assertEqual(code, 401)

                # 4. Valid Bearer -> 200
                code, _, resp = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", body, {"Authorization": f"Bearer {secret}"}
                )
                self.assertEqual(code, 200)
                self.assertTrue(json.loads(resp)["ok"])

                # 5. Valid X-Webhook-Token -> 200
                code, _, _ = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", body, {"X-Webhook-Token": secret}
                )
                self.assertEqual(code, 200)

                # 6. Valid X-Webhook-Signature (sha256=<hex>) -> 200
                code, _, _ = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", body, {"X-Webhook-Signature": f"sha256={sig_hex}"}
                )
                self.assertEqual(code, 200)

                # 7. Valid X-Hub-Signature-256 (sha256=<hex>) -> 200
                code, _, _ = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", body, {"X-Hub-Signature-256": f"sha256={sig_hex}"}
                )
                self.assertEqual(code, 200)

                # 8. Valid X-Signature-256 (raw <hex>) -> 200
                code, _, _ = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", body, {"X-Signature-256": sig_hex}
                )
                self.assertEqual(code, 200)

                self.assertEqual(len(received), 5)

                # 9. Browser Origin rejected with 403 even with valid auth
                code, _, _ = await asyncio.to_thread(
                    _http_request,
                    port,
                    "POST",
                    "/webhook",
                    body,
                    {"Authorization": f"Bearer {secret}", "Origin": "https://attacker.example"},
                )
                self.assertEqual(code, 403)

                # 10. CORS preflight OPTIONS rejected with 403
                code, _, _ = await asyncio.to_thread(_http_request, port, "OPTIONS", "/webhook")
                self.assertEqual(code, 403)

                # 11. Oversized body (> 4096 bytes) rejected with 413
                big_body = b"x" * 5000
                code, _, _ = await asyncio.to_thread(
                    _http_request, port, "POST", "/webhook", big_body, {"Authorization": f"Bearer {secret}"}
                )
                self.assertEqual(code, 413)

                # 12. Oversized chunked body also rejected with 413
                def _send_oversized_chunked() -> int:
                    s = socket.create_connection(("127.0.0.1", port), timeout=5)
                    try:
                        chunk = b"a" * 5000
                        raw_req = (
                            f"POST /webhook HTTP/1.1\r\n"
                            f"Host: 127.0.0.1:{port}\r\n"
                            f"Authorization: Bearer {secret}\r\n"
                            f"Transfer-Encoding: chunked\r\n\r\n"
                            f"{len(chunk):x}\r\n"
                        ).encode("ascii") + chunk + b"\r\n0\r\n\r\n"
                        s.sendall(raw_req)
                        line = s.recv(1024).decode("latin1", errors="replace").splitlines()[0]
                        return int(line.split()[1])
                    finally:
                        s.close()

                chunked_code = await asyncio.to_thread(_send_oversized_chunked)
                self.assertEqual(chunked_code, 413)

                # 13. Health check and wrong path / method
                code, _, _ = await asyncio.to_thread(_http_request, port, "GET", "/healthz")
                self.assertEqual(code, 200)
                code, _, _ = await asyncio.to_thread(_http_request, port, "GET", "/webhook")
                self.assertEqual(code, 405)
                code, _, _ = await asyncio.to_thread(_http_request, port, "POST", "/other", body)
                self.assertEqual(code, 404)
            finally:
                await asyncio.to_thread(srv.stop)

        asyncio.run(_run())


class TestOutboundPresetsErrorsAndSsrf(unittest.TestCase):
    def setUp(self) -> None:
        self.mock = _MockOutboundServer()
        self.port = self.mock.start()
        self.base_url = f"http://127.0.0.1:{self.port}/hook"

    def tearDown(self) -> None:
        self.mock.stop()

    def test_all_seven_outbound_presets(self):
        async def _run():
            # 1. generic_json
            cfg = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="generic_json",
                outbound_secret="gen-secret-1",
                outbound_headers={"X-Custom": "abc"},
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(
                cfg=cfg,
                text="Hello generic",
                action="reply",
                bot={"id": "bot1", "name": "OpsBot"},
                target={"threadId": "t1"},
                meta={"k": "v"},
                outbox_id="ob_1",
                idempotency_key="idem_1",
            )
            rec = self.mock.requests[-1]
            self.assertEqual(rec["headers"]["authorization"], "Bearer gen-secret-1")
            self.assertEqual(rec["headers"]["x-custom"], "abc")
            body = json.loads(rec["body"].decode("utf-8"))
            self.assertEqual(body["action"], "reply")
            self.assertEqual(body["text"], "Hello generic")
            self.assertEqual(body["outboxId"], "ob_1")
            self.assertEqual(body["idempotencyKey"], "idem_1")
            self.assertEqual(body["bot"]["name"], "OpsBot")

            # 2. feishu_webhook with HMAC-SHA256 signing
            ts_fixed = 1700000123.0
            feishu_secret = "feishu-sign-key"
            cfg_feishu = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="feishu_webhook",
                outbound_secret=feishu_secret,
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(cfg=cfg_feishu, text="Feishu alert", now_ts=ts_fixed)
            f_body = json.loads(self.mock.requests[-1]["body"].decode("utf-8"))
            self.assertEqual(f_body["msg_type"], "text")
            self.assertEqual(f_body["content"]["text"], "Feishu alert")
            self.assertEqual(f_body["timestamp"], "1700000123")
            expected_feishu_sign = base64.b64encode(
                hmac.new(f"1700000123\n{feishu_secret}".encode("utf-8"), b"", digestmod=hashlib.sha256).digest()
            ).decode("ascii")
            self.assertEqual(f_body["sign"], expected_feishu_sign)

            # 3. wecom_webhook
            cfg_wecom = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="wecom_webhook",
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(cfg=cfg_wecom, text="**WeCom** markdown")
            wc_body = json.loads(self.mock.requests[-1]["body"].decode("utf-8"))
            self.assertEqual(wc_body, {"msgtype": "markdown", "markdown": {"content": "**WeCom** markdown"}})

            # 4. dingtalk_webhook with HMAC-SHA256 query signature preserving existing access_token
            dt_secret = "SEC_dingtalk_test"
            cfg_dt = webhook.WebhookConfig(
                outbound_url=f"{self.base_url}?access_token=tok123",
                outbound_preset="dingtalk_webhook",
                outbound_secret=dt_secret,
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(cfg=cfg_dt, title="Deploy Notice", text="v1.2 shipped", now_ts=ts_fixed)
            dt_rec = self.mock.requests[-1]
            qs = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(dt_rec["path"]).query))
            self.assertEqual(qs["access_token"], "tok123")
            self.assertEqual(qs["timestamp"], "1700000123000")
            expected_dt_sign = base64.b64encode(
                hmac.new(dt_secret.encode("utf-8"), f"1700000123000\n{dt_secret}".encode("utf-8"), digestmod=hashlib.sha256).digest()
            ).decode("ascii")
            self.assertEqual(qs["sign"], expected_dt_sign)
            dt_body = json.loads(dt_rec["body"].decode("utf-8"))
            self.assertEqual(dt_body, {"msgtype": "markdown", "markdown": {"title": "Deploy Notice", "text": "v1.2 shipped"}})

            # 5. slack_webhook
            cfg_slack = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="slack_webhook",
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(cfg=cfg_slack, text="Slack hello")
            self.assertEqual(json.loads(self.mock.requests[-1]["body"].decode("utf-8")), {"text": "Slack hello"})

            # 6. bark (on /push endpoint includes device_key + Bearer)
            cfg_bark = webhook.WebhookConfig(
                outbound_url=f"http://127.0.0.1:{self.port}/push",
                outbound_preset="bark",
                outbound_secret="bark-device-key",
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(cfg=cfg_bark, title="Bark Title", text="Bark body")
            bark_rec = self.mock.requests[-1]
            self.assertEqual(bark_rec["headers"]["authorization"], "Bearer bark-device-key")
            self.assertEqual(
                json.loads(bark_rec["body"].decode("utf-8")),
                {"title": "Bark Title", "body": "Bark body", "device_key": "bark-device-key"},
            )

            # 7. ntfy (plain text + Title + Priority + Bearer + Unicode title safety)
            cfg_ntfy = webhook.WebhookConfig(
                outbound_url=f"http://127.0.0.1:{self.port}/alerts",
                outbound_preset="ntfy",
                outbound_secret="ntfy-token-9",
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(cfg=cfg_ntfy, title="Server Alert \u26a0", text="Disk full", priority="urgent")
            ntfy_rec = self.mock.requests[-1]
            self.assertEqual(ntfy_rec["body"], b"Disk full")
            self.assertEqual(ntfy_rec["headers"]["authorization"], "Bearer ntfy-token-9")
            self.assertEqual(ntfy_rec["headers"]["priority"], "urgent")
            self.assertIn("title", ntfy_rec["headers"])

        asyncio.run(_run())

    def test_outbox_error_dispositions_and_redirect_rejection(self):
        async def _run():
            # Missing outboundUrl -> permanent
            with self.assertRaises(OutboxError) as ctx_missing:
                await webhook.deliver_outbound(cfg=webhook.WebhookConfig(outbound_url=""), text="hi")
            self.assertEqual(ctx_missing.exception.disposition, "permanent")

            cfg = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="generic_json",
                outbound_secret="top-secret-token",
                allow_private_outbound=True,
            )

            # HTTP 429 -> retryable with parsed retry_after_sec
            self.mock.next_status = 429
            self.mock.next_headers = {"Retry-After": "37"}
            self.mock.next_body = b"rate limited"
            with self.assertRaises(OutboxError) as ctx_429:
                await webhook.deliver_outbound(cfg=cfg, text="hi")
            self.assertEqual(ctx_429.exception.disposition, "retryable")
            self.assertEqual(ctx_429.exception.retry_after_sec, 37)

            # HTTP 500 -> retryable
            self.mock.next_status = 500
            self.mock.next_headers = {}
            self.mock.next_body = b"internal error"
            with self.assertRaises(OutboxError) as ctx_500:
                await webhook.deliver_outbound(cfg=cfg, text="hi")
            self.assertEqual(ctx_500.exception.disposition, "retryable")

            # HTTP 400 -> permanent (and configured secret is scrubbed from error text)
            self.mock.next_status = 400
            self.mock.next_body = b"invalid token top-secret-token at https://api.example.com/hook?key=secret999"
            with self.assertRaises(OutboxError) as ctx_400:
                await webhook.deliver_outbound(cfg=cfg, text="hi")
            self.assertEqual(ctx_400.exception.disposition, "permanent")
            self.assertNotIn("top-secret-token", str(ctx_400.exception))
            self.assertNotIn("secret999", str(ctx_400.exception))

            # HTTP 302 redirect -> rejected as permanent and redirect target is NEVER hit!
            cfg_redir = webhook.WebhookConfig(
                outbound_url=f"http://127.0.0.1:{self.port}/redirect",
                outbound_preset="generic_json",
                outbound_secret="top-secret-token",
                allow_private_outbound=True,
            )
            with self.assertRaises(OutboxError) as ctx_302:
                await webhook.deliver_outbound(cfg=cfg_redir, text="hi")
            self.assertEqual(ctx_302.exception.disposition, "permanent")
            self.assertEqual(self.mock.redirect_target_hits, [])

        asyncio.run(_run())

    def test_deep_ssrf_blocks_private_and_dns_rebinding_and_preserves_sni(self):
        async def _run():
            # Literal blocked addresses when allowPrivateOutbound=False
            blocked = [
                f"http://127.0.0.1:{self.port}/hook",
                f"http://[::ffff:127.0.0.1]:{self.port}/hook",
                "http://169.254.169.254/latest/meta-data/",
                "http://100.64.0.1/internal",
                "http://0.0.0.0/internal",
                "http://[::1]:8080/internal",
                "http://[fd00::1]/internal",
                "http://[fe80::1]/internal",
                "http://10.1.2.3/internal",
                "http://172.16.0.1/internal",
                "http://192.168.0.1/internal",
            ]
            for url in blocked:
                cfg = webhook.WebhookConfig(outbound_url=url, allow_private_outbound=False)
                with self.assertRaises(OutboxError, msg=f"SSRF must block {url}") as ctx:
                    await webhook.deliver_outbound(cfg=cfg, text="probe")
                self.assertEqual(ctx.exception.disposition, "permanent")
            self.assertEqual(self.mock.requests, [])

            # Simulated DNS rebinding / hostname resolving to 127.0.0.1 or 169.254.169.254 at connect time
            fake_infos = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("127.0.0.1", self.port))]
            cfg_rebind = webhook.WebhookConfig(
                outbound_url=f"http://rebind.attacker.example:{self.port}/hook",
                allow_private_outbound=False,
            )
            with patch.object(socket, "getaddrinfo", return_value=fake_infos):
                with self.assertRaises(OutboxError) as ctx_rb:
                    await webhook.deliver_outbound(cfg=cfg_rebind, text="probe")
            self.assertEqual(ctx_rb.exception.disposition, "permanent")
            self.assertEqual(self.mock.requests, [])

            # Verify _SafeHTTPSConnection preserves original hostname as TLS SNI server_hostname
            fake_sock = MagicMock()
            fake_wrapped = MagicMock()
            fake_ctx = MagicMock()
            fake_ctx.wrap_socket.return_value = fake_wrapped
            with patch.object(webhook, "_connect_verified_socket", return_value=(fake_sock, "93.184.216.34")):
                https_conn = webhook._SafeHTTPSConnection(
                    "hooks.example.com",
                    443,
                    context=fake_ctx,
                    allow_private=False,
                )
                https_conn.connect()
                fake_ctx.wrap_socket.assert_called_once_with(fake_sock, server_hostname="hooks.example.com")
                self.assertEqual(https_conn.connected_ip, "93.184.216.34")

        asyncio.run(_run())


class TestEndToEndLiveConnector(unittest.TestCase):
    def test_full_inbound_ycp_outbox_and_mcp_e2e(self):
        async def _run():
            outbound_srv = _MockOutboundServer()
            out_port = outbound_srv.start()
            gw = _MockYcpWsGateway()
            gw_port = await gw.start()

            # Reserve an ephemeral port for the connector's inbound server? Even better: find a free port cleanly
            # and verify the live connector binds and serves on it.
            probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            probe.bind(("127.0.0.1", 0))
            in_port = int(probe.getsockname()[1])
            probe.close()

            orig_cfg = dict(webhook.conn.config)
            orig_transport = webhook.conn.transport
            orig_gw = webhook.conn.gateway_url
            orig_tok = webhook.conn.token
            inbound_secret = "e2e-hmac-secret-999"
            outbound_secret = "e2e-outbound-secret-888"

            webhook._stop_inbound_server()
            webhook.conn._stop = asyncio.Event()
            webhook.conn._local_mcp = None
            webhook.conn.transport = "ws"
            webhook.conn.gateway_url = f"ws://127.0.0.1:{gw_port}/ycp/v1"
            webhook.conn.token = "ycp_v1_e2e.token123456"
            webhook.conn.config = {
                "listenEnabled": True,
                "listenHost": "127.0.0.1",
                "listenPort": in_port,
                "listenPath": "/webhook",
                "inboundSecret": inbound_secret,
                "payloadPreset": "auto",
                "outboundUrl": f"http://127.0.0.1:{out_port}/receive",
                "outboundPreset": "generic_json",
                "outboundSecret": outbound_secret,
                "outboundHeadersJson": '{"X-Source": "yi-e2e"}',
                "allowPrivateOutbound": True,
                "maxBodyBytes": 65536,
            }

            run_task = asyncio.create_task(webhook.conn.run())
            try:
                await asyncio.wait_for(gw.ready_ev.wait(), timeout=5.0)
                self.assertIsNotNone(gw.initialized_params)
                assert gw.initialized_params is not None
                self.assertEqual(gw.initialized_params["capabilities"], ["inbox", "outbox", "mcp"])
                mcp_servers = gw.initialized_params["mcpServers"]
                self.assertEqual(len(mcp_servers), 1)
                mcp_ref = mcp_servers[0]
                self.assertEqual(mcp_ref["name"], "webhook")

                # 1. Inbound HTTP POST (Alertmanager payload with HMAC-SHA256 signature) -> inbox/push
                am_body = json.dumps({
                    "version": "4",
                    "status": "firing",
                    "receiver": "ops",
                    "alerts": [
                        {
                            "status": "firing",
                            "labels": {"alertname": "ApiDown", "severity": "critical"},
                            "annotations": {"summary": "Health check failed"},
                            "startsAt": "2026-12-22T00:00:00Z",
                            "fingerprint": "fp_e2e_1",
                        }
                    ],
                }).encode("utf-8")
                sig = hmac.new(inbound_secret.encode("utf-8"), am_body, hashlib.sha256).hexdigest()
                status, _, raw_resp = await asyncio.to_thread(
                    _http_request,
                    in_port,
                    "POST",
                    "/webhook",
                    am_body,
                    {"Content-Type": "application/json", "X-Webhook-Signature": f"sha256={sig}"},
                )
                self.assertEqual(status, 200)
                resp_json = json.loads(raw_resp.decode("utf-8"))
                self.assertTrue(resp_json["ok"])
                self.assertEqual(resp_json["preset"], "alertmanager")
                self.assertEqual(resp_json["accepted"], 1)

                await asyncio.wait_for(gw.push_ev.wait(), timeout=3.0)
                self.assertEqual(len(gw.pushed_events), 1)
                pushed = gw.pushed_events[0]
                self.assertEqual(pushed["routing"]["priority"], "urgent")
                self.assertEqual(pushed["meta"]["severity"], "critical")
                self.assertEqual(pushed["thread"]["id"], "alertmanager:fp_e2e_1")

                # 2. YCP outbox delivery -> outbound HTTP receiver -> outbox/ack
                await gw.send_json({
                    "jsonrpc": "2.0",
                    "method": "notifications/outbox/deliver",
                    "params": {
                        "outboxId": "ob_e2e_1",
                        "idempotencyKey": "idem_e2e_1",
                        "leaseToken": "lease_e2e_1",
                        "leaseExpiresAt": int(time.time() * 1000) + 30000,
                        "attempt": 1,
                        "bot": {"id": "bot_ops", "name": "Ops Bot"},
                        "action": "notify",
                        "target": {"threadId": "alertmanager:fp_e2e_1"},
                        "payload": {"text": "Investigating ApiDown alert", "format": "markdown", "meta": {"sev": "critical"}},
                        "createdAt": int(time.time() * 1000),
                    },
                })
                await asyncio.wait_for(gw.ack_ev.wait(), timeout=3.0)
                self.assertEqual(len(gw.outbox_acks), 1)
                self.assertEqual(gw.outbox_acks[0]["outboxId"], "ob_e2e_1")
                self.assertEqual(gw.outbox_acks[0]["externalMessageId"], "req-mock-1")
                self.assertEqual(len(outbound_srv.requests), 1)
                out_req = outbound_srv.requests[0]
                self.assertEqual(out_req["headers"]["authorization"], f"Bearer {outbound_secret}")
                self.assertEqual(out_req["headers"]["x-source"], "yi-e2e")
                self.assertEqual(json.loads(out_req["body"].decode("utf-8"))["text"], "Investigating ApiDown alert")

                # 3. Embedded MCP server calls: tools/list, webhook_status, webhook_send
                mcp_url = mcp_ref["url"]
                mcp_auth = mcp_ref["headers"]["Authorization"]

                def _mcp_call(req_body: Dict[str, Any]) -> Dict[str, Any]:
                    req = urllib.request.Request(
                        mcp_url,
                        data=json.dumps(req_body).encode("utf-8"),
                        headers={"Content-Type": "application/json", "Authorization": mcp_auth},
                        method="POST",
                    )
                    with urllib.request.urlopen(req, timeout=5) as resp:
                        return json.loads(resp.read().decode("utf-8"))

                tools_list = await asyncio.to_thread(_mcp_call, {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
                tool_names = sorted(t["name"] for t in tools_list["result"]["tools"])
                self.assertEqual(tool_names, ["webhook_send", "webhook_status"])

                status_res = await asyncio.to_thread(
                    _mcp_call,
                    {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "webhook_status", "arguments": {}}},
                )
                self.assertFalse(status_res["result"]["isError"])
                status_text = status_res["result"]["content"][0]["text"]
                self.assertNotIn(inbound_secret, status_text)
                self.assertNotIn(outbound_secret, status_text)
                status_obj = json.loads(status_text)
                self.assertTrue(status_obj["listener"]["running"])
                self.assertEqual(status_obj["listener"]["port"], in_port)
                self.assertTrue(status_obj["listener"]["authConfigured"])
                self.assertTrue(status_obj["outbound"]["configured"])
                self.assertTrue(status_obj["outbound"]["secretConfigured"])
                self.assertGreaterEqual(status_obj["counters"]["inboundAccepted"], 1)
                self.assertGreaterEqual(status_obj["counters"]["outboundSent"], 1)

                # webhook_send using configured outboundUrl
                send_res = await asyncio.to_thread(
                    _mcp_call,
                    {
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": {"name": "webhook_send", "arguments": {"text": "Sent via MCP tool"}},
                    },
                )
                self.assertFalse(send_res["result"]["isError"])
                self.assertEqual(len(outbound_srv.requests), 2)
                self.assertEqual(json.loads(outbound_srv.requests[-1]["body"].decode("utf-8"))["text"], "Sent via MCP tool")

                # webhook_send overriding URL must NOT leak configured outboundSecret or custom headers
                override_res = await asyncio.to_thread(
                    _mcp_call,
                    {
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "tools/call",
                        "params": {
                            "name": "webhook_send",
                            "arguments": {
                                "url": f"http://127.0.0.1:{out_port}/other-target",
                                "jsonPayload": {"custom": True},
                            },
                        },
                    },
                )
                self.assertFalse(override_res["result"]["isError"])
                override_req = outbound_srv.requests[-1]
                self.assertNotIn("authorization", override_req["headers"])
                self.assertNotIn("x-source", override_req["headers"])
                self.assertEqual(json.loads(override_req["body"].decode("utf-8")), {"custom": True})

                # webhook_send rejects 302 redirects even when allowPrivateOutbound=True
                redir_res = await asyncio.to_thread(
                    _mcp_call,
                    {
                        "jsonrpc": "2.0",
                        "id": 5,
                        "method": "tools/call",
                        "params": {
                            "name": "webhook_send",
                            "arguments": {
                                "url": f"http://127.0.0.1:{out_port}/redirect",
                                "text": "must not follow redirect",
                            },
                        },
                    },
                )
                self.assertTrue(redir_res["result"]["isError"])
                self.assertEqual(outbound_srv.redirect_target_hits, [])

                # webhook_send strictly enforces SSRF when allowPrivateOutbound=False
                webhook.conn.config["allowPrivateOutbound"] = False
                ssrf_res = await asyncio.to_thread(
                    _mcp_call,
                    {
                        "jsonrpc": "2.0",
                        "id": 6,
                        "method": "tools/call",
                        "params": {
                            "name": "webhook_send",
                            "arguments": {
                                "url": f"http://127.0.0.1:{out_port}/should-block",
                                "text": "blocked by ssrf",
                            },
                        },
                    },
                )
                self.assertTrue(ssrf_res["result"]["isError"])
                self.assertIn("SSRF", ssrf_res["result"]["content"][0]["text"])
            finally:
                webhook.conn.stop()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await asyncio.wait_for(run_task, timeout=5.0)
                await asyncio.to_thread(webhook._stop_inbound_server)
                await gw.close()
                outbound_srv.stop()
                webhook.conn.config = orig_cfg
                webhook.conn.transport = orig_transport
                webhook.conn.gateway_url = orig_gw
                webhook.conn.token = orig_tok

        asyncio.run(_run())


class TestReviewFixesAndSecurityEdgeCases(unittest.TestCase):
    def setUp(self) -> None:
        self.mock = _MockOutboundServer()
        self.port = self.mock.start()
        self.base_url = f"http://127.0.0.1:{self.port}/hook"

    def tearDown(self) -> None:
        self.mock.stop()

    @staticmethod
    def _raw_http_status(port: int, raw_request: bytes) -> Tuple[int, bytes]:
        s = socket.create_connection(("127.0.0.1", port), timeout=5)
        try:
            s.sendall(raw_request)
            chunks: List[bytes] = []
            while True:
                buf = s.recv(4096)
                if not buf:
                    break
                chunks.append(buf)
                joined = b"".join(chunks)
                if b"\r\n\r\n" in joined:
                    hdr_raw, body_part = joined.split(b"\r\n\r\n", 1)
                    cl = 0
                    for line in hdr_raw.decode("latin1", errors="replace").split("\r\n")[1:]:
                        if line.lower().startswith("content-length:"):
                            cl = int(line.split(":", 1)[1].strip())
                    if len(body_part) >= cl:
                        break
            full = b"".join(chunks)
            head, _, body = full.partition(b"\r\n\r\n")
            status_line = head.decode("latin1", errors="replace").splitlines()[0]
            return int(status_line.split()[1]), body
        finally:
            s.close()

    def test_http_framing_chunked_valid_trailers_smuggling_and_length_required(self):
        async def _run():
            received: List[Dict[str, Any]] = []

            async def fake_push(events: List[Dict[str, Any]]) -> Dict[str, Any]:
                received.extend(events)
                return {"results": [{"status": "accepted"} for _ in events]}

            srv = webhook.InboundWebhookServer(
                host="127.0.0.1",
                port=0,
                path="/webhook",
                secret="",
                payload_preset="auto",
                max_body_bytes=4096,
                push_events_fn=fake_push,
                stats=webhook.GatewayStats(),
            )
            in_port = srv.start(asyncio.get_running_loop())
            try:
                # 1. Valid multi-chunk POST with a valid trailer -> 200
                p1 = b'{"title":"Chunked",'
                p2 = b'"text":"works fine"}'
                valid_chunked = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Transfer-Encoding: chunked\r\n"
                    f"Connection: close\r\n\r\n"
                    f"{len(p1):x}\r\n"
                ).encode("ascii") + p1 + b"\r\n" + f"{len(p2):x}\r\n".encode("ascii") + p2 + b"\r\n0\r\nX-Trailer: ok\r\n\r\n"
                code, body = await asyncio.to_thread(self._raw_http_status, in_port, valid_chunked)
                self.assertEqual(code, 200)
                self.assertTrue(json.loads(body.decode("utf-8"))["ok"])
                self.assertEqual(len(received), 1)
                self.assertIn("works fine", received[0]["content"]["text"])

                # 2. Excessive chunked trailer lines (> 32) -> 413
                many_trailers = b"".join(f"X-T-{i}: val\r\n".encode("ascii") for i in range(40))
                req_many_trailers = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Transfer-Encoding: chunked\r\n"
                    f"Connection: close\r\n\r\n"
                    f"2\r\n{{}}\r\n0\r\n"
                ).encode("ascii") + many_trailers + b"\r\n"
                code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_many_trailers)
                self.assertEqual(code, 413)

                # 3. Oversized chunked trailer line (> MAX_CHUNK_LINE_BYTES) -> 413
                long_trailer = b"X-Long: " + (b"A" * 400) + b"\r\n\r\n"
                req_long_trailer = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Transfer-Encoding: chunked\r\n"
                    f"Connection: close\r\n\r\n"
                    f"2\r\n{{}}\r\n0\r\n"
                ).encode("ascii") + long_trailer
                code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_long_trailer)
                self.assertEqual(code, 413)

                # 4. Non-strict chunk size tokens (+2, 0x2, 1_0) -> 400
                for bad_tok in (b"+2", b"0x2", b"1_0", b"-1"):
                    req_bad_tok = (
                        f"POST /webhook HTTP/1.1\r\n"
                        f"Host: 127.0.0.1:{in_port}\r\n"
                        f"Transfer-Encoding: chunked\r\n"
                        f"Connection: close\r\n\r\n"
                    ).encode("ascii") + bad_tok + b"\r\n{}\r\n0\r\n\r\n"
                    code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_bad_tok)
                    self.assertEqual(code, 400, f"bad chunk token {bad_tok!r} should return 400")

                # 5. Unsupported Transfer-Encoding -> 501, duplicate chunked -> 400
                req_gzip = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Transfer-Encoding: gzip, chunked\r\n"
                    f"Connection: close\r\n\r\n0\r\n\r\n"
                ).encode("ascii")
                code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_gzip)
                self.assertEqual(code, 501)

                req_dup_te = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Transfer-Encoding: chunked, chunked\r\n"
                    f"Connection: close\r\n\r\n0\r\n\r\n"
                ).encode("ascii")
                code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_dup_te)
                self.assertEqual(code, 400)

                # 6. Simultaneous Transfer-Encoding + Content-Length smuggling -> 400
                req_smuggle = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Transfer-Encoding: chunked\r\n"
                    f"Content-Length: 5\r\n"
                    f"Connection: close\r\n\r\n0\r\n\r\n"
                ).encode("ascii")
                code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_smuggle)
                self.assertEqual(code, 400)

                # 7. Conflicting duplicate Content-Length and signed Content-Length -> 400
                for bad_cl in (
                    "Content-Length: 2\r\nContent-Length: 5",
                    "Content-Length: 2, 5",
                    "Content-Length: +2",
                ):
                    req_bad_cl = (
                        f"POST /webhook HTTP/1.1\r\n"
                        f"Host: 127.0.0.1:{in_port}\r\n"
                        f"{bad_cl}\r\n"
                        f"Connection: close\r\n\r\n{{}}"
                    ).encode("ascii")
                    code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_bad_cl)
                    self.assertEqual(code, 400, f"bad CL {bad_cl!r} should return 400")

                # 8. Identical duplicate Content-Length -> 200
                req_same_cl = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Content-Length: 2\r\n"
                    f"Content-Length: 2\r\n"
                    f"Connection: close\r\n\r\n{{}}"
                ).encode("ascii")
                code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_same_cl)
                self.assertEqual(code, 200)

                # 9. Missing both Content-Length and Transfer-Encoding on POST -> 411
                req_no_len = (
                    f"POST /webhook HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{in_port}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Connection: close\r\n\r\n"
                ).encode("ascii")
                code, _ = await asyncio.to_thread(self._raw_http_status, in_port, req_no_len)
                self.assertEqual(code, 411)

                # 10. Sec-Fetch-Site: cross-site rejected with 403 even without Origin
                code, _, _ = await asyncio.to_thread(
                    _http_request,
                    in_port,
                    "POST",
                    "/webhook",
                    b'{"text":"csrf"}',
                    {"Content-Type": "application/json", "Sec-Fetch-Site": "cross-site"},
                )
                self.assertEqual(code, 403)
            finally:
                await asyncio.to_thread(srv.stop)

        asyncio.run(_run())

    def test_alertmanager_over_50_alerts_batched_sequentially(self):
        async def _run():
            batch_sizes: List[int] = []

            async def fake_push(events: List[Dict[str, Any]]) -> Dict[str, Any]:
                batch_sizes.append(len(events))
                return {"results": [{"status": "accepted"} for _ in events]}

            srv = webhook.InboundWebhookServer(
                host="127.0.0.1",
                port=0,
                path="/webhook",
                secret="",
                payload_preset="alertmanager",
                max_body_bytes=1048576,
                push_events_fn=fake_push,
                stats=webhook.GatewayStats(),
            )
            in_port = srv.start(asyncio.get_running_loop())
            try:
                am_payload = {
                    "version": "4",
                    "status": "firing",
                    "receiver": "ops",
                    "alerts": [
                        {
                            "status": "firing",
                            "labels": {"alertname": f"Alert{i}", "severity": "warning"},
                            "annotations": {"summary": f"Alert number {i}"},
                            "startsAt": "2026-12-20T10:00:00.123456789Z",
                            "fingerprint": f"fp_{i:04d}",
                        }
                        for i in range(125)
                    ],
                }
                raw = json.dumps(am_payload).encode("utf-8")
                code, _, resp = await asyncio.to_thread(
                    _http_request, in_port, "POST", "/webhook", raw, {"Content-Type": "application/json"}
                )
                self.assertEqual(code, 200)
                parsed = json.loads(resp.decode("utf-8"))
                self.assertEqual(parsed["accepted"], 125)
                self.assertEqual(batch_sizes, [50, 50, 25])
            finally:
                await asyncio.to_thread(srv.stop)

        asyncio.run(_run())

    def test_json_payload_hmac_secret_isolation_and_generic_title_priority(self):
        async def _run():
            # Feishu/DingTalk HMAC signing secret must NEVER be sent as Bearer when jsonPayload is used
            for hmac_preset in ("feishu_webhook", "dingtalk_webhook"):
                cfg = webhook.WebhookConfig(
                    outbound_url=self.base_url,
                    outbound_preset=hmac_preset,
                    outbound_secret=f"{hmac_preset}-hmac-secret",
                    allow_private_outbound=True,
                )
                await webhook.deliver_outbound(cfg=cfg, raw_json_payload={"custom": hmac_preset})
                self.assertNotIn("authorization", self.mock.requests[-1]["headers"])

                # Even with preset_override="generic_json", never repurpose configured HMAC key as Bearer
                await webhook.deliver_outbound(
                    cfg=cfg,
                    preset_override="generic_json",
                    raw_json_payload={"custom": "override"},
                )
                self.assertNotIn("authorization", self.mock.requests[-1]["headers"])

            # generic_json with Bearer secret DOES attach Bearer on raw_json_payload to configured URL
            cfg_gen = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="generic_json",
                outbound_secret="bearer-secret-ok",
                allow_private_outbound=True,
            )
            await webhook.deliver_outbound(cfg=cfg_gen, raw_json_payload={"ping": True})
            self.assertEqual(self.mock.requests[-1]["headers"]["authorization"], "Bearer bearer-secret-ok")

            # generic_json populates meta.title & meta.priority via setdefault without mutating caller's dict
            caller_meta = {"env": "prod"}
            await webhook.deliver_outbound(
                cfg=cfg_gen,
                text="Shipped",
                title="Release v3",
                priority="high",
                meta=caller_meta,
            )
            self.assertEqual(caller_meta, {"env": "prod"})
            sent_body = json.loads(self.mock.requests[-1]["body"].decode("utf-8"))
            self.assertEqual(sent_body["meta"]["title"], "Release v3")
            self.assertEqual(sent_body["meta"]["priority"], "high")
            self.assertEqual(sent_body["meta"]["env"], "prod")

        asyncio.run(_run())

    def test_ntfy_long_unicode_title_and_control_char_stripping(self):
        async def _run():
            long_title = ("Alert \u26a0 \U0001f6a8 \u03a9-\u00e9 " * 25) + "\x00\x1b\r\nInjected: bad\x7f"
            safe_val = webhook._safe_header_value(long_title)
            self.assertTrue(safe_val.startswith("=?utf-8?b?"))
            self.assertTrue(safe_val.endswith("?="))
            self.assertNotIn("\r", safe_val)
            self.assertNotIn("\n", safe_val)
            self.assertFalse(any(ord(c) < 0x20 or ord(c) == 0x7F for c in safe_val))

            # Deliver long Unicode title against real mock HTTP server without InvalidHeader crash
            cfg_ntfy = webhook.WebhookConfig(
                outbound_url=f"http://127.0.0.1:{self.port}/alerts",
                outbound_preset="ntfy",
                outbound_secret="ntfy-tok",
                allow_private_outbound=True,
            )
            status, _, _ = await webhook.deliver_outbound(cfg=cfg_ntfy, title=long_title, text="body", priority="high")
            self.assertEqual(status, 200)
            self.assertEqual(self.mock.requests[-1]["headers"]["title"], safe_val)

            # Latin-1 title strips control chars cleanly
            self.assertEqual(webhook._safe_header_value("Hello\x00World\r\nTest\x7f"), "Hello World  Test")

        asyncio.run(_run())

    def test_retry_after_non_finite_and_outbound_secret_header_validation(self):
        async def _run():
            cfg = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="generic_json",
                outbound_secret="sec-token-123",
                allow_private_outbound=True,
            )
            for bad_ra in ("inf", "-inf", "nan", "1e400", "not-a-date"):
                self.mock.next_status = 429
                self.mock.next_headers = {"Retry-After": bad_ra}
                self.mock.next_body = b"slow down"
                with self.assertRaises(OutboxError) as ctx:
                    await webhook.deliver_outbound(cfg=cfg, text="hi")
                self.assertEqual(ctx.exception.disposition, "retryable")
                self.assertIsNone(ctx.exception.retry_after_sec)

            # Non-latin1 outboundHeadersJson rejected in --check-config
            rc, out = webhook.validate_config_report({
                "listenEnabled": True,
                "outboundHeadersJson": json.dumps({"X-Note": "alert \u26a0"}),
            })
            self.assertEqual(rc, 1)
            self.assertFalse(out["ok"])

            # Control chars or non-latin1 Bearer outboundSecret rejected in --check-config
            rc2, out2 = webhook.validate_config_report({
                "listenEnabled": True,
                "outboundPreset": "generic_json",
                "outboundSecret": "bad\r\nsecret",
            })
            self.assertEqual(rc2, 1)
            self.assertFalse(out2["ok"])

            rc3, out3 = webhook.validate_config_report({
                "listenEnabled": True,
                "outboundPreset": "generic_json",
                "outboundSecret": "secret-\u03a9-unicode",
            })
            self.assertEqual(rc3, 1)
            self.assertFalse(out3["ok"])

            # Bad Bearer outboundSecret at runtime raises permanent OutboxError and never leaks secret
            bad_secret = "secret-\u03a9-unicode-leak"
            bad_cfg = webhook.WebhookConfig(
                outbound_url=self.base_url,
                outbound_preset="generic_json",
                outbound_secret=bad_secret,
                allow_private_outbound=True,
            )
            with self.assertRaises(OutboxError) as ctx_sec:
                await webhook.deliver_outbound(cfg=bad_cfg, text="hi")
            self.assertEqual(ctx_sec.exception.disposition, "permanent")
            self.assertNotIn(bad_secret, str(ctx_sec.exception))

            # Direct send_outbound_http_sync with non-latin1 header converts UnicodeEncodeError into permanent OutboxError
            with self.assertRaises(OutboxError) as ctx_hdr:
                webhook.send_outbound_http_sync(
                    url=self.base_url,
                    body=b"{}",
                    headers={"X-Bad": "val-\u26a0-sec123"},
                    allow_private=True,
                    secrets_to_scrub=["sec123"],
                )
            self.assertEqual(ctx_hdr.exception.disposition, "permanent")
            self.assertNotIn("sec123", str(ctx_hdr.exception))

        asyncio.run(_run())

    def test_http_proxy_env_vars_ignored_on_outbound(self):
        proxy_hits: List[bytes] = []
        proxy_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        proxy_sock.bind(("127.0.0.1", 0))
        proxy_sock.listen(5)
        proxy_sock.settimeout(0.2)
        proxy_port = int(proxy_sock.getsockname()[1])
        stop_ev = threading.Event()

        def _trap_proxy() -> None:
            while not stop_ev.is_set():
                try:
                    cli, _ = proxy_sock.accept()
                    proxy_hits.append(cli.recv(1024))
                    cli.close()
                except socket.timeout:
                    continue
                except OSError:
                    break

        t = threading.Thread(target=_trap_proxy, daemon=True)
        t.start()
        try:
            proxy_url = f"http://127.0.0.1:{proxy_port}"
            with patch.dict(
                os.environ,
                {
                    "HTTP_PROXY": proxy_url,
                    "http_proxy": proxy_url,
                    "HTTPS_PROXY": proxy_url,
                    "https_proxy": proxy_url,
                },
            ):
                cfg = webhook.WebhookConfig(
                    outbound_url=self.base_url,
                    outbound_preset="slack_webhook",
                    allow_private_outbound=True,
                )
                status, _, _ = asyncio.run(webhook.deliver_outbound(cfg=cfg, text="direct bypass proxy"))
                self.assertEqual(status, 200)
                self.assertEqual(len(self.mock.requests), 1)
                self.assertEqual(proxy_hits, [])
        finally:
            stop_ev.set()
            proxy_sock.close()
            t.join(timeout=2.0)

    def test_grafana_detection_narrowed_nanosecond_timestamps_and_windows_eaddrinuse(self):
        # Generic JSON with state="ok" or GitHub with state="pending" must NOT be misclassified as Grafana
        p1, _ = webhook.parse_inbound_webhook(
            json.dumps({"state": "ok", "title": "Deploy finished"}).encode("utf-8"),
            {"Content-Type": "application/json"},
            preset="auto",
        )
        self.assertEqual(p1, "generic")

        p2, _ = webhook.parse_inbound_webhook(
            json.dumps({
                "state": "pending",
                "repository": {"full_name": "acme/app", "html_url": "https://github.com/acme/app"},
            }).encode("utf-8"),
            {"Content-Type": "application/json"},
            preset="auto",
        )
        self.assertEqual(p2, "github")

        # True Grafana payloads still auto-detect cleanly
        for g_obj in (
            {"state": "alerting", "title": "CPU High", "message": "95%"},
            {"dashboardId": 7, "state": "ok", "title": "CPU Recovered"},
        ):
            pg, _ = webhook.parse_inbound_webhook(json.dumps(g_obj).encode("utf-8"), {}, preset="auto")
            self.assertEqual(pg, "grafana")

        # Python 3.10+ nanosecond and lowercase-z Alertmanager timestamps
        ms_nano = webhook._parse_iso_ms("2026-12-20T10:00:00.123456789Z", 999)
        self.assertEqual(ms_nano, 1797760800123)
        ms_lower = webhook._parse_iso_ms("2026-12-20T10:00:00.5z", 999)
        self.assertEqual(ms_lower, 1797760800500)
        self.assertEqual(webhook._parse_iso_ms(float("inf"), 999), 999)

        # Windows WSAEADDRINUSE (winerror=10048) recognized as non-blocking busy port note
        win_err = OSError("address already in use")
        win_err.errno = 99999
        win_err.winerror = 10048
        fake_sock = MagicMock()
        fake_sock.bind.side_effect = win_err
        with patch.object(socket, "socket", return_value=fake_sock):
            note = webhook._probe_port_availability("127.0.0.1", 19880)
        self.assertIsNotNone(note)
        assert note is not None
        self.assertIn("already in use", note)

    def test_wave1_webhook_regressions_concurrency_slowloris_ratelimit_httperror_close_shutdown_and_bad_json(self):
        # 1) WEBHOOK-02: send_outbound_http_sync closes urllib.error.HTTPError in finally
        import io as _io
        import urllib.error as _uerr

        for err_code, hdrs in ((429, {"Retry-After": "9"}), (400, {})):
            closed_flag = {"closed": False}

            class _SpyHttpError(_uerr.HTTPError):
                def close(self_inner) -> None:
                    closed_flag["closed"] = True
                    super().close()

            spy_err = _SpyHttpError(
                "http://127.0.0.1/hook",
                err_code,
                "Err",
                hdrs,
                _io.BytesIO(b"error payload"),
            )
            fake_opener = MagicMock()
            fake_opener.open.side_effect = spy_err
            with patch.object(webhook, "_build_safe_opener", return_value=fake_opener):
                with self.assertRaises(OutboxError) as ctx_he:
                    webhook.send_outbound_http_sync(
                        url="http://127.0.0.1/hook",
                        body=b"{}",
                        headers={"Content-Type": "application/json"},
                        allow_private=True,
                    )
            self.assertTrue(closed_flag["closed"], f"HTTPError({err_code}) must be closed in finally")
            if err_code == 429:
                self.assertEqual(ctx_he.exception.disposition, "retryable")
                self.assertEqual(ctx_he.exception.retry_after_sec, 9)
            else:
                self.assertEqual(ctx_he.exception.disposition, "permanent")

        # 2) WEBHOOK-03 (parse_inbound_webhook): malformed JSON with explicit application/json -> ValueError (400)
        for ct in ("application/json", "application/json; charset=utf-8", "application/cloudevents+json"):
            with self.assertRaises(ValueError):
                webhook.parse_inbound_webhook(b"{bad json", {"Content-Type": ct}, preset="auto")
        # Plain text under preset="auto" continues to succeed
        used_txt, evs_txt = webhook.parse_inbound_webhook(b"{not json but text", {"Content-Type": "text/plain"}, preset="auto")
        self.assertEqual(used_txt, "generic")
        self.assertEqual(len(evs_txt), 1)

        # 3) WEBHOOK-01 (per-IP sliding window unit check)
        rl = webhook._PerIpRateLimiter(max_requests=2, window_sec=5.0)
        self.assertEqual(rl.allow("10.0.0.1", now=100.0)[0], True)
        self.assertEqual(rl.allow("10.0.0.1", now=101.0)[0], True)
        ok3, ra3 = rl.allow("10.0.0.1", now=102.0)
        self.assertFalse(ok3)
        self.assertGreaterEqual(ra3, 1)
        # Different IP is unaffected; original IP recovers once window slides past t=105.0
        self.assertEqual(rl.allow("10.0.0.2", now=102.0)[0], True)
        self.assertEqual(rl.allow("10.0.0.1", now=105.1)[0], True)

        async def _run():
            # 4) WEBHOOK-01: Bounded concurrency (503 on saturation) + Slowloris wall-clock deadline (408)
            #    + per-IP rate limit (429) + malformed application/json -> HTTP 400
            release_gate = asyncio.Event()
            entered_count = {"n": 0}
            two_entered = asyncio.Event()

            async def _blocking_push(events: List[Dict[str, Any]]) -> Dict[str, Any]:
                entered_count["n"] += 1
                if entered_count["n"] >= 2:
                    two_entered.set()
                await release_gate.wait()
                return {"results": [{"status": "accepted"} for _ in events]}

            srv_conc = webhook.InboundWebhookServer(
                host="127.0.0.1",
                port=0,
                path="/webhook",
                secret="",
                payload_preset="auto",
                max_body_bytes=4096,
                push_events_fn=_blocking_push,
                stats=webhook.GatewayStats(),
                max_concurrent_requests=2,
                request_deadline_sec=0.5,
                rate_limit_max_requests=50,
            )
            port_conc = srv_conc.start(asyncio.get_running_loop())
            try:
                body_ok = json.dumps({"title": "Conc", "text": "hi"}).encode("utf-8")
                t1 = asyncio.create_task(
                    asyncio.to_thread(_http_request, port_conc, "POST", "/webhook", body_ok, {"Content-Type": "application/json"})
                )
                t2 = asyncio.create_task(
                    asyncio.to_thread(_http_request, port_conc, "POST", "/webhook", body_ok, {"Content-Type": "application/json"})
                )
                await asyncio.wait_for(two_entered.wait(), timeout=5.0)

                # 3rd concurrent request MUST immediately get HTTP 503!
                def _raw_post_status(port: int) -> int:
                    with socket.create_connection(("127.0.0.1", port), timeout=3.0) as s:
                        req = (
                            f"POST /webhook HTTP/1.1\r\n"
                            f"Host: 127.0.0.1:{port}\r\n"
                            f"Content-Type: application/json\r\n"
                            f"Content-Length: {len(body_ok)}\r\n"
                            f"Connection: close\r\n\r\n"
                        ).encode("ascii") + body_ok
                        with contextlib.suppress(OSError):
                            s.sendall(req)
                        data = s.recv(1024)
                    first_line = data.split(b"\r\n", 1)[0].decode("ascii", errors="replace")
                    return int(first_line.split()[1])

                code_sat = await asyncio.to_thread(_raw_post_status, port_conc)
                self.assertEqual(code_sat, 503)

                release_gate.set()
                r1, r2 = await asyncio.gather(t1, t2)
                self.assertEqual(r1[0], 200)
                self.assertEqual(r2[0], 200)

                # Malformed JSON with explicit Content-Type: application/json -> HTTP 400!
                code_bad_json, _, _ = await asyncio.to_thread(
                    _http_request,
                    port_conc,
                    "POST",
                    "/webhook",
                    b"{bad json",
                    {"Content-Type": "application/json"},
                )
                self.assertEqual(code_bad_json, 400)

                # Slowloris drip-feed body (1 byte every 0.08s, deadline=0.5s) -> terminates with HTTP 408!
                def _slowloris_body(port: int) -> Tuple[int, float]:
                    t0 = time.monotonic()
                    with socket.create_connection(("127.0.0.1", port), timeout=3.0) as s:
                        s.settimeout(3.0)
                        s.sendall(
                            f"POST /webhook HTTP/1.1\r\n"
                            f"Host: 127.0.0.1:{port}\r\n"
                            f"Content-Type: text/plain\r\n"
                            f"Content-Length: 100\r\n"
                            f"Connection: close\r\n\r\n".encode("ascii")
                        )
                        for _ in range(25):
                            try:
                                s.sendall(b"x")
                            except OSError:
                                break
                            time.sleep(0.08)
                        resp_chunks: List[bytes] = []
                        while True:
                            try:
                                chunk = s.recv(4096)
                            except OSError:
                                break
                            if not chunk:
                                break
                            resp_chunks.append(chunk)
                    elapsed = time.monotonic() - t0
                    raw = b"".join(resp_chunks)
                    first_line = raw.split(b"\r\n", 1)[0].decode("ascii", errors="replace")
                    status = int(first_line.split()[1]) if len(first_line.split()) >= 2 else 0
                    return status, elapsed

                slow_status, slow_elapsed = await asyncio.to_thread(_slowloris_body, port_conc)
                self.assertEqual(slow_status, 408)
                self.assertLess(slow_elapsed, 2.5)

                # Single-line Slowloris: request-line drip before parse_request() -> HTTP 408 (never silent drop!)
                def _slowloris_single_line(port: int, prefix: bytes) -> Tuple[int, float]:
                    t0 = time.monotonic()
                    with socket.create_connection(("127.0.0.1", port), timeout=3.0) as s:
                        s.settimeout(3.0)
                        if prefix:
                            s.sendall(prefix)
                        for _ in range(25):
                            try:
                                s.sendall(b"a")
                            except OSError:
                                break
                            time.sleep(0.08)
                        resp_chunks: List[bytes] = []
                        while True:
                            try:
                                chunk = s.recv(4096)
                            except OSError:
                                break
                            if not chunk:
                                break
                            resp_chunks.append(chunk)
                    elapsed = time.monotonic() - t0
                    raw = b"".join(resp_chunks)
                    first_line = raw.split(b"\r\n", 1)[0].decode("ascii", errors="replace")
                    status = int(first_line.split()[1]) if len(first_line.split()) >= 2 else 0
                    return status, elapsed

                reqline_status, reqline_elapsed = await asyncio.to_thread(
                    _slowloris_single_line, port_conc, b"POST /web"
                )
                self.assertEqual(reqline_status, 408)
                self.assertLess(reqline_elapsed, 2.5)

                hdrline_status, hdrline_elapsed = await asyncio.to_thread(
                    _slowloris_single_line,
                    port_conc,
                    f"POST /webhook HTTP/1.1\r\nHost: 127.0.0.1:{port_conc}\r\nX-Slow: ".encode("ascii"),
                )
                self.assertEqual(hdrline_status, 408)
                self.assertLess(hdrline_elapsed, 2.5)
            finally:
                srv_conc.stop()

            # Per-IP HTTP rate limiting -> 429 Too Many Requests with Retry-After
            async def _fast_push(events: List[Dict[str, Any]]) -> Dict[str, Any]:
                return {"results": [{"status": "accepted"} for _ in events]}

            srv_rl = webhook.InboundWebhookServer(
                host="127.0.0.1",
                port=0,
                path="/webhook",
                secret="",
                payload_preset="auto",
                max_body_bytes=4096,
                push_events_fn=_fast_push,
                stats=webhook.GatewayStats(),
                rate_limit_max_requests=3,
                rate_limit_window_sec=10.0,
            )
            port_rl = srv_rl.start(asyncio.get_running_loop())
            try:
                ok_body = json.dumps({"text": "ping"}).encode("utf-8")
                for _ in range(3):
                    c, _, _ = await asyncio.to_thread(
                        _http_request, port_rl, "POST", "/webhook", ok_body, {"Content-Type": "application/json"}
                    )
                    self.assertEqual(c, 200)
                c4, hdrs4, _ = await asyncio.to_thread(
                    _http_request, port_rl, "POST", "/webhook", ok_body, {"Content-Type": "application/json"}
                )
                self.assertEqual(c4, 429)
                self.assertIn("retry-after", {k.lower() for k in hdrs4.keys()})
            finally:
                srv_rl.stop()

            # 5) WEBHOOK-03: @conn.on_shutdown stops the inbound HTTP server immediately
            self.assertTrue(webhook.conn._shutdown_handlers, "Expected @conn.on_shutdown registered")
            srv_sd = webhook.InboundWebhookServer(
                host="127.0.0.1",
                port=0,
                path="/webhook",
                secret="",
                payload_preset="auto",
                max_body_bytes=4096,
                push_events_fn=_fast_push,
                stats=webhook.GatewayStats(),
            )
            srv_sd.start(asyncio.get_running_loop())
            webhook._inbound_server = srv_sd
            self.assertTrue(srv_sd.running)
            for cb in list(webhook.conn._shutdown_handlers):
                await cb()
            self.assertIsNone(webhook._inbound_server)
            self.assertFalse(srv_sd.running)

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
