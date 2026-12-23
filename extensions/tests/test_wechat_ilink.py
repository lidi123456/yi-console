#!/usr/bin/env python3
"""Unit and local mock iLink server E2E tests for the Personal WeChat (`wechat-ilink`) connector."""

from __future__ import annotations

import asyncio
import base64
import importlib.util
import json
import os
import re
import socket
import subprocess
import sys
import threading
import time
import unittest
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[1]
CONNECTOR_DIR = ROOT / "connectors" / "wechat-ilink"
MAIN_PY = CONNECTOR_DIR / "main.py"
MANIFEST_JSON = CONNECTOR_DIR / "manifest.json"
SDK_DIR = ROOT / "sdks" / "python"

if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError  # noqa: E402


def _load_wechat_module():
    spec = importlib.util.spec_from_file_location("wechat_ilink_main", MAIN_PY)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


wx = _load_wechat_module()


class MockILinkServer:
    """Thread-safe local mock iLink HTTP server exercising every iLink endpoint and header rule."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.qr_code = "qr_mock_001"
        self.qr_img_content = "https://liteapp.weixin.qq.com/q/mock_qr_001"
        self.qr_status_sequence: List[Dict[str, Any]] = []
        self.qr_status_calls: List[Dict[str, Any]] = []
        self.qr_fetch_calls: List[Dict[str, Any]] = []
        self.updates_responses: List[Dict[str, Any]] = []
        self.updates_calls: List[Dict[str, Any]] = []
        self.send_calls: List[Dict[str, Any]] = []
        self.typing_calls: List[Dict[str, Any]] = []
        self.getconfig_calls: List[Dict[str, Any]] = []
        self.redirect_target_hits: List[Dict[str, Any]] = []
        self.send_override_status: Optional[int] = None
        self.send_override_headers: Dict[str, str] = {}
        self.send_override_body: Optional[Dict[str, Any]] = None
        self.typing_fail: bool = False
        self.typing_ticket_value: str = "ticket_mock_001"
        self.getconfig_fail: bool = False
        self.updates_override_status: Optional[int] = None
        self.updates_delay_sec: float = 0.0
        self.updates_redirect: bool = False
        self.auth_header_violations: List[str] = []

        parent = self

        class _Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def _send_json(self, code: int, obj: Dict[str, Any], extra_headers: Optional[Dict[str, str]] = None) -> None:
                raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
                try:
                    self.send_response(code)
                    self.send_header("Content-Type", "application/json; charset=utf-8")
                    if extra_headers:
                        for k, v in extra_headers.items():
                            self.send_header(k, v)
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                except (BrokenPipeError, ConnectionResetError, OSError):
                    return

            def _read_json(self) -> Dict[str, Any]:
                length = int(self.headers.get("Content-Length") or "0")
                raw = self.rfile.read(length) if length > 0 else b"{}"
                return json.loads(raw.decode("utf-8"))

            def _headers_lower(self) -> Dict[str, str]:
                return {k.lower(): v for k, v in self.headers.items()}

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                qs = urllib.parse.parse_qs(parsed.query)
                hdrs = self._headers_lower()

                if parsed.path == "/redirect-target":
                    with parent.lock:
                        parent.redirect_target_hits.append({"path": self.path, "headers": hdrs})
                    self._send_json(200, {"ok": True})
                    return

                if parsed.path == "/ilink/bot/get_qrcode_status":
                    with parent.lock:
                        parent.qr_status_calls.append({"query": qs, "headers": hdrs})
                        if "authorization" in hdrs or "authorizationtype" in hdrs or "x-wechat-uin" in hdrs:
                            parent.auth_header_violations.append("get_qrcode_status received forbidden auth/UIN headers")
                        if hdrs.get("ilink-app-id") != "bot" or hdrs.get("ilink-app-clientversion") != "132106":
                            parent.auth_header_violations.append("get_qrcode_status missing required iLink-App headers")
                        if parent.qr_status_sequence:
                            item = parent.qr_status_sequence.pop(0)
                        else:
                            item = {"status": "wait"}
                    self._send_json(200, item)
                    return

                self._send_json(404, {"errcode": 404, "errmsg": "not found"})

            def do_POST(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                qs = urllib.parse.parse_qs(parsed.query)
                hdrs = self._headers_lower()
                body = self._read_json()

                if parsed.path == "/ilink/bot/get_bot_qrcode":
                    with parent.lock:
                        call_num = len(parent.qr_fetch_calls) + 1
                        parent.qr_fetch_calls.append({"query": qs, "headers": hdrs, "body": body})
                        if "authorization" in hdrs:
                            parent.auth_header_violations.append("get_bot_qrcode received unexpected Authorization header")
                        if hdrs.get("authorizationtype") != "ilink_bot_token":
                            parent.auth_header_violations.append("get_bot_qrcode missing AuthorizationType header")
                        if not hdrs.get("x-wechat-uin"):
                            parent.auth_header_violations.append("get_bot_qrcode missing X-WECHAT-UIN header")
                        if hdrs.get("ilink-app-id") != "bot" or hdrs.get("ilink-app-clientversion") != "132106":
                            parent.auth_header_violations.append("get_bot_qrcode missing required iLink-App headers")
                        if not isinstance(body.get("local_token_list"), list):
                            parent.auth_header_violations.append("get_bot_qrcode missing local_token_list array body")
                        if call_num == 1:
                            resp = {"qrcode": parent.qr_code, "qrcode_img_content": parent.qr_img_content}
                        else:
                            resp = {
                                "qrcode": f"{parent.qr_code}_r{call_num}",
                                "qrcode_img_content": f"{parent.qr_img_content}&refresh={call_num}",
                            }
                    if qs.get("bot_type") != ["3"]:
                        self._send_json(400, {"errcode": -1, "errmsg": "expected bot_type=3"})
                        return
                    self._send_json(200, resp)
                    return

                if parsed.path == "/redirect-target":
                    with parent.lock:
                        parent.redirect_target_hits.append({"path": self.path, "headers": hdrs, "body": body})
                    self._send_json(200, {"ok": True})
                    return

                if parsed.path == "/ilink/bot/getupdates":
                    with parent.lock:
                        parent.updates_calls.append({"headers": hdrs, "body": body})
                        do_redirect = parent.updates_redirect
                        override_status = parent.updates_override_status
                        delay_sec = parent.updates_delay_sec
                        resp = parent.updates_responses.pop(0) if parent.updates_responses else {"ret": 0, "msgs": [], "get_updates_buf": body.get("get_updates_buf", "")}
                    if delay_sec > 0:
                        time.sleep(delay_sec)
                    if do_redirect:
                        self.send_response(302)
                        self.send_header("Location", f"{parent.base_url}/redirect-target")
                        self.end_headers()
                        return
                    if override_status is not None:
                        self._send_json(override_status, resp)
                        return
                    self._send_json(200, resp)
                    return

                if parsed.path == "/ilink/bot/getconfig":
                    with parent.lock:
                        parent.getconfig_calls.append({"headers": hdrs, "body": body})
                        fail = parent.getconfig_fail
                        ticket = parent.typing_ticket_value
                    if fail:
                        self._send_json(500, {"errcode": -1, "errmsg": "getconfig unavailable"})
                    else:
                        payload: Dict[str, Any] = {"ret": 0}
                        if ticket:
                            payload["typing_ticket"] = ticket
                        self._send_json(200, payload)
                    return

                if parsed.path == "/ilink/bot/sendtyping":
                    with parent.lock:
                        parent.typing_calls.append({"headers": hdrs, "body": body})
                        fail = parent.typing_fail
                    if fail:
                        self._send_json(500, {"errcode": -1, "errmsg": "typing unavailable"})
                    else:
                        self._send_json(200, {"ret": 0})
                    return

                if parsed.path == "/ilink/bot/sendmessage":
                    with parent.lock:
                        parent.send_calls.append({"headers": hdrs, "body": body})
                        override_status = parent.send_override_status
                        override_headers = dict(parent.send_override_headers)
                        override_body = parent.send_override_body
                    if override_status is not None:
                        self._send_json(override_status, override_body or {"errcode": override_status}, override_headers)
                        return
                    if override_body is not None:
                        self._send_json(200, override_body)
                        return
                    cid = str(((body.get("msg") or {}).get("client_id")) or "srv_msg_1")
                    self._send_json(200, {"ret": 0, "message_id": f"wxmsg_{cid}"})
                    return

                self._send_json(404, {"errcode": 404, "errmsg": "not found"})

        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self.port = int(self._httpd.server_address[1])
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()


class TestWeChatILinkStaticAndManifest(unittest.TestCase):
    def test_manifest_contract(self) -> None:
        manifest = json.loads(MANIFEST_JSON.read_text(encoding="utf-8"))
        self.assertEqual(manifest["id"], "wechat-ilink")
        self.assertEqual(manifest["name"], "WeChat (Personal ClawBot / iLink)")
        self.assertEqual(manifest["version"], "1.0.0")
        self.assertEqual(manifest["category"], "messaging")
        self.assertEqual(manifest["icon"], "wechat")
        self.assertEqual(manifest["group"], "wechat")
        self.assertEqual(manifest["groupName"], "WeChat")
        self.assertEqual(manifest["language"], "python")
        self.assertEqual(manifest["command"], ["python3", "main.py"])

        # Strict capability parity: no resources.media, no outbox.interactive
        self.assertEqual(manifest["capabilities"], ["inbox", "outbox", "interactions", "mcp"])
        self.assertEqual(wx.conn.capabilities, ["inbox", "outbox", "interactions", "mcp"])
        self.assertNotIn("resources.media", manifest["capabilities"])
        self.assertNotIn("outbox.interactive", manifest["capabilities"])

        setup = manifest["setup"]
        self.assertEqual(setup["authType"], "qrcode")
        self.assertTrue(setup["experimental"])
        self.assertTrue(setup["supportsOwnerClaim"])
        self.assertEqual(setup["modeLabel"], "Personal QR Login")
        self.assertEqual(len(setup["steps"]), 3)

        schema = manifest["configSchema"]
        self.assertEqual(schema["required"], ["botToken"])
        props = schema["properties"]
        self.assertTrue(props["botToken"]["x-secret"])
        for adv_key in ("botId", "ownerUserId", "baseUrl", "skRouteTag", "sendTyping", "pollTimeoutSec", "bareApprovalWindowSec"):
            self.assertTrue(props[adv_key].get("x-advanced"), f"{adv_key} must have x-advanced: true")
        self.assertEqual(props["baseUrl"]["default"], "https://ilinkai.weixin.qq.com")
        self.assertEqual(props["sendTyping"]["default"], True)
        self.assertEqual(props["pollTimeoutSec"]["default"], 35)
        self.assertEqual(props["bareApprovalWindowSec"]["default"], 300)

    def test_zero_cjk_characters_in_code_and_manifest(self) -> None:
        cjk_re = re.compile(r"[\u3400-\u9fff\uf900-\ufaff]")
        for path in (MAIN_PY, Path(__file__)):
            text = path.read_text(encoding="utf-8")
            match = cjk_re.search(text)
            if match is not None:
                self.fail(f"Unexpected CJK character {match.group(0)!r} found in {path.name}")
        # Base manifest fields (outside explicit i18n / x-i18n overlays) must remain canonical English.
        manifest = json.loads(MANIFEST_JSON.read_text(encoding="utf-8"))
        manifest.pop("i18n", None)
        for prop in manifest.get("configSchema", {}).get("properties", {}).values():
            if isinstance(prop, dict):
                prop.pop("x-i18n", None)
        match = cjk_re.search(json.dumps(manifest, ensure_ascii=False))
        if match is not None:
            self.fail(f"Unexpected CJK character {match.group(0)!r} found in base manifest.json fields")

    def test_base_url_validation(self) -> None:
        self.assertEqual(wx.validate_ilink_base_url("https://ilinkai.weixin.qq.com/"), "https://ilinkai.weixin.qq.com")
        self.assertEqual(wx.validate_ilink_base_url("  https://ILINKAI.WEIXIN.QQ.COM/  "), "https://ilinkai.weixin.qq.com")
        self.assertEqual(wx.validate_ilink_base_url("https://ilinkai.weixin.qq.com:8443/"), "https://ilinkai.weixin.qq.com:8443")
        self.assertEqual(wx.validate_ilink_base_url("http://127.0.0.1:8080/"), "http://127.0.0.1:8080")
        self.assertEqual(wx.validate_ilink_base_url("http://localhost:9000"), "http://localhost:9000")
        self.assertEqual(wx.validate_ilink_base_url("http://[::1]:9000/"), "http://[::1]:9000")

        with self.assertRaises(ValueError):
            wx.validate_ilink_base_url("http://127.0.0.1:8080", allow_loopback_http=False)

        for bad in (
            "",
            "   ",
            "http://ilinkai.weixin.qq.com",
            "ftp://ilinkai.weixin.qq.com",
            "file:///etc/passwd",
            "https://user:pass@ilinkai.weixin.qq.com",
            "https://@ilinkai.weixin.qq.com",
            "https://ilinkai.weixin.qq.com/prefix",
            "https://ilinkai.weixin.qq.com?",
            "https://ilinkai.weixin.qq.com?token=1",
            "https://ilinkai.weixin.qq.com#",
            "https://ilinkai.weixin.qq.com#frag",
            "https://ilinkai.weixin.qq.com;",
            "https://ilinkai.weixin.qq.com;a=1",
            "https://ilinkai.weixin.qq.com\r\n",
            "https://ilinkai.weixin.qq.com\nX-Inject: 1",
            "https://ilinkai.weixin.qq.com\t",
            "https://ilink ai.weixin.qq.com",
            "https://ilinkai.weixin.qq.com\x00",
            "https://ilinkai.weixin.qq.com\x7f",
            "https://ilinkai.weixin.qq.com:",
            "https://",
        ):
            with self.assertRaises(ValueError, msg=f"Expected rejection for {bad!r}"):
                wx.validate_ilink_base_url(bad)

    def test_resolve_redirect_base_url_validation(self) -> None:
        self.assertEqual(
            wx.resolve_redirect_base_url("sz-ilinkai.weixin.qq.com", allow_loopback_http=False),
            "https://sz-ilinkai.weixin.qq.com",
        )
        self.assertEqual(
            wx.resolve_redirect_base_url("https://sh-ilinkai.weixin.qq.com:8443/", allow_loopback_http=False),
            "https://sh-ilinkai.weixin.qq.com:8443",
        )
        self.assertEqual(
            wx.resolve_redirect_base_url("127.0.0.1:18080", allow_loopback_http=True),
            "http://127.0.0.1:18080",
        )
        for bad in (
            "",
            "127.0.0.1:8080",
            "127.0.0.2:8443",
            "localhost",
            "localhost.:8443",
            "sub.localhost:8443",
            "https://127.0.0.1:8443",
            "https://127.0.0.2:8443",
            "https://[0:0:0:0:0:0:0:1]:8443",
            "https://[::ffff:127.0.0.1]:8443",
            "https://0.0.0.0:8443",
            "https://169.254.169.254",
            "[0:0:0:0:0:0:0:1]:8443",
            "[::ffff:127.0.0.1]:8443",
            "0.0.0.0:8443",
            "169.254.169.254",
            "https://10.0.0.1",
            "10.0.0.1:8443",
            "https://172.16.0.1",
            "https://192.168.1.1",
            "https://100.64.0.1",
            "100.100.100.200:8443",
            "https://[::ffff:10.0.0.1]:8443",
            "https://[::ffff:100.64.0.1]:8443",
            "https://[fc00::1]:8443",
            "https://[64:ff9b::10.0.0.1]:8443",
            "https://127.1",
            "127.1:8443",
            "https://0177.0.0.1",
            "https://2130706433",
            "https://0x7f000001",
            "https://10.1",
            "https://100.64.1",
            "http://evil.example.com",
            "evil.example.com/steal",
        ):
            with self.assertRaises(ValueError, msg=f"Expected redirect rejection for {bad!r}"):
                wx.resolve_redirect_base_url(bad, allow_loopback_http=False)
        for non_canon in ("127.1", "0177.0.0.1", "2130706433", "0x7f000001", "10.1", "100.64.1", "fe80::1%eth0"):
            self.assertTrue(wx.is_restricted_redirect_host(non_canon), f"Must restrict {non_canon!r}")
        self.assertFalse(wx.is_restricted_redirect_host("8.8.8.8"))
        self.assertFalse(wx.is_restricted_redirect_host("sz-ilinkai.weixin.qq.com"))

    def test_extract_message_id_skips_proto3_zero(self) -> None:
        # Proto3 default 0 / "0" must be skipped in favor of client_id or content hash
        self.assertEqual(
            wx.extract_message_id({"msg_id": 0, "message_id": "0", "client_id": "cli_real", "seq": 0}),
            "cli_real",
        )
        id_a = wx.extract_message_id({
            "msg_id": 0,
            "message_id": 0,
            "client_id": "",
            "seq": 0,
            "from_user_id": "u1",
            "create_time_ms": 1000,
            "item_list": [{"type": 1, "text_item": {"text": "first"}}],
        })
        id_b = wx.extract_message_id({
            "msg_id": 0,
            "message_id": 0,
            "client_id": "",
            "seq": 0,
            "from_user_id": "u1",
            "create_time_ms": 1001,
            "item_list": [{"type": 1, "text_item": {"text": "second"}}],
        })
        self.assertTrue(id_a.startswith("wx_"))
        self.assertNotEqual(id_a, id_b)

    def test_config_clamping(self) -> None:
        orig_cfg = dict(wx.conn.config)
        try:
            wx.conn.config = {"pollTimeoutSec": 2, "bareApprovalWindowSec": 10}
            self.assertEqual(wx.client.poll_timeout_sec, 5)
            self.assertEqual(wx.client.bare_approval_window_sec, 60)
            wx.conn.config = {"pollTimeoutSec": 999, "bareApprovalWindowSec": 99999}
            self.assertEqual(wx.client.poll_timeout_sec, 60)
            self.assertEqual(wx.client.bare_approval_window_sec, 1800)
            wx.conn.config = {"pollTimeoutSec": "invalid", "bareApprovalWindowSec": None}
            self.assertEqual(wx.client.poll_timeout_sec, 35)
            self.assertEqual(wx.client.bare_approval_window_sec, 300)
        finally:
            wx.conn.config = orig_cfg


class TestWeChatILinkSubprocessCli(unittest.TestCase):
    def setUp(self) -> None:
        self.srv = MockILinkServer()

    def tearDown(self) -> None:
        self.srv.close()

    def _run_cli(self, flag: str, config: Dict[str, Any], extra_env: Optional[Dict[str, str]] = None) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        env["YCP_CONFIG_JSON"] = json.dumps(config)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [sys.executable, str(MAIN_PY), flag],
            capture_output=True,
            text=True,
            env=env,
            timeout=15,
            check=False,
        )

    def test_auth_subprocess_confirmed_flow_and_headers(self) -> None:
        self.srv.qr_status_sequence = [
            {"status": "wait"},
            {"status": "scaned"},
            {"status": "scaned"},  # duplicate scanned must emit status("scanned") only once
            {
                "status": "confirmed",
                "bot_token": "tok_secret_xyz",
                "ilink_bot_id": "bot_claw_01@im.bot",
                "ilink_user_id": "wx_owner_01@im.wechat",
                "baseurl": self.srv.base_url + "/",
            },
        ]
        proc = self._run_cli("--auth", {"baseUrl": self.srv.base_url, "skRouteTag": "route-alpha"})
        self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}")
        events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual([e["event"] for e in events], ["qr", "status", "confirmed"])

        self.assertEqual(events[0]["qrContent"], self.srv.qr_img_content)
        self.assertEqual(events[0]["expiresInSec"], 300)
        self.assertEqual(events[1]["status"], "scanned")

        confirmed = events[2]
        self.assertEqual(confirmed["accountLabel"], "bot_claw_01@im.bot")
        self.assertEqual(confirmed["ownerHint"], {"id": "wx_owner_01@im.wechat", "label": "wx_owner_01@im.wechat"})
        self.assertEqual(
            confirmed["configPatch"],
            {
                "botToken": "tok_secret_xyz",
                "botId": "bot_claw_01@im.bot",
                "ownerUserId": "wx_owner_01@im.wechat",
                "baseUrl": self.srv.base_url,
            },
        )
        self.assertEqual(self.srv.auth_header_violations, [])
        self.assertEqual(self.srv.qr_fetch_calls[0]["headers"].get("skroutetag"), "route-alpha")
        self.assertEqual(self.srv.qr_status_calls[0]["headers"].get("skroutetag"), "route-alpha")
        self.assertEqual(self.srv.qr_status_calls[0]["query"].get("qrcode"), [self.srv.qr_code])

    def test_auth_subprocess_rejects_invalid_returned_baseurl_and_falls_back(self) -> None:
        self.srv.qr_status_sequence = [
            {
                "status": "confirmed",
                "bot_token": "tok_fallback",
                "ilink_bot_id": "bot_02",
                "ilink_user_id": "owner_02",
                "baseurl": "http://evil.example.com/steal",
            }
        ]
        proc = self._run_cli("--auth", {"baseUrl": self.srv.base_url})
        self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}")
        events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(events[-1]["event"], "confirmed")
        self.assertEqual(events[-1]["configPatch"]["baseUrl"], self.srv.base_url)

    def test_auth_subprocess_omits_empty_bot_and_owner_ids(self) -> None:
        self.srv.qr_status_sequence = [
            {
                "status": "confirmed",
                "bot_token": "tok_reauth_only",
                "ilink_bot_id": "",
                "ilink_user_id": "",
            }
        ]
        proc = self._run_cli("--auth", {"baseUrl": self.srv.base_url})
        self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}")
        events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(events[-1]["event"], "confirmed")
        patch_obj = events[-1]["configPatch"]
        self.assertEqual(patch_obj, {"botToken": "tok_reauth_only", "baseUrl": self.srv.base_url})
        self.assertNotIn("botId", patch_obj)
        self.assertNotIn("ownerUserId", patch_obj)

    def test_auth_subprocess_expired_refreshes_up_to_limit(self) -> None:
        self.srv.qr_status_sequence = [
            {"status": "wait"},
            {"status": "expired"},
            {"status": "expired"},
            {"status": "expired"},
        ]
        proc = self._run_cli("--auth", {"baseUrl": self.srv.base_url})
        self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}")
        events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual([e["event"] for e in events], ["qr", "qr", "qr", "expired"])
        self.assertEqual(len(self.srv.qr_fetch_calls), 3)
        self.assertEqual(events[0]["qrContent"], self.srv.qr_img_content)
        self.assertIn("refresh=2", events[1]["qrContent"])
        self.assertIn("refresh=3", events[2]["qrContent"])

    def test_auth_subprocess_scaned_but_redirect_switches_host(self) -> None:
        redirect_srv = MockILinkServer()
        try:
            self.srv.qr_status_sequence = [
                {"status": "wait"},
                {"status": "scaned_but_redirect", "redirect_host": f"127.0.0.1:{redirect_srv.port}"},
            ]
            redirect_srv.qr_status_sequence = [
                {"status": "scaned"},
                {
                    "status": "confirmed",
                    "bot_token": "tok_redirected_ok",
                    "ilink_bot_id": "bot_idc@im.bot",
                    "ilink_user_id": "wx_idc_owner@im.wechat",
                },
            ]
            proc = self._run_cli("--auth", {"baseUrl": self.srv.base_url})
            self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}")
            events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
            self.assertEqual([e["event"] for e in events], ["qr", "status", "confirmed"])
            self.assertEqual(events[1]["status"], "scanned")
            confirmed = events[2]
            self.assertEqual(confirmed["configPatch"]["botToken"], "tok_redirected_ok")
            # When server omits `baseurl`, connector preserves the redirected IDC origin.
            self.assertEqual(confirmed["configPatch"]["baseUrl"], redirect_srv.base_url)
            self.assertEqual(len(self.srv.qr_status_calls), 2)
            self.assertEqual(len(redirect_srv.qr_status_calls), 2)
            self.assertEqual(redirect_srv.qr_status_calls[0]["query"].get("qrcode"), [self.srv.qr_code])
            self.assertEqual(self.srv.auth_header_violations, [])
            self.assertEqual(redirect_srv.auth_header_violations, [])
        finally:
            redirect_srv.close()

    def test_auth_subprocess_need_verifycode_retry_and_confirm(self) -> None:
        self.srv.qr_status_sequence = [
            {"status": "scaned"},
            {"status": "need_verifycode"},
            {"status": "need_verifycode"},  # wrong first code triggers mismatch prompt
            {"status": "scaned"},           # code accepted -> transitions back to scanned and clears verify_code
            {
                "status": "confirmed",
                "bot_token": "tok_verified_8888",
                "ilink_bot_id": "bot_vc@im.bot",
                "ilink_user_id": "wx_vc@im.wechat",
            },
        ]
        env = dict(os.environ)
        env["YCP_CONFIG_JSON"] = json.dumps({"baseUrl": self.srv.base_url})
        env["PYTHONUNBUFFERED"] = "1"
        proc = subprocess.Popen(
            [sys.executable, str(MAIN_PY), "--auth"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        assert proc.stdin and proc.stdout
        events: List[Dict[str, Any]] = []
        submitted = 0
        try:
            for line in proc.stdout:
                line = line.strip()
                if not line:
                    continue
                ev = json.loads(line)
                events.append(ev)
                if ev.get("event") == "input_required":
                    submitted += 1
                    # 1st: wrong code -> 2nd: blank whitespace (must re-prompt locally, NEVER re-send 1111!) -> 3rd: right code
                    code = "1111" if submitted == 1 else ("   " if submitted == 2 else "8888")
                    proc.stdin.write(json.dumps({"action": "submit", "input": {"verifyCode": code}}) + "\n")
                    proc.stdin.flush()
                elif ev.get("event") in ("confirmed", "expired", "cancelled", "error"):
                    break
            proc.wait(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            proc.stdin.close()
            proc.stdout.close()
            stderr_text = proc.stderr.read() if proc.stderr else ""
            if proc.stderr:
                proc.stderr.close()

        self.assertEqual(proc.returncode, 0, f"stderr={stderr_text}")
        self.assertEqual(
            [e["event"] for e in events],
            ["qr", "status", "input_required", "status", "input_required", "input_required", "status", "status", "confirmed"],
        )
        self.assertEqual(events[1]["status"], "scanned")
        self.assertIn("Enter the verification number", events[2]["prompt"])
        self.assertEqual(events[3]["status"], "working")
        self.assertIn("did not match", events[4]["prompt"])
        self.assertIn("cannot be empty", events[5]["prompt"])
        self.assertEqual(events[6]["status"], "working")
        self.assertEqual(events[7]["status"], "scanned")
        self.assertEqual(events[8]["configPatch"]["botToken"], "tok_verified_8888")

        # Verify query params carried submitted verify_code (1111 once, NEVER re-sent on blank submit!) and cleared after scaned.
        self.assertEqual(len(self.srv.qr_status_calls), 5)
        self.assertIsNone(self.srv.qr_status_calls[0]["query"].get("verify_code"))
        self.assertEqual(self.srv.qr_status_calls[2]["query"].get("verify_code"), ["1111"])
        self.assertEqual(self.srv.qr_status_calls[3]["query"].get("verify_code"), ["8888"])
        self.assertIsNone(self.srv.qr_status_calls[4]["query"].get("verify_code"))

    def test_auth_subprocess_verify_code_blocked_and_binded_redirect(self) -> None:
        self.srv.qr_status_sequence = [
            {"status": "verify_code_blocked"},
            {"status": "binded_redirect"},
        ]
        proc = self._run_cli("--auth", {"baseUrl": self.srv.base_url})
        self.assertEqual(proc.returncode, 1, f"stderr={proc.stderr}")
        events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual([e["event"] for e in events], ["qr", "qr", "error"])
        self.assertIn("refresh=2", events[1]["qrContent"])
        self.assertIn("already connected", events[2]["message"])

    def test_check_config_valid_and_expired(self) -> None:
        self.srv.updates_responses = [{"ret": 0, "msgs": [], "get_updates_buf": "buf_0"}]
        ok_proc = self._run_cli(
            "--check-config",
            {"baseUrl": self.srv.base_url, "botToken": "tok_valid_123", "skRouteTag": "tag-1"},
        )
        self.assertEqual(ok_proc.returncode, 0, f"stdout={ok_proc.stdout} stderr={ok_proc.stderr}")
        ok_data = json.loads(ok_proc.stdout.strip())
        self.assertTrue(ok_data["ok"])

        # Verify authenticated iLink headers on getupdates
        hdrs = self.srv.updates_calls[-1]["headers"]
        self.assertEqual(hdrs.get("authorizationtype"), "ilink_bot_token")
        self.assertEqual(hdrs.get("authorization"), "Bearer tok_valid_123")
        self.assertEqual(hdrs.get("ilink-app-id"), "bot")
        self.assertEqual(hdrs.get("ilink-app-clientversion"), "132106")
        self.assertEqual(hdrs.get("skroutetag"), "tag-1")
        uin_decoded = base64.b64decode(hdrs["x-wechat-uin"]).decode("ascii")
        self.assertTrue(uin_decoded.isdigit())

        # Expired (-14)
        self.srv.updates_responses = [{"errcode": -14, "errmsg": "session expired"}]
        exp_proc = self._run_cli("--check-config", {"baseUrl": self.srv.base_url, "botToken": "tok_expired_secret"})
        self.assertEqual(exp_proc.returncode, 1)
        exp_data = json.loads(exp_proc.stdout.strip())
        self.assertFalse(exp_data["ok"])
        self.assertIn("-14", exp_data["error"])
        self.assertNotIn("tok_expired_secret", exp_proc.stdout)

        # HTTP 401
        self.srv.updates_override_status = 401
        unauth_proc = self._run_cli("--check-config", {"baseUrl": self.srv.base_url, "botToken": "tok_bad"})
        self.assertEqual(unauth_proc.returncode, 1)
        self.assertFalse(json.loads(unauth_proc.stdout.strip())["ok"])

        # HTTP 403
        self.srv.updates_override_status = 403
        forb_proc = self._run_cli("--check-config", {"baseUrl": self.srv.base_url, "botToken": "tok_forb"})
        self.assertEqual(forb_proc.returncode, 1)
        forb_data = json.loads(forb_proc.stdout.strip())
        self.assertFalse(forb_data["ok"])
        self.assertIn("403", forb_data["error"])
        self.assertNotIn("tok_forb", forb_proc.stdout)

        # Slow idle long-poll read timeout -> valid credentials accepted (exit 0)
        self.srv.updates_override_status = None
        self.srv.updates_delay_sec = 0.8
        slow_proc = self._run_cli(
            "--check-config",
            {"baseUrl": self.srv.base_url, "botToken": "tok_longpoll_ok"},
            extra_env={"WECHAT_ILINK_CHECK_CONFIG_TIMEOUT_SEC": "0.2"},
        )
        self.srv.updates_delay_sec = 0.0
        self.assertEqual(slow_proc.returncode, 0, f"stdout={slow_proc.stdout} stderr={slow_proc.stderr}")
        slow_data = json.loads(slow_proc.stdout.strip())
        self.assertTrue(slow_data["ok"])
        self.assertIn("long-poll connected", slow_data["detail"])

        # Unreachable endpoint (URLError) -> exit 1
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind(("127.0.0.1", 0))
        closed_port = sock.getsockname()[1]
        sock.close()
        unreach_proc = self._run_cli(
            "--check-config",
            {"baseUrl": f"http://127.0.0.1:{closed_port}", "botToken": "tok_unreach_secret"},
        )
        self.assertEqual(unreach_proc.returncode, 1)
        unreach_data = json.loads(unreach_proc.stdout.strip())
        self.assertFalse(unreach_data["ok"])
        self.assertNotIn("tok_unreach_secret", unreach_proc.stdout)

        # Missing token
        missing_proc = self._run_cli("--check-config", {"baseUrl": self.srv.base_url})
        self.assertEqual(missing_proc.returncode, 1)
        self.assertFalse(json.loads(missing_proc.stdout.strip())["ok"])


class TestWeChatILinkRuntimeE2E(unittest.TestCase):
    def setUp(self) -> None:
        self.srv = MockILinkServer()
        self.orig_config = dict(wx.conn.config)
        self.orig_bindings = list(wx.conn.bindings)
        self.kv_store: Dict[str, str] = {}
        wx.state.reset()
        wx.client.clear_typing_tickets()
        wx.conn.config = {
            "botToken": "tok_runtime_secret",
            "botId": "bot_self@im.bot",
            "ownerUserId": "owner_alice@im.wechat",
            "baseUrl": self.srv.base_url,
            "skRouteTag": "route-test",
            "sendTyping": True,
            "pollTimeoutSec": 5,
            "bareApprovalWindowSec": 300,
        }
        wx.conn.bindings = [
            {
                "bindingId": "bind_1",
                "botId": "bot_yi_1",
                "botName": "Yi Assistant",
                "enabled": True,
                "scopes": ["inbox:write", "outbox:write", "interactions:resolve", "kv:access"],
            }
        ]

    def tearDown(self) -> None:
        wx.conn.config = self.orig_config
        wx.conn.bindings = self.orig_bindings
        wx.state.reset()
        wx.client.clear_typing_tickets()
        self.srv.close()

    def _patch_ycp(self, *, pushed: List[Dict[str, Any]], statuses: List[Any], resolve_side_effect: Any = None):
        async def fake_kv_get(key: str) -> Optional[str]:
            return self.kv_store.get(key)

        async def fake_kv_set(key: str, value: Optional[str]) -> None:
            if value is None:
                self.kv_store.pop(key, None)
            else:
                self.kv_store[key] = value

        async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
            pushed.append(kwargs)
            return {"results": [{"status": "accepted"}]}

        async def fake_report_status(state: str = "ok", detail: str = "", metrics: Any = None) -> None:
            statuses.append((state, detail))

        return (
            patch.object(wx.conn, "kv_get", new=AsyncMock(side_effect=fake_kv_get)),
            patch.object(wx.conn, "kv_set", new=AsyncMock(side_effect=fake_kv_set)),
            patch.object(wx.conn, "push_event", new=AsyncMock(side_effect=fake_push_event)),
            patch.object(wx.conn, "report_status", new=AsyncMock(side_effect=fake_report_status)),
            patch.object(
                wx.conn,
                "resolve_interaction",
                new=AsyncMock(side_effect=resolve_side_effect or (lambda **kw: {"status": "resolved"})),
            ),
        )

    def test_redirect_rejected_without_leaking_token(self) -> None:
        self.srv.updates_redirect = True
        with self.assertRaises(wx.ILinkHttpError) as ctx:
            wx.client.get_updates_sync("")
        self.assertEqual(ctx.exception.status_code, 302)
        self.assertEqual(self.srv.redirect_target_hits, [])

    def test_getupdates_ingestion_attachments_dedupe_and_outbox_context_token(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            p1, p2, p3, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)

            self.srv.updates_responses = [
                {
                    "ret": 0,
                    "get_updates_buf": "cursor_1",
                    "msgs": [
                        # Bot outbound echo -> must be skipped
                        {
                            "msg_id": "m_echo",
                            "from_user_id": "owner_alice@im.wechat",
                            "message_type": 2,
                            "item_list": [{"type": 1, "text_item": {"text": "echo"}}],
                        },
                        # Own botId echo -> must be skipped
                        {
                            "msg_id": "m_self",
                            "from_user_id": "bot_self@im.bot",
                            "message_type": 1,
                            "item_list": [{"type": 1, "text_item": {"text": "self"}}],
                        },
                        # Text + image + file + voice + video inbound message
                        {
                            "msg_id": "m_001",
                            "client_id": "cli_001",
                            "from_user_id": "owner_alice@im.wechat",
                            "to_user_id": "bot_self@im.bot",
                            "create_time_ms": 1730000000000,
                            "message_type": 1,
                            "context_token": "ctx_alice_v1",
                            "item_list": [
                                {"type": 1, "text_item": {"text": "Please review these"}},
                                {"type": 2, "image_item": {"mid_size": 20480, "thumb_width": 800, "thumb_height": 600}},
                                {"type": 3, "voice_item": {"playtime": 4200, "text": "quick note"}},
                                {"type": 4, "file_item": {"file_name": "budget.xlsx", "len": "4096"}},
                                {"type": 5, "video_item": {"play_length": 15, "video_size": 512000}},
                            ],
                        },
                    ],
                },
                {
                    "ret": 0,
                    "get_updates_buf": "cursor_2",
                    "msgs": [
                        # Duplicate msg_id -> must be deduplicated
                        {
                            "msg_id": "m_001",
                            "from_user_id": "owner_alice@im.wechat",
                            "message_type": 1,
                            "context_token": "ctx_alice_v2",
                            "item_list": [{"type": 1, "text_item": {"text": "dup"}}],
                        },
                    ],
                },
            ]

            with p1, p2, p3, p4, p5:
                stop_ev = asyncio.Event()
                await wx.ilink_poll_loop(stop_event=stop_ev, max_cycles=2)

                self.assertEqual(len(pushed), 1)
                ev = pushed[0]
                self.assertEqual(ev["event_id"], "m_001")
                self.assertEqual(ev["thread_id"], "wechat:owner_alice@im.wechat")
                self.assertEqual(ev["channel_id"], "owner_alice@im.wechat")
                self.assertEqual(ev["channel_type"], "dm")
                self.assertEqual(ev["sender_role"], "owner")
                self.assertTrue(ev["addressed"])
                self.assertIn("Please review these", ev["text"])
                self.assertIn("[Image attachment]", ev["text"])
                self.assertIn("[Voice attachment: quick note]", ev["text"])
                self.assertIn("[File attachment: budget.xlsx]", ev["text"])
                self.assertIn("[Video attachment]", ev["text"])
                summary = ev["meta"]["attachmentsSummary"]
                self.assertEqual([a["type"] for a in summary], ["image", "voice", "file", "video"])
                self.assertEqual(summary[2]["name"], "budget.xlsx")
                self.assertNotIn("context_token", json.dumps(ev["meta"]))

                # Cursor advanced and persisted; newest context_token updated even on duplicate msg
                self.assertEqual(self.kv_store[wx.KV_UPDATES_BUF], "cursor_2")
                self.assertEqual(wx.state.get_context_token("owner_alice@im.wechat"), "ctx_alice_v2")

                # Verify two getupdates requests had fresh distinct valid X-WECHAT-UIN values
                self.assertEqual(len(self.srv.updates_calls), 2)
                self.assertEqual(self.srv.updates_calls[0]["body"]["get_updates_buf"], "")
                self.assertEqual(self.srv.updates_calls[1]["body"]["get_updates_buf"], "cursor_1")
                uin_0 = self.srv.updates_calls[0]["headers"].get("x-wechat-uin")
                uin_1 = self.srv.updates_calls[1]["headers"].get("x-wechat-uin")
                self.assertTrue(uin_0 and uin_1)
                self.assertTrue(base64.b64decode(uin_0).decode("ascii").isdigit())
                self.assertTrue(base64.b64decode(uin_1).decode("ascii").isdigit())
                self.assertNotEqual(uin_0, uin_1)

                # Outbox reply echoes context_token, fetches & caches typing_ticket via getconfig,
                # and calls sendtyping best-effort (even if sendtyping fails!)
                self.srv.typing_fail = True
                ext_id = await wx.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"threadId": "wechat:owner_alice@im.wechat"},
                    "payload": {"text": "A" * 4500},
                })
                self.assertTrue(ext_id.startswith("wxmsg_yi_"))
                self.assertEqual(len(self.srv.getconfig_calls), 1)
                self.assertEqual(self.srv.getconfig_calls[0]["body"]["ilink_user_id"], "owner_alice@im.wechat")
                self.assertEqual(self.srv.getconfig_calls[0]["body"]["context_token"], "ctx_alice_v2")
                self.assertEqual(len(self.srv.typing_calls), 1)
                self.assertEqual(self.srv.typing_calls[0]["body"]["typing_ticket"], "ticket_mock_001")
                self.assertEqual(self.srv.typing_calls[0]["body"]["status"], 1)
                self.assertEqual(len(self.srv.send_calls), 2)  # chunked > 4000 chars
                first_msg = self.srv.send_calls[0]["body"]["msg"]
                self.assertEqual(first_msg["to_user_id"], "owner_alice@im.wechat")
                self.assertEqual(first_msg["message_type"], 2)
                self.assertEqual(first_msg["message_state"], 2)
                self.assertEqual(first_msg["context_token"], "ctx_alice_v2")
                self.assertEqual(first_msg["item_list"][0]["type"], 1)
                self.assertEqual(len(first_msg["item_list"][0]["text_item"]["text"]), 4000)
                self.assertEqual(len(self.srv.send_calls[1]["body"]["msg"]["item_list"][0]["text_item"]["text"]), 500)

                # Second reply to same user reuses cached typing_ticket without extra getconfig call
                self.srv.typing_fail = False
                await wx.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {"text": "second reply"},
                })
                self.assertEqual(len(self.srv.getconfig_calls), 1)
                self.assertEqual(len(self.srv.typing_calls), 2)

                # When getconfig returns no typing_ticket, skip /ilink/bot/sendtyping cleanly
                wx.client.clear_typing_tickets()
                self.srv.typing_ticket_value = ""
                typing_before = len(self.srv.typing_calls)
                await wx.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {"text": "no ticket reply"},
                })
                self.assertEqual(len(self.srv.typing_calls), typing_before)
                self.srv.typing_ticket_value = "ticket_mock_001"

                # Missing context_token raises permanent OutboxError (never infinite retry)
                with self.assertRaises(OutboxError) as err_ctx:
                    await wx.handle_outbox({
                        "action": "send",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "unknown_bob@im.wechat"},
                        "payload": {"text": "hi"},
                    })
                self.assertEqual(err_ctx.exception.disposition, "permanent")

                # Rate limit 429 -> retryable OutboxError with retry_after_sec
                self.srv.send_override_status = 429
                self.srv.send_override_headers = {"Retry-After": "9"}
                with self.assertRaises(OutboxError) as rate_ctx:
                    await wx.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "owner_alice@im.wechat"},
                        "payload": {"text": "retry me"},
                    })
                self.assertEqual(rate_ctx.exception.disposition, "retryable")
                self.assertEqual(rate_ctx.exception.retry_after_sec, 9)

                # HTTP 503 -> retryable OutboxError and redacts secrets
                self.srv.send_override_status = 503
                self.srv.send_override_headers = {}
                self.srv.send_override_body = {"errmsg": "leak tok_runtime_secret ctx_alice_v2"}
                with self.assertRaises(OutboxError) as err503_ctx:
                    await wx.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "owner_alice@im.wechat"},
                        "payload": {"text": "retry 503"},
                    })
                self.assertEqual(err503_ctx.exception.disposition, "retryable")
                self.assertNotIn("tok_runtime_secret", str(err503_ctx.exception))
                self.assertNotIn("ctx_alice_v2", str(err503_ctx.exception))

                # Non-(-14) ILinkApiError -> retryable OutboxError and redacts secrets
                self.srv.send_override_status = None
                self.srv.send_override_body = {"errcode": -1, "errmsg": "bad tok_runtime_secret ctx_alice_v2"}
                with self.assertRaises(OutboxError) as api_ctx:
                    await wx.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "owner_alice@im.wechat"},
                        "payload": {"text": "retry api"},
                    })
                self.assertEqual(api_ctx.exception.disposition, "retryable")
                self.assertNotIn("tok_runtime_secret", str(api_ctx.exception))
                self.assertNotIn("ctx_alice_v2", str(api_ctx.exception))

                # Session expired -14 during sendmessage -> permanent OutboxError & error status
                self.srv.send_override_status = None
                self.srv.send_override_body = {"errcode": -14, "errmsg": "expired"}
                with self.assertRaises(OutboxError) as exp_ctx:
                    await wx.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "owner_alice@im.wechat"},
                        "payload": {"text": "expired"},
                    })
                self.assertEqual(exp_ctx.exception.disposition, "permanent")
                self.assertTrue(wx.state.session_expired)
                self.assertEqual(statuses[-1][0], "error")

                # Subsequent outbox call short-circuits immediately with zero HTTP calls
                sends_before = len(self.srv.send_calls)
                with self.assertRaises(OutboxError) as short_ctx:
                    await wx.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "owner_alice@im.wechat"},
                        "payload": {"text": "must short-circuit"},
                    })
                self.assertEqual(short_ctx.exception.disposition, "permanent")
                self.assertEqual(len(self.srv.send_calls), sends_before)

        asyncio.run(_run())

    def test_plain_text_approval_all_edge_cases(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            resolve_calls: List[Dict[str, Any]] = []
            next_resolve_status = {"status": "resolved"}

            async def fake_resolve(**kwargs: Any) -> Dict[str, Any]:
                resolve_calls.append(kwargs)
                return dict(next_resolve_status)

            p1, p2, p3, p4, p5 = self._patch_ycp(
                pushed=pushed,
                statuses=statuses,
                resolve_side_effect=fake_resolve,
            )

            with p1, p2, p3, p4, p5:
                await wx.state.record_context_token("owner_alice@im.wechat", "ctx_alice")
                wx.state.kv_loaded = True
                now = time.time()

                # 1. Bare "1" with unique recent standard confirmation -> decision="allow_once", option_id=None
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {},  # falls back to ownerUserId
                    "payload": {
                        "text": (
                            "[int_std01] Run shell command\n"
                            "Allow running `pytest`?\n"
                            "Options:\n"
                            "  1. Approve (allow_once)\n"
                            "  2. Always allow (allow_always)\n"
                            "  3. Reject (reject)"
                        ),
                        "meta": {"interactionId": "int_std01"},
                    },
                })
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_std",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "1"}}],
                    },
                    now=now + 10,
                )
                self.assertEqual(len(pushed), 0)
                self.assertEqual(len(resolve_calls), 1)
                self.assertEqual(resolve_calls[-1]["interaction_id"], "int_std01")
                self.assertEqual(resolve_calls[-1]["bot_id"], "bot_yi_1")
                self.assertEqual(resolve_calls[-1]["decision"], "allow_once")
                self.assertIsNone(resolve_calls[-1].get("option_id"))
                self.assertIsNone(wx.state.get_pending_confirmation("int_std01"))
                self.assertIn("Confirmed [int_std01]", self.srv.send_calls[-1]["body"]["msg"]["item_list"][0]["text_item"]["text"])

                # 2. Bare "1" with unique recent CUSTOM option -> decision="option", option_id="opt_restart"
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": (
                            "[int_cust01] Deploy strategy\n"
                            "Pick action\n"
                            "Options:\n"
                            "  1. Restart worker (opt_restart)\n"
                            "  2. Rollback release (opt_rollback)"
                        ),
                        "meta": {"interactionId": "int_cust01"},
                    },
                })
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_cust",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "1"}}],
                    },
                    now=now + 20,
                )
                self.assertEqual(len(pushed), 0)
                self.assertEqual(resolve_calls[-1]["interaction_id"], "int_cust01")
                self.assertEqual(resolve_calls[-1]["decision"], "option")
                self.assertEqual(resolve_calls[-1]["option_id"], "opt_restart")

                # 3. Bare Chinese approval keyword ("\u540c\u610f") -> resolves allow_once
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": "[int_cn01] Confirm send\nSend email?\nOptions:\n  1. Approve (allow_once)\n  2. Reject (reject)",
                        "meta": {"interactionId": "int_cn01"},
                    },
                })
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_cn",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "\u540c\u610f"}}],
                    },
                    now=now + 30,
                )
                self.assertEqual(len(pushed), 0)
                self.assertEqual(resolve_calls[-1]["interaction_id"], "int_cn01")
                self.assertEqual(resolve_calls[-1]["decision"], "allow_once")

                # 4. Bare "1" when 2 confirmations are pending -> NOT intercepted, forwarded to inbox/push!
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": "[int_dup1] Action A\nDetails A\nOptions:\n  1. Approve (allow_once)\n  2. Reject (reject)",
                        "meta": {"interactionId": "int_dup1"},
                    },
                })
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": "[int_dup2] Action B\nDetails B\nOptions:\n  1. Approve (allow_once)\n  2. Reject (reject)",
                        "meta": {"interactionId": "int_dup2"},
                    },
                })
                before_resolves = len(resolve_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_ambig",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "1"}}],
                    },
                    now=now + 40,
                )
                self.assertEqual(len(resolve_calls), before_resolves)
                self.assertEqual(len(pushed), 1)
                self.assertEqual(pushed[-1]["text"], "1")

                # Clean up one of them via explicit code `[int_dup2] reject`
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_explicit_dup2",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "[int_dup2] reject"}}],
                    },
                    now=now + 45,
                )
                self.assertEqual(resolve_calls[-1]["interaction_id"], "int_dup2")
                self.assertEqual(resolve_calls[-1]["decision"], "reject")
                self.assertEqual(len(pushed), 1)

                # 5. Bare "1" when single pending confirmation is OUTSIDE bareApprovalWindowSec (> 300s) -> forwarded!
                before_resolves = len(resolve_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_expired_win",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "1"}}],
                    },
                    now=now + 400,
                )
                self.assertEqual(len(resolve_calls), before_resolves)
                self.assertEqual(len(pushed), 2)
                self.assertEqual(pushed[-1]["text"], "1")

                # 6. Bare "1" when confirmation already handled in Desktop App -> removed from pending AND passed to inbox/push!
                next_resolve_status = {"status": "already_handled"}
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_already_app",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "1"}}],
                    },
                    now=now + 50,
                )
                self.assertEqual(resolve_calls[-1]["interaction_id"], "int_dup1")
                self.assertIsNone(wx.state.get_pending_confirmation("int_dup1"))
                self.assertEqual(len(pushed), 3)
                self.assertEqual(pushed[-1]["text"], "1")

                # 7. Explicit "int_abc123 1" when already handled/expired -> replies with status notice AND NOT pushed!
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": "[int_abc123] Deploy prod\nProceed?\nOptions:\n  1. Approve (allow_once)\n  2. Reject (reject)",
                        "meta": {"interactionId": "int_abc123"},
                    },
                })
                sends_before = len(self.srv.send_calls)
                next_resolve_status = {"status": "expired"}
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_explicit_expired",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "int_abc123 1"}}],
                    },
                    now=now + 60,
                )
                # Must NOT push stale explicit command code to inbox/push
                self.assertEqual(len(pushed), 3)
                self.assertEqual(len(self.srv.send_calls), sends_before + 1)
                reply_txt = self.srv.send_calls[-1]["body"]["msg"]["item_list"][0]["text_item"]["text"]
                self.assertIn("int_abc123", reply_txt)
                self.assertIn("expired", reply_txt.lower())
                self.assertIsNone(wx.state.get_pending_confirmation("int_abc123"))

                # Repeating explicit "int_abc123 1" after eviction STILL replies status notice & never pushes!
                sends_before = len(self.srv.send_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_explicit_repeat",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "int_abc123 1"}}],
                    },
                    now=now + 70,
                )
                self.assertEqual(len(pushed), 3)
                self.assertEqual(len(self.srv.send_calls), sends_before + 1)
                reply_txt2 = self.srv.send_calls[-1]["body"]["msg"]["item_list"][0]["text_item"]["text"]
                self.assertIn("already handled or expired", reply_txt2.lower())

                # 8. Explicit custom option (`int_cust02 1`), `always`, `forbidden`, and out-of-range bare digit
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": (
                            "[int_cust02] Restart service\n"
                            "Choose action\n"
                            "Options:\n"
                            "  1. Restart now (opt_a)\n"
                            "  2. Cancel (reject)"
                        ),
                        "meta": {"interactionId": "int_cust02"},
                    },
                })
                # Bare out-of-range digit "9" passes through to inbox/push
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_oor",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "9"}}],
                    },
                    now=now + 75,
                )
                self.assertEqual(len(pushed), 4)
                self.assertEqual(pushed[-1]["text"], "9")

                # Explicit forbidden keeps pending intact and never forwards to inbox/push
                next_resolve_status = {"status": "forbidden"}
                sends_before = len(self.srv.send_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_explicit_forb",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "int_cust02 1"}}],
                    },
                    now=now + 78,
                )
                self.assertEqual(len(pushed), 4)
                self.assertIsNotNone(wx.state.get_pending_confirmation("int_cust02"))
                self.assertEqual(len(self.srv.send_calls), sends_before + 1)
                self.assertIn("not authorized", self.srv.send_calls[-1]["body"]["msg"]["item_list"][0]["text_item"]["text"].lower())

                # Explicit custom option resolved cleanly
                next_resolve_status = {"status": "resolved"}
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_explicit_cust",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "int_cust02 1"}}],
                    },
                    now=now + 80,
                )
                self.assertEqual(len(pushed), 4)
                self.assertEqual(resolve_calls[-1]["interaction_id"], "int_cust02")
                self.assertEqual(resolve_calls[-1]["decision"], "option")
                self.assertEqual(resolve_calls[-1]["option_id"], "opt_a")

                # Explicit `always` maps to decision="allow_always", option_id=None
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": "[int_alw01] Policy\nAllow always?\nOptions:\n  1. Approve (allow_once)\n  2. Always allow (allow_always)\n  3. Reject (reject)",
                        "meta": {"interactionId": "int_alw01"},
                    },
                })
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_explicit_always",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "int_alw01 always"}}],
                    },
                    now=now + 85,
                )
                self.assertEqual(len(pushed), 4)
                self.assertEqual(resolve_calls[-1]["interaction_id"], "int_alw01")
                self.assertEqual(resolve_calls[-1]["decision"], "allow_always")
                self.assertEqual(resolve_calls[-1]["actor_role"], "owner")
                self.assertIsNone(resolve_calls[-1].get("option_id"))

                # 9. Anti-misclick keyword guard: keywords NOT offered by card must NOT match!
                # (a) Bare "ok" on custom-option card -> forwarded to inbox/push
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": (
                            "[int_custom_kw] Choose strategy\n"
                            "Pick option\n"
                            "Options:\n"
                            "  1. Canary deploy (opt_canary)\n"
                            "  2. Full rollout (opt_full)"
                        ),
                        "meta": {"interactionId": "int_custom_kw"},
                    },
                })
                before_resolves = len(resolve_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_ok_custom",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "ok"}}],
                    },
                    now=now + 90,
                )
                self.assertEqual(len(resolve_calls), before_resolves)
                self.assertEqual(pushed[-1]["text"], "ok")
                await wx.state.remove_pending_confirmation("int_custom_kw")

                # (b) Bare "no" on task_ready card (only offers allow_once) -> forwarded to inbox/push
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": (
                            "[int_ready01] Refactor auth\n"
                            "Ready for your review\n"
                            "Options:\n"
                            "  1. Mark done (allow_once)"
                        ),
                        "meta": {"interactionId": "int_ready01"},
                    },
                })
                before_resolves = len(resolve_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_no_ready",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "no"}}],
                    },
                    now=now + 92,
                )
                self.assertEqual(len(resolve_calls), before_resolves)
                self.assertEqual(pushed[-1]["text"], "no")
                await wx.state.remove_pending_confirmation("int_ready01")

                # (c) Bare "always" & explicit "int_noalw always" on card without allow_always
                await wx.handle_outbox({
                    "action": "notify",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": (
                            "[int_noalw] Sensitive op\n"
                            "Proceed?\n"
                            "Options:\n"
                            "  1. Approve (allow_once)\n"
                            "  2. Reject (reject)"
                        ),
                        "meta": {"interactionId": "int_noalw"},
                    },
                })
                before_resolves = len(resolve_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_bare_always_disallowed",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "always"}}],
                    },
                    now=now + 94,
                )
                self.assertEqual(len(resolve_calls), before_resolves)
                self.assertEqual(pushed[-1]["text"], "always")

                # Explicit "int_noalw always" replies invalid option notice & does NOT push to inbox
                pushed_before = len(pushed)
                sends_before = len(self.srv.send_calls)
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_exp_always_disallowed",
                        "from_user_id": "owner_alice@im.wechat",
                        "context_token": "ctx_alice",
                        "item_list": [{"type": 1, "text_item": {"text": "int_noalw always"}}],
                    },
                    now=now + 95,
                )
                self.assertEqual(len(resolve_calls), before_resolves)
                self.assertEqual(len(pushed), pushed_before)
                self.assertEqual(len(self.srv.send_calls), sends_before + 1)
                self.assertIn("invalid option", self.srv.send_calls[-1]["body"]["msg"]["item_list"][0]["text_item"]["text"].lower())

                # 10. Non-owner sender passes actor_role="user" (never hardcoded "owner")
                await wx.state.record_context_token("guest_bob@im.wechat", "ctx_bob")
                await wx.handle_inbound_message(
                    {
                        "msg_id": "m_guest_explicit",
                        "from_user_id": "guest_bob@im.wechat",
                        "context_token": "ctx_bob",
                        "item_list": [{"type": 1, "text_item": {"text": "int_noalw 1"}}],
                    },
                    now=now + 96,
                )
                self.assertEqual(resolve_calls[-1]["actor_id"], "guest_bob@im.wechat")
                self.assertEqual(resolve_calls[-1]["actor_role"], "user")

                # 11. Ordinary action="reply" starting with [int_...] must NOT register a phantom confirmation
                await wx.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                    "target": {"channelId": "owner_alice@im.wechat"},
                    "payload": {
                        "text": "[int_phantom99] Just quoting a code in a normal reply\nOptions:\n  1. Approve (allow_once)",
                        "meta": {},
                    },
                })
                self.assertIsNone(wx.state.get_pending_confirmation("int_phantom99"))

        asyncio.run(_run())

    def test_session_expiry_minus_14_stops_polling_and_reports_error(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            p1, p2, p3, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)

            self.srv.updates_responses = [
                {"errcode": -14, "errmsg": "session expired"},
                {"ret": 0, "msgs": []},  # must NEVER be fetched
            ]

            with p1, p2, p3, p4, p5:
                stop_ev = asyncio.Event()
                await asyncio.wait_for(wx.ilink_poll_loop(stop_event=stop_ev), timeout=5.0)

            self.assertTrue(wx.state.session_expired)
            self.assertEqual(len(self.srv.updates_calls), 1)
            self.assertEqual(statuses[-1][0], "error")
            self.assertIn("-14", statuses[-1][1])

        asyncio.run(_run())

    def test_mcp_tools_session_status_and_send_text(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            p1, p2, p3, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)

            with p1, p2, p3, p4, p5:
                wx.state.kv_loaded = True
                await wx.state.record_context_token("owner_alice@im.wechat", "super_secret_ctx_tok")

                status = await wx.mcp_wechat_session_status({})
                self.assertTrue(status["connected"])
                self.assertFalse(status["sessionExpired"])
                self.assertEqual(status["botId"], "bot_self@im.bot")
                self.assertEqual(status["ownerUserId"], "owner_alice@im.wechat")
                self.assertEqual(len(status["activeUsers"]), 1)
                self.assertEqual(status["activeUsers"][0]["userId"], "owner_alice@im.wechat")
                self.assertIsInstance(status["activeUsers"][0]["updatedAt"], int)

                # Must never expose botToken or context_token
                serialized = json.dumps(status)
                self.assertNotIn("tok_runtime_secret", serialized)
                self.assertNotIn("super_secret_ctx_tok", serialized)

                # Send text succeeds when context_token cached
                sent = await wx.mcp_wechat_send_text({"text": "Hello from MCP"})
                self.assertTrue(sent["ok"])
                self.assertEqual(sent["userId"], "owner_alice@im.wechat")
                self.assertEqual(sent["chunks"], 1)
                self.assertEqual(
                    self.srv.send_calls[-1]["body"]["msg"]["context_token"],
                    "super_secret_ctx_tok",
                )

                # Send text fails clearly when user has no context_token
                with self.assertRaises(RuntimeError) as ctx:
                    await wx.mcp_wechat_send_text({"userId": "nobody@im.wechat", "text": "hi"})
                self.assertIn("context_token", str(ctx.exception))

                # MCP error redacts botToken and context_token
                self.srv.send_override_body = {"errcode": -1, "errmsg": "boom tok_runtime_secret super_secret_ctx_tok"}
                with self.assertRaises(RuntimeError) as red_ctx:
                    await wx.mcp_wechat_send_text({"text": "trigger error"})
                self.srv.send_override_body = None
                self.assertNotIn("tok_runtime_secret", str(red_ctx.exception))
                self.assertNotIn("super_secret_ctx_tok", str(red_ctx.exception))

                # Verify embedded Streamable HTTP MCP server exposes server name `wechat` & annotations
                servers = wx.conn._collect_mcp_servers()
                try:
                    self.assertEqual(len(servers), 1)
                    self.assertEqual(servers[0]["name"], "wechat")
                    url = servers[0]["url"]
                    auth = servers[0]["headers"]["Authorization"]

                    def _mcp_post(payload: Dict[str, Any]) -> Dict[str, Any]:
                        req = urllib.request.Request(
                            url,
                            data=json.dumps(payload).encode("utf-8"),
                            headers={"Content-Type": "application/json", "Authorization": auth},
                            method="POST",
                        )
                        with urllib.request.urlopen(req, timeout=5) as resp:
                            return json.loads(resp.read().decode("utf-8"))

                    listed = await asyncio.to_thread(
                        _mcp_post,
                        {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
                    )
                    tools_by_name = {t["name"]: t for t in listed["result"]["tools"]}
                    self.assertEqual(set(tools_by_name.keys()), {"wechat_session_status", "wechat_send_text"})
                    self.assertTrue(tools_by_name["wechat_session_status"]["annotations"]["readOnlyHint"])
                    self.assertFalse(tools_by_name["wechat_send_text"]["annotations"]["readOnlyHint"])
                    self.assertFalse(tools_by_name["wechat_send_text"]["annotations"]["destructiveHint"])

                    call_res = await asyncio.to_thread(
                        _mcp_post,
                        {
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "tools/call",
                            "params": {"name": "wechat_session_status", "arguments": {}},
                        },
                    )
                    self.assertFalse(call_res["result"]["isError"])
                    wire_text = call_res["result"]["content"][0]["text"]
                    self.assertNotIn("tok_runtime_secret", wire_text)
                    self.assertNotIn("super_secret_ctx_tok", wire_text)
                finally:
                    if wx.conn._local_mcp is not None:
                        mcp = wx.conn._local_mcp
                        wx.conn._local_mcp = None
                        await asyncio.to_thread(mcp.close)

        asyncio.run(_run())

    def test_bounded_kv_lru_caps_strictly_under_32kib(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            p1, p2, p3, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)

            with p1, p2, p3, p4, p5:
                wx.state.kv_loaded = True

                # 1. Context tokens: 250 entries with generous tokens -> capped <= 200 and < 32 KiB
                for i in range(250):
                    await wx.state.record_context_token(f"user_{i:03d}@im.wechat", f"tok_{i:03d}_" + ("x" * 160))
                self.assertLessEqual(len(wx.state.context_tokens), wx.MAX_CONTEXT_TOKENS)
                self.assertLess(len(self.kv_store[wx.KV_CONTEXT_TOKENS].encode("utf-8")), 32 * 1024)
                self.assertIn("user_249@im.wechat", wx.state.context_tokens)
                self.assertNotIn("user_000@im.wechat", wx.state.context_tokens)

                # 2. Seen msg IDs: 620 entries -> capped <= 500 and < 32 KiB
                for i in range(620):
                    await wx.state.mark_seen(f"msg_long_identifier_{i:04d}_" + ("y" * 40))
                self.assertLessEqual(len(wx.state.seen_msg_ids), wx.MAX_SEEN_MSG_IDS)
                self.assertLess(len(self.kv_store[wx.KV_SEEN_MSG_IDS].encode("utf-8")), 32 * 1024)
                self.assertTrue(wx.state.is_seen("msg_long_identifier_0619_" + ("y" * 40)))
                self.assertFalse(wx.state.is_seen("msg_long_identifier_0000_" + ("y" * 40)))

                # 3. Pending confirmations: 70 entries + stale >1h entries -> pruned, capped <= 50 and < 32 KiB
                now = time.time()
                await wx.state.add_pending_confirmation({
                    "interactionId": "int_stale_old",
                    "botId": "bot_yi_1",
                    "targetUserId": "owner_alice@im.wechat",
                    "options": [{"index": 1, "id": "allow_once", "label": "Approve"}],
                    "createdAt": now - 7200,
                })
                for i in range(70):
                    await wx.state.add_pending_confirmation({
                        "interactionId": f"int_p_{i:03d}",
                        "botId": "bot_yi_1",
                        "targetUserId": "owner_alice@im.wechat",
                        "options": [
                            {"index": 1, "id": "allow_once", "label": "Approve action " + ("z" * 40)},
                            {"index": 2, "id": "reject", "label": "Reject action " + ("z" * 40)},
                        ],
                        "createdAt": now - 5,
                    })
                self.assertIsNone(wx.state.get_pending_confirmation("int_stale_old"))
                self.assertLessEqual(len(wx.state.pending_confirmations), wx.MAX_PENDING_CONFIRMATIONS)
                self.assertLess(len(self.kv_store[wx.KV_PENDING_CONFIRMATIONS].encode("utf-8")), 32 * 1024)

                # 4. Reload state from KV verifies clean round-trip persistence
                await wx.state.save_updates_buf("cursor_saved_99")
                wx.state.reset()
                await wx.state.load_from_kv()
                self.assertEqual(wx.state.updates_buf, "cursor_saved_99")
                self.assertIn("user_249@im.wechat", wx.state.context_tokens)
                self.assertTrue(wx.state.is_seen("msg_long_identifier_0619_" + ("y" * 40)))
                self.assertIsNotNone(wx.state.get_pending_confirmation("int_p_069"))

        asyncio.run(_run())

    def test_startup_kv_load_concurrency_and_non_overwriting_merge(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            kv_get_calls: List[str] = []

            self.kv_store[wx.KV_UPDATES_BUF] = "cursor_from_kv"
            self.kv_store[wx.KV_CONTEXT_TOKENS] = json.dumps({
                "owner_alice@im.wechat": {"token": "ctx_loaded_from_kv", "updated_at": 100},
                "bob@im.wechat": {"token": "ctx_bob_old_kv", "updated_at": 100},
            })
            self.kv_store[wx.KV_SEEN_MSG_IDS] = json.dumps(["seen_from_kv"])
            self.kv_store[wx.KV_PENDING_CONFIRMATIONS] = json.dumps({})

            async def delayed_kv_get(key: str) -> Optional[str]:
                kv_get_calls.append(key)
                await asyncio.sleep(0.03)
                return self.kv_store.get(key)

            p1, p2, p3, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)
            with patch.object(wx.conn, "kv_get", new=AsyncMock(side_effect=delayed_kv_get)), p2, p3, p4, p5:
                # Pre-populate a newer in-memory context_token for bob before KV load finishes
                wx.state.context_tokens["bob@im.wechat"] = {"token": "ctx_bob_newer_mem", "updated_at": 250}

                async def run_outbox() -> Optional[str]:
                    # Start right after load_from_kv begins awaiting KV RPCs
                    await asyncio.sleep(0.01)
                    return await wx.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "owner_alice@im.wechat"},
                        "payload": {"text": "sent right at startup"},
                    })

                _, ext_id, status_res = await asyncio.gather(
                    wx.state.load_from_kv(),
                    run_outbox(),
                    wx.mcp_wechat_session_status({}),
                )

                self.assertTrue(ext_id and ext_id.startswith("wxmsg_yi_"))
                self.assertEqual(
                    self.srv.send_calls[-1]["body"]["msg"]["context_token"],
                    "ctx_loaded_from_kv",
                )
                # Each KV key was loaded only once (serialized by asyncio.Lock)
                self.assertEqual(len(kv_get_calls), 4)
                # Newer in-memory token was NOT overwritten by older KV entry
                self.assertEqual(wx.state.get_context_token("bob@im.wechat"), "ctx_bob_newer_mem")
                self.assertEqual(wx.state.updates_buf, "cursor_from_kv")
                self.assertTrue(wx.state.is_seen("seen_from_kv"))
                self.assertEqual(len(status_res["activeUsers"]), 2)

        asyncio.run(_run())

    def test_kv_load_transient_failure_preserves_state_and_does_not_mark_loaded(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            kv_set_calls: List[Any] = []
            self.kv_store[wx.KV_CONTEXT_TOKENS] = json.dumps({
                "owner_alice@im.wechat": {"token": "ctx_saved_ok", "updated_at": 500},
            })
            self.kv_store[wx.KV_PENDING_CONFIRMATIONS] = json.dumps({
                "int_keep_1": {
                    "interactionId": "int_keep_1",
                    "botId": "bot_yi_1",
                    "targetUserId": "owner_alice@im.wechat",
                    "options": [{"index": 1, "id": "allow_once", "label": "Approve"}],
                    "createdAt": time.time(),
                }
            })

            fail_once = {"fail": True}

            async def flaky_kv_get(key: str) -> Optional[str]:
                if fail_once["fail"]:
                    raise RuntimeError("transient kv outage")
                return self.kv_store.get(key)

            async def spy_kv_set(key: str, value: Optional[str]) -> None:
                kv_set_calls.append((key, value))
                if value is None:
                    self.kv_store.pop(key, None)
                else:
                    self.kv_store[key] = value

            _, _, p3, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)
            with patch.object(wx.conn, "kv_get", new=AsyncMock(side_effect=flaky_kv_get)), \
                 patch.object(wx.conn, "kv_set", new=AsyncMock(side_effect=spy_kv_set)), p3, p4, p5:
                with self.assertRaises(RuntimeError):
                    await wx.state.load_from_kv()
                self.assertFalse(wx.state.kv_loaded)
                self.assertEqual(kv_set_calls, [])

                # Outbox during KV outage raises retryable OutboxError and does NOT wipe KV
                with self.assertRaises(OutboxError) as ob_ctx:
                    await wx.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot_yi_1", "name": "Yi Assistant"},
                        "target": {"channelId": "owner_alice@im.wechat"},
                        "payload": {"text": "wait for kv"},
                    })
                self.assertEqual(ob_ctx.exception.disposition, "retryable")
                self.assertFalse(wx.state.kv_loaded)
                self.assertEqual(kv_set_calls, [])

                # Once KV recovers, full persisted state is loaded cleanly
                fail_once["fail"] = False
                await wx.state.load_from_kv()
                self.assertTrue(wx.state.kv_loaded)
                self.assertEqual(wx.state.get_context_token("owner_alice@im.wechat"), "ctx_saved_ok")
                self.assertIsNotNone(wx.state.get_pending_confirmation("int_keep_1"))

        asyncio.run(_run())

    def test_poll_loop_does_not_advance_updates_buf_on_inbound_error(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            attempts = {"m_fail": 0}

            async def flaky_push(**kwargs: Any) -> Dict[str, Any]:
                if kwargs.get("event_id") == "m_fail":
                    attempts["m_fail"] += 1
                    if attempts["m_fail"] == 1:
                        raise RuntimeError("transient inbox/push error")
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            batch = {
                "ret": 0,
                "get_updates_buf": "cursor_after_batch",
                "msgs": [
                    {
                        "msg_id": "m_ok",
                        "from_user_id": "owner_alice@im.wechat",
                        "message_type": 1,
                        "context_token": "ctx_1",
                        "item_list": [{"type": 1, "text_item": {"text": "first"}}],
                    },
                    {
                        "msg_id": "m_fail",
                        "from_user_id": "owner_alice@im.wechat",
                        "message_type": 1,
                        "context_token": "ctx_1",
                        "item_list": [{"type": 1, "text_item": {"text": "second"}}],
                    },
                ],
            }
            self.srv.updates_responses = [dict(batch), dict(batch)]

            p1, p2, _, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)
            with p1, p2, patch.object(wx.conn, "push_event", new=AsyncMock(side_effect=flaky_push)), p4, p5:
                stop_ev = asyncio.Event()
                # Cycle 1 fails on m_fail -> updates_buf MUST NOT advance!
                await wx.ilink_poll_loop(stop_event=stop_ev, max_cycles=1)
                self.assertEqual(wx.state.updates_buf, "")
                self.assertNotIn(wx.KV_UPDATES_BUF, self.kv_store)
                self.assertEqual([p["event_id"] for p in pushed], ["m_ok"])

                # Cycle 2 retries with same empty buf -> m_ok deduplicated, m_fail succeeds, cursor advances!
                await wx.ilink_poll_loop(stop_event=stop_ev, max_cycles=1)
                self.assertEqual(self.srv.updates_calls[1]["body"]["get_updates_buf"], "")
                self.assertEqual([p["event_id"] for p in pushed], ["m_ok", "m_fail"])
                self.assertEqual(wx.state.updates_buf, "cursor_after_batch")
                self.assertEqual(self.kv_store[wx.KV_UPDATES_BUF], "cursor_after_batch")

        asyncio.run(_run())

    def test_poll_task_spawned_via_conn_and_cancelled_on_shutdown(self) -> None:
        async def _run() -> None:
            pushed: List[Dict[str, Any]] = []
            statuses: List[Any] = []
            orig_stop = wx.conn._stop
            poll_entered = asyncio.Event()
            poll_cancelled = False

            async def slow_get_updates(buf: str, *, timeout: Optional[float] = None) -> Dict[str, Any]:
                nonlocal poll_cancelled
                poll_entered.set()
                try:
                    await asyncio.sleep(30.0)
                    return {"ret": 0, "msgs": [], "get_updates_buf": buf}
                except asyncio.CancelledError:
                    poll_cancelled = True
                    raise

            p1, p2, p3, p4, p5 = self._patch_ycp(pushed=pushed, statuses=statuses)
            try:
                wx.conn._stop = asyncio.Event()
                with p1, p2, p3, p4, p5, patch.object(wx.client, "get_updates", side_effect=slow_get_updates):
                    await wx.on_ready()
                    self.assertIsNotNone(wx._poll_task)
                    self.assertIn(wx._poll_task, wx.conn._bg_tasks)
                    await asyncio.wait_for(poll_entered.wait(), timeout=2.0)

                    t0 = time.monotonic()
                    wx.conn.stop()
                    await asyncio.wait_for(wx.on_shutdown(), timeout=2.0)
                    await asyncio.sleep(0)
                    self.assertLess(time.monotonic() - t0, 1.5)
                    self.assertIsNone(wx._poll_task)
                    self.assertTrue(poll_cancelled, "poll_fut must be cancelled on stop/shutdown")

                # Verify direct cancellation of ilink_poll_loop also cancels poll_fut
                poll_entered.clear()
                poll_cancelled = False
                wx.conn._stop = asyncio.Event()
                with p1, p2, p3, p4, p5, patch.object(wx.client, "get_updates", side_effect=slow_get_updates):
                    t_direct = asyncio.create_task(wx.ilink_poll_loop(stop_event=asyncio.Event()))
                    await asyncio.wait_for(poll_entered.wait(), timeout=2.0)
                    t_direct.cancel()
                    with self.assertRaises(asyncio.CancelledError):
                        await t_direct
                    await asyncio.sleep(0)
                    self.assertTrue(poll_cancelled, "poll_fut must be cancelled when ilink_poll_loop is cancelled")

                # Verify same-turn exception on poll_fut alongside stop_ev does NOT leak unretrieved exception
                loop = asyncio.get_running_loop()
                loop_errors: List[Dict[str, Any]] = []
                prev_handler = loop.get_exception_handler()
                loop.set_exception_handler(lambda _l, ctx: loop_errors.append(ctx))
                try:
                    stop_ev = asyncio.Event()
                    wx.conn._stop = asyncio.Event()
                    fail_fut: asyncio.Future[Any] = loop.create_future()

                    def fail_get_updates(_buf: str, *, timeout: Optional[float] = None) -> asyncio.Future[Any]:
                        # Complete both stop_ev and fail_fut with an exception in the same tick after wait starts
                        async def _trigger() -> None:
                            await asyncio.sleep(0)
                            stop_ev.set()
                            fail_fut.set_exception(RuntimeError("same-turn boom"))

                        loop.create_task(_trigger())
                        return fail_fut

                    with p1, p2, p3, p4, p5, patch.object(wx.client, "get_updates", new=fail_get_updates):
                        await asyncio.wait_for(wx.ilink_poll_loop(stop_event=stop_ev), timeout=2.0)
                    del fail_fut
                    await asyncio.sleep(0)
                    import gc
                    gc.collect()
                    self.assertEqual(loop_errors, [], f"Unexpected unretrieved Future exceptions: {loop_errors}")
                finally:
                    loop.set_exception_handler(prev_handler)
            finally:
                wx.conn._stop = orig_stop
                wx._poll_task = None

        asyncio.run(_run())

    def test_http_error_closed_typing_tickets_thread_safe_and_auth_read_input_timeout(self) -> None:
        import io
        import urllib.error

        # 1. HTTPError.close() called in _http_json_sync
        closed = []

        class _SpyHTTPError(urllib.error.HTTPError):
            def close(self):
                closed.append(True)
                super().close()

        err = _SpyHTTPError(
            f"{self.srv.base_url}/ilink/bot/sendmessage",
            500,
            "Internal Error",
            {},
            io.BytesIO(b'{"errmsg":"boom"}'),
        )
        with patch.object(wx._NO_REDIRECT_OPENER, "open", side_effect=err):
            with self.assertRaises(wx.ILinkHttpError):
                wx.client._http_json_sync("POST", f"{self.srv.base_url}/ilink/bot/sendmessage", body={})
        self.assertEqual(closed, [True])

        # 2. Concurrent typing ticket access is thread-safe
        errors: List[Exception] = []

        def _worker(idx: int) -> None:
            try:
                for j in range(10):
                    t = wx.client.get_typing_ticket_sync(f"user_{idx}_{j}@im.wechat", f"ctx_{idx}")
                    self.assertEqual(t, "ticket_mock_001")
            except Exception as exc:
                errors.append(exc)

        threads = [threading.Thread(target=_worker, args=(i,)) for i in range(6)]
        for th in threads:
            th.start()
        for th in threads:
            th.join(timeout=10.0)
        self.assertEqual(errors, [])

        # 3. run_auth need_verifycode enforces remaining deadline timeout on read_input
        self.srv.qr_status_sequence = [{"status": "need_verifycode"}]
        emitted: List[Dict[str, Any]] = []
        unblock_stdin = threading.Event()

        class _BlockingChannel(wx.AuthChannel):
            def _emit(self, payload: Dict[str, Any]) -> None:
                emitted.append(payload)

            def read_input(self) -> Optional[Dict[str, Any]]:
                unblock_stdin.wait(timeout=5.0)
                return None

        try:
            t0 = time.monotonic()
            rc = wx.run_auth(channel=_BlockingChannel(), total_timeout_sec=0.25, poll_timeout_sec=1.0)
            elapsed = time.monotonic() - t0
            self.assertEqual(rc, 0)
            self.assertLess(elapsed, 1.5)
            event_names = [e["event"] for e in emitted]
            self.assertIn("input_required", event_names)
            self.assertEqual(event_names[-1], "expired")
        finally:
            unblock_stdin.set()


if __name__ == "__main__":
    unittest.main()
