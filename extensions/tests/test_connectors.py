#!/usr/bin/env python3
"""Unit tests for the Python YCP SDK, Feishu protobuf Frame codec, card builders, and Personal Feishu confirmation parser."""

import asyncio
import base64
import contextlib
import http.client
import importlib.util
import io
import json
import re
import socket
import struct
import sys
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock, patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "sdks" / "python"))
sys.path.insert(0, str(ROOT / "connectors" / "feishu-bot"))

import frame as feishu_frame  # noqa: E402


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(mod)
    return mod


feishu_bot = load_module("feishu_bot_main", ROOT / "connectors" / "feishu-bot" / "main.py")
feishu_personal = load_module("feishu_personal_main", ROOT / "connectors" / "feishu-personal" / "main.py")
example_echo = load_module("example_echo_main", ROOT / "connectors" / "example-echo" / "main.py")
conformance_mod = load_module("ycp_conformance", ROOT.parent / "protocol" / "ycp-v1" / "conformance" / "test_ycp.py")


class TestFeishuFrameCodec(unittest.TestCase):
    def test_roundtrip(self):
        orig = feishu_frame.Frame(
            seq_id=42,
            log_id=100001,
            service=7,
            method=1,
            headers=[("type", "event"), ("message_id", "om_123")],
            payload_encoding="utf-8",
            payload_type="application/json",
            payload=b'{"hello":"world"}',
            log_id_new="log_abc",
        )
        raw = orig.encode()
        decoded = feishu_frame.Frame.decode(raw)
        self.assertEqual(decoded.seq_id, 42)
        self.assertEqual(decoded.log_id, 100001)
        self.assertEqual(decoded.service, 7)
        self.assertEqual(decoded.method, 1)
        self.assertEqual(decoded.header_map(), {"type": "event", "message_id": "om_123"})
        self.assertEqual(decoded.payload, b'{"hello":"world"}')
        self.assertEqual(decoded.log_id_new, "log_abc")

    def test_varint_too_long_rejected(self):
        # 11 continuation bytes must be rejected
        too_long = bytes([0x08] + [0xFF] * 10 + [0x01])
        with self.assertRaises(ValueError):
            feishu_frame.Frame.decode(too_long)
        # 10th byte with bits above bit 0 set overflows uint64
        overflow_10th = bytes([0x08] + [0xFF] * 9 + [0x02])
        with self.assertRaises(ValueError):
            feishu_frame.Frame.decode(overflow_10th)

    def test_truncated_wire_types_rejected(self):
        # Wire type 2 (length-delimited) truncated in Frame.decode
        with self.assertRaises(ValueError):
            feishu_frame.Frame.decode(bytes([(8 << 3) | 2, 10]) + b"abc")
        # Wire type 1 (fixed64) truncated in Frame.decode
        with self.assertRaises(ValueError):
            feishu_frame.Frame.decode(bytes([(10 << 3) | 1]) + b"\x00" * 4)
        # Wire type 5 (fixed32) truncated in Frame.decode
        with self.assertRaises(ValueError):
            feishu_frame.Frame.decode(bytes([(11 << 3) | 5]) + b"\x00" * 2)

        # Truncated wire types inside Header (field 5)
        for bad_hdr in (
            bytes([(1 << 3) | 2, 5]) + b"ab",   # wire type 2 truncated
            bytes([(3 << 3) | 1]) + b"\x00" * 3,  # wire type 1 truncated
            bytes([(4 << 3) | 5]) + b"\x00" * 2,  # wire type 5 truncated
            bytes([(2 << 3) | 3]),                # unknown wire type 3
        ):
            frame_bytes = feishu_frame._encode_bytes(5, bad_hdr)
            with self.assertRaises(ValueError):
                feishu_frame.Frame.decode(frame_bytes)

    def test_signed_int32_decoding(self):
        # Standard 10-byte two's complement negative int32 roundtrip
        orig = feishu_frame.Frame(seq_id=1, log_id=2, service=-1, method=-42)
        decoded = feishu_frame.Frame.decode(orig.encode())
        self.assertEqual(decoded.service, -1)
        self.assertEqual(decoded.method, -42)

        # Non-canonical 5-byte negative int32 varint (0xFFFFFFFF -> -1, 0x80000000 -> -2147483648)
        raw_5byte = (
            feishu_frame._encode_varint((3 << 3) | 0)
            + feishu_frame._encode_varint(0xFFFFFFFF)
            + feishu_frame._encode_varint((4 << 3) | 0)
            + feishu_frame._encode_varint(0x80000000)
        )
        decoded_5 = feishu_frame.Frame.decode(raw_5byte)
        self.assertEqual(decoded_5.service, -1)
        self.assertEqual(decoded_5.method, -2147483648)


class TestFeishuBotHardening(unittest.TestCase):
    def test_canonical_capabilities(self):
        manifest = json.loads((ROOT / "connectors" / "feishu-bot" / "manifest.json").read_text(encoding="utf-8"))
        for caps in (manifest["capabilities"], feishu_bot.conn.capabilities):
            self.assertIn("resources.context", caps)
            self.assertIn("resources.media", caps)
            self.assertIn("interactions", caps)
            self.assertNotIn("context.read", caps)
            self.assertNotIn("media.fetch", caps)

    def test_domain_validation(self):
        self.assertEqual(feishu_bot.validate_feishu_domain("https://open.feishu.cn/"), "https://open.feishu.cn")
        self.assertEqual(feishu_bot.validate_feishu_domain("https://open.feishu.cn"), "https://open.feishu.cn")
        for bad in (
            "http://open.feishu.cn",
            "file:///etc/passwd",
            "https://",
            "ftp://open.feishu.cn",
            "https://user:pass@open.feishu.cn",
            "https://open.feishu.cn/prefix",
            "https://open.feishu.cn/prefix/",
            "https://open.feishu.cn//",
            "https://open.feishu.cn?foo=bar",
            "https://open.feishu.cn/#frag",
            "https://open.feishu.cn/;p=1",
        ):
            with self.assertRaises(ValueError):
                feishu_bot.validate_feishu_domain(bad)

    def test_http_sync_disallows_redirects(self):
        target_hits = []

        class _RedirectAndTargetHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                return

            def do_GET(self):
                if self.path == "/redirect":
                    self.send_response(302)
                    self.send_header("Location", f"http://127.0.0.1:{self.server.server_address[1]}/target")
                    self.end_headers()
                    return
                target_hits.append(self.headers.get("Authorization"))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"ok":true}')

        srv = ThreadingHTTPServer(("127.0.0.1", 0), _RedirectAndTargetHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            port = srv.server_address[1]
            with self.assertRaises(feishu_bot.FeishuHttpError) as ctx:
                feishu_bot.feishu._http_sync(
                    "GET",
                    f"http://127.0.0.1:{port}/redirect",
                    headers={"Authorization": "Bearer top-secret"},
                )
            self.assertEqual(ctx.exception.status_code, 302)
            self.assertEqual(target_hits, [])
        finally:
            srv.shutdown()
            srv.server_close()

    def test_quoted_reply_vs_topic_thread_and_mentions(self):
        async def _run():
            pushed = []

            async def fake_push(**kwargs):
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            orig_bot_id = feishu_bot.feishu.bot_open_id
            feishu_bot.feishu.bot_open_id = "ou_bot"
            try:
                with patch.object(feishu_bot.feishu, "resolve_user_name", new=AsyncMock(return_value="Alice")), \
                     patch.object(feishu_bot.conn, "push_event", new=AsyncMock(side_effect=fake_push)):
                    # Normal quoted reply (no omt_ thread_id): thread_id stays chat_id, is_thread_scoped=False
                    await feishu_bot.handle_feishu_event({
                        "header": {"event_type": "im.message.receive_v1"},
                        "event": {
                            "sender": {"sender_id": {"open_id": "ou_alice"}, "sender_type": "user"},
                            "message": {
                                "message_id": "om_new1",
                                "chat_id": "oc_chat1",
                                "chat_type": "group",
                                "root_id": "om_root1",
                                "parent_id": "om_parent1",
                                "message_type": "text",
                                "content": json.dumps({"text": "@_user_10 and @_user_1 hi"}),
                                "mentions": [
                                    {"key": "@_user_1", "name": "Bot", "id": {"open_id": "ou_bot"}},
                                    {"key": "@_user_10", "name": "Ten", "id": {"open_id": "ou_ten"}},
                                ],
                                "create_time": "1700000000000",
                            },
                        },
                    })
                    self.assertEqual(pushed[-1]["thread_id"], "oc_chat1")
                    self.assertFalse(pushed[-1]["is_thread_scoped"])
                    self.assertEqual(pushed[-1]["reply_to_id"], "om_parent1")
                    self.assertEqual(pushed[-1]["text"], "@Ten and @Bot hi")
                    self.assertTrue(pushed[-1]["addressed"])

                    # Feishu topic thread (omt_...): thread_id=omt_..., is_thread_scoped=True
                    await feishu_bot.handle_feishu_event({
                        "header": {"event_type": "im.message.receive_v1"},
                        "event": {
                            "sender": {"sender_id": {"open_id": "ou_alice"}, "sender_type": "user"},
                            "message": {
                                "message_id": "om_new2",
                                "chat_id": "oc_chat1",
                                "chat_type": "group",
                                "thread_id": "omt_topic99",
                                "root_id": "om_root1",
                                "parent_id": "om_parent2",
                                "message_type": "text",
                                "content": json.dumps({"text": "topic reply"}),
                                "create_time": "1700000000001",
                            },
                        },
                    })
                    self.assertEqual(pushed[-1]["thread_id"], "omt_topic99")
                    self.assertTrue(pushed[-1]["is_thread_scoped"])
                    self.assertEqual(pushed[-1]["reply_to_id"], "om_parent2")
            finally:
                feishu_bot.feishu.bot_open_id = orig_bot_id

        asyncio.run(_run())

    def test_outbox_om_id_replies_and_context_thread_vs_om(self):
        async def _run():
            reply_mock = AsyncMock(return_value="om_replied")
            send_mock = AsyncMock(return_value="om_sent")
            with patch.object(feishu_bot.feishu, "reply_message", new=reply_mock), \
                 patch.object(feishu_bot.feishu, "send_message", new=send_mock):
                # target.threadId starting with om_ must invoke reply_message, never send_message("chat_id", "om_...")
                out = await feishu_bot.handle_outbox({
                    "action": "send",
                    "target": {"threadId": "om_12345"},
                    "payload": {"text": "hello"},
                })
                self.assertEqual(out, "om_replied")
                reply_mock.assert_awaited_once_with("om_12345", "text", {"text": "hello"})
                send_mock.assert_not_called()

            api_calls = []

            async def fake_api(method, path, body=None):
                api_calls.append((method, path))
                return {"code": 0, "data": {"items": []}}

            with patch.object(feishu_bot.feishu, "api", new=AsyncMock(side_effect=fake_api)):
                # Topic thread omt_ uses container_id_type=thread even when channelId is present
                await feishu_bot.handle_context({"threadId": "omt_topic1", "channelId": "oc_chat1", "limit": 5})
                self.assertIn("container_id_type=thread&container_id=omt_topic1", api_calls[-1][1])

                # Message ID om_ must reject cleanly instead of calling chat API
                with self.assertRaises(ValueError):
                    await feishu_bot.handle_context({"threadId": "om_msg1"})
                self.assertEqual(len(api_calls), 1)

        asyncio.run(_run())

    def test_resolve_user_name_negative_cache_and_ws_redaction_and_media_cap(self):
        async def _run():
            client = feishu_bot.FeishuClient()
            api_mock = AsyncMock(side_effect=feishu_bot.FeishuHttpError(403, "forbidden"))
            with patch.object(feishu_bot.conn, "kv_get", new=AsyncMock(return_value=None)), \
                 patch.object(client, "api", new=api_mock):
                first = await client.resolve_user_name("ou_denied_user")
                second = await client.resolve_user_name("ou_denied_user")
                self.assertEqual(first, "ou_denied_user")
                self.assertEqual(second, "ou_denied_user")
                self.assertEqual(api_mock.await_count, 1)

            # WS URL query redaction
            secret_url = "wss://msg-frontier.feishu.cn/ws/v2?access_key=SECRET123&ticket=TICKET999"
            redacted = feishu_bot.redact_url_query(secret_url)
            self.assertNotIn("SECRET123", redacted)
            self.assertNotIn("TICKET999", redacted)
            self.assertIn("wss://msg-frontier.feishu.cn/ws/v2", redacted)
            redacted_msg = feishu_bot.redact_urls_in_text(f"connect failed for {secret_url} due to timeout")
            self.assertNotIn("SECRET123", redacted_msg)
            self.assertNotIn("TICKET999", redacted_msg)

            # Inline media size cap <= 5.5 MiB
            oversize = b"a" * (feishu_bot.MAX_INLINE_MEDIA_BYTES + 1)
            with patch.object(feishu_bot.feishu, "download_resource", new=AsyncMock(return_value=(oversize, "image/png"))):
                with self.assertRaises(ValueError):
                    await feishu_bot.handle_media({"fetchRef": "om_1|img_1|image", "maxBytes": 10 * 1024 * 1024})

        asyncio.run(_run())

    def test_path_traversal_rejected(self):
        async def _run():
            bad_ids = [
                "../secret",
                "ou_1/../../admin",
                "ou_1\\evil",
                "ou_1?foo=bar",
                "ou_1#frag",
                "ou_1 with space",
                "ou_1\n",
                "",
                "a" * 129,
            ]
            for bad in bad_ids:
                with self.assertRaises(ValueError):
                    await feishu_bot.tool_get_user({"openId": bad})
                with self.assertRaises(ValueError):
                    await feishu_bot.tool_read_doc({"documentId": bad})
                with self.assertRaises(ValueError):
                    await feishu_bot.handle_media({"fetchRef": f"{bad}|img_1|image"})
                with self.assertRaises(ValueError):
                    await feishu_bot.handle_media({"fetchRef": f"om_1|{bad}|image"})

        asyncio.run(_run())

    def test_card_action_actor_role_requires_configured_owner(self):
        async def _run():
            recorded = []

            async def fake_resolve(**kwargs):
                recorded.append(kwargs)
                return {"status": "resolved"}

            ev = {
                "header": {"event_type": "card.action.trigger"},
                "event": {
                    "operator": {"open_id": "ou_attacker"},
                    "action": {
                        "value": {
                            "interactionId": "int_1",
                            "botId": "bot_1",
                            "decision": "allow_once",
                        }
                    },
                },
            }
            orig_cfg = dict(feishu_bot.conn.config)
            orig_bindings = list(feishu_bot.conn.bindings)
            try:
                feishu_bot.conn.bindings = []
                with patch.object(feishu_bot.feishu, "resolve_user_name", new=AsyncMock(return_value="Bob")), \
                     patch.object(feishu_bot.conn, "resolve_interaction", new=AsyncMock(side_effect=fake_resolve)):
                    # No ownerOpenId configured -> must be "user", never "owner"
                    feishu_bot.conn.config = {}
                    await feishu_bot.handle_feishu_event(ev)
                    self.assertEqual(recorded[-1]["actor_role"], "user")

                    # Configured ownerOpenId does not match actor_id -> "user"
                    feishu_bot.conn.config = {"ownerOpenId": "ou_real_owner"}
                    await feishu_bot.handle_feishu_event(ev)
                    self.assertEqual(recorded[-1]["actor_role"], "user")

                    # Configured ownerOpenId matches actor_id -> "owner"
                    ev["event"]["operator"]["open_id"] = "ou_real_owner"
                    await feishu_bot.handle_feishu_event(ev)
                    self.assertEqual(recorded[-1]["actor_role"], "owner")
            finally:
                feishu_bot.conn.config = orig_cfg
                feishu_bot.conn.bindings = orig_bindings

        asyncio.run(_run())

    def test_frame_assembler_multipart_and_ttl(self):
        asm = feishu_bot.FrameAssembler(ttl_sec=30.0)
        f2 = feishu_frame.Frame(method=1, headers=[("message_id", "m1"), ("sum", "3"), ("seq", "2")], payload=b"CCC")
        f0 = feishu_frame.Frame(method=1, headers=[("message_id", "m1"), ("sum", "3"), ("seq", "0")], payload=b"AAA")
        f1 = feishu_frame.Frame(method=1, headers=[("message_id", "m1"), ("sum", "3"), ("seq", "1")], payload=b"BBB")
        self.assertIsNone(asm.combine(f2, now=100.0))
        self.assertIsNone(asm.combine(f0, now=101.0))
        self.assertEqual(asm.combine(f1, now=102.0), b"AAABBBCCC")

        # Expired partial entry gets pruned after TTL
        stale = feishu_frame.Frame(method=1, headers=[("message_id", "m2"), ("sum", "2"), ("seq", "0")], payload=b"OLD")
        self.assertIsNone(asm.combine(stale, now=100.0))
        second = feishu_frame.Frame(method=1, headers=[("message_id", "m2"), ("sum", "2"), ("seq", "1")], payload=b"NEW")
        self.assertIsNone(asm.combine(second, now=140.0))

    def test_http_sync_enforces_max_bytes_chunked(self):
        payload = b"x" * 4096

        class _BigHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                return

            def do_GET(self):
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.end_headers()
                self.wfile.write(payload)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), _BigHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            port = srv.server_address[1]
            url = f"http://127.0.0.1:{port}/blob"
            with self.assertRaises(ValueError):
                feishu_bot.feishu._http_sync("GET", url, raw_bytes=True, max_bytes=1024)
            got, _ = feishu_bot.feishu._http_sync("GET", url, raw_bytes=True, max_bytes=8192)
            self.assertEqual(got, payload)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_tenant_token_lock_and_auth_retry_once(self):
        async def _run():
            client = feishu_bot.FeishuClient()
            orig_cfg = dict(feishu_bot.conn.config)
            feishu_bot.conn.config = {"appId": "cli_test", "appSecret": "sec_test", "domain": "https://open.feishu.cn"}
            auth_calls = 0
            api_calls = 0

            def fake_http(method, url, body=None, headers=None, raw_bytes=False, max_bytes=None):
                nonlocal auth_calls, api_calls
                if url.endswith("/tenant_access_token/internal"):
                    auth_calls += 1
                    return {"code": 0, "tenant_access_token": f"tok_{auth_calls}", "expire": 7200}
                api_calls += 1
                if api_calls == 1:
                    return {"code": 99991663, "msg": "token expired"}
                return {"code": 0, "data": {"tokenSeen": (headers or {}).get("Authorization")}}

            try:
                with patch.object(client, "_http_sync", side_effect=fake_http):
                    # Concurrent token fetches share a single lock-protected auth request
                    toks = await asyncio.gather(*(client.tenant_token() for _ in range(5)))
                    self.assertEqual(auth_calls, 1)
                    self.assertEqual(set(toks), {"tok_1"})

                    # Auth-expired response invalidates cached token and retries ONCE
                    res = await client.api("GET", "/open-apis/bot/v3/info")
                    self.assertEqual(auth_calls, 2)
                    self.assertEqual(api_calls, 2)
                    self.assertEqual(res["data"]["tokenSeen"], "Bearer tok_2")
            finally:
                feishu_bot.conn.config = orig_cfg

        asyncio.run(_run())

    def test_dispatch_data_frame_ack_500_on_error(self):
        async def _run():
            sent = []

            class _FakeWs:
                async def send_binary(self, data: bytes) -> None:
                    sent.append(feishu_frame.Frame.decode(data))

            frame = feishu_frame.Frame(seq_id=9, log_id=10, service=1, method=1, headers=[("type", "event")])
            payload = json.dumps({"header": {"event_type": "im.message.receive_v1"}, "event": {}}).encode("utf-8")
            with patch.object(feishu_bot, "handle_feishu_event", new=AsyncMock(side_effect=RuntimeError("boom"))):
                await feishu_bot._dispatch_data_frame(_FakeWs(), frame, payload)
            self.assertEqual(len(sent), 1)
            ack_obj = json.loads(sent[0].payload.decode("utf-8"))
            self.assertEqual(ack_obj["code"], 500)

        asyncio.run(_run())


class TestFeishuPersonalSecurity(unittest.TestCase):
    def test_manifest_and_capabilities(self):
        manifest = json.loads((ROOT / "connectors" / "feishu-personal" / "manifest.json").read_text(encoding="utf-8"))
        self.assertIn("bridgeSecret", manifest["configSchema"].get("required", []))
        self.assertIn("interactions", manifest["capabilities"])
        self.assertIn("interactions", feishu_personal.conn.capabilities)

    def test_outbound_webhook_ssrf_validation(self):
        self.assertEqual(feishu_personal.validate_outbound_webhook_url(""), "")
        self.assertEqual(
            feishu_personal.validate_outbound_webhook_url("http://127.0.0.1:19999/hook"),
            "http://127.0.0.1:19999/hook",
        )
        self.assertEqual(
            feishu_personal.validate_outbound_webhook_url("http://localhost:8080/cb"),
            "http://localhost:8080/cb",
        )
        self.assertEqual(
            feishu_personal.validate_outbound_webhook_url("https://[::1]:8443/cb"),
            "https://[::1]:8443/cb",
        )
        for bad in (
            "file:///etc/passwd",
            "http://169.254.169.254/latest/meta-data",
            "https://evil.example.com/hook",
            "http://localhost@evil.example.com/hook",
            "ftp://127.0.0.1/hook",
        ):
            with self.assertRaises(ValueError):
                feishu_personal.validate_outbound_webhook_url(bad)

    def test_process_ingest_rejects_spoofed_is_owner_and_uses_canonical_event_type(self):
        async def _run():
            pushed = []

            async def fake_push(**kwargs):
                pushed.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            orig_cfg = dict(feishu_personal.conn.config)
            try:
                with patch.object(feishu_personal.conn, "push_event", new=AsyncMock(side_effect=fake_push)):
                    # No ownerId configured: spoofed isOwner/senderRole must NEVER become "owner"
                    feishu_personal.conn.config = {"bridgeSecret": "s3cr3t"}
                    await feishu_personal.process_ingest({
                        "senderId": "u_attacker",
                        "isOwner": True,
                        "senderRole": "owner",
                        "text": "hello",
                    })
                    self.assertEqual(pushed[-1]["sender_role"], "user")
                    self.assertEqual(pushed[-1]["event_type"], "im.message.created")

                    # Configured ownerId: non-matching sender with isOwner=True stays "user"
                    feishu_personal.conn.config = {"bridgeSecret": "s3cr3t", "ownerId": "u_owner"}
                    await feishu_personal.process_ingest({
                        "senderId": "u_attacker",
                        "isOwner": True,
                        "text": "hello",
                    })
                    self.assertEqual(pushed[-1]["sender_role"], "user")

                    # Configured ownerId matching senderId -> "owner"
                    await feishu_personal.process_ingest({
                        "senderId": "u_owner",
                        "text": "hello from owner",
                    })
                    self.assertEqual(pushed[-1]["sender_role"], "owner")
            finally:
                feishu_personal.conn.config = orig_cfg

        asyncio.run(_run())

    def test_bridge_http_origin_secret_content_type_and_length_checks(self):
        orig_cfg = dict(feishu_personal.conn.config)
        srv = ThreadingHTTPServer(("127.0.0.1", 0), feishu_personal.BridgeHttpHandler)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()

        def raw_http(req_bytes: bytes) -> int:
            with socket.create_connection(("127.0.0.1", port), timeout=5) as s:
                s.sendall(req_bytes)
                resp = s.recv(4096).decode("latin1", errors="replace")
                return int(resp.split(" ", 2)[1])

        try:
            # Empty bridgeSecret must reject with 401
            feishu_personal.conn.config = {}
            conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn_http.request("GET", "/health")
            self.assertEqual(conn_http.getresponse().status, 401)
            conn_http.close()

            feishu_personal.conn.config = {"bridgeSecret": "top-secret-token"}

            # Origin header must be rejected with 403 on GET and POST
            conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn_http.request("GET", "/health", headers={"X-Bridge-Secret": "top-secret-token", "Origin": "https://evil.test"})
            self.assertEqual(conn_http.getresponse().status, 403)
            conn_http.close()

            conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn_http.request(
                "POST",
                "/outbox/done",
                body=b"{}",
                headers={
                    "X-Bridge-Secret": "top-secret-token",
                    "Origin": "http://evil.test",
                    "Content-Type": "application/json",
                },
            )
            self.assertEqual(conn_http.getresponse().status, 403)
            conn_http.close()

            # Valid GET without Origin succeeds
            conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn_http.request("GET", "/health", headers={"X-Bridge-Secret": "top-secret-token"})
            self.assertEqual(conn_http.getresponse().status, 200)
            conn_http.close()

            # Non-JSON Content-Type rejected with 415
            conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn_http.request(
                "POST",
                "/outbox/done",
                body=b"{}",
                headers={"X-Bridge-Secret": "top-secret-token", "Content-Type": "text/plain"},
            )
            self.assertEqual(conn_http.getresponse().status, 415)
            conn_http.close()

            # Negative Content-Length rejected with 400 (must never call rfile.read(-1))
            status_neg = raw_http(
                b"POST /outbox/done HTTP/1.1\r\n"
                b"Host: 127.0.0.1\r\n"
                b"X-Bridge-Secret: top-secret-token\r\n"
                b"Content-Type: application/json\r\n"
                b"Content-Length: -1\r\n\r\n"
            )
            self.assertEqual(status_neg, 400)

            # Oversized Content-Length (> 2 MiB) rejected with 413
            status_big = raw_http(
                b"POST /outbox/done HTTP/1.1\r\n"
                b"Host: 127.0.0.1\r\n"
                b"X-Bridge-Secret: top-secret-token\r\n"
                b"Content-Type: application/json\r\n"
                b"Content-Length: 3145728\r\n\r\n"
            )
            self.assertEqual(status_big, 413)

            # Empty POST body rejected with 400
            conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn_http.request(
                "POST",
                "/outbox/done",
                body=b"",
                headers={"X-Bridge-Secret": "top-secret-token", "Content-Type": "application/json"},
            )
            self.assertEqual(conn_http.getresponse().status, 400)
            conn_http.close()

            # Chunked Transfer-Encoding rejected with 411
            status_chunked = raw_http(
                b"POST /outbox/done HTTP/1.1\r\n"
                b"Host: 127.0.0.1\r\n"
                b"X-Bridge-Secret: top-secret-token\r\n"
                b"Content-Type: application/json\r\n"
                b"Transfer-Encoding: chunked\r\n\r\n"
                b"2\r\n{}\r\n0\r\n\r\n"
            )
            self.assertEqual(status_chunked, 411)

            # Non-object JSON root (array) rejected with 400
            conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn_http.request(
                "POST",
                "/outbox/done",
                body=b"[1, 2, 3]",
                headers={"X-Bridge-Secret": "top-secret-token", "Content-Type": "application/json; charset=utf-8"},
            )
            self.assertEqual(conn_http.getresponse().status, 400)
            conn_http.close()
        finally:
            feishu_personal.conn.config = orig_cfg
            srv.shutdown()
            srv.server_close()

    def test_text_confirmation_forwarded_without_local_owner_pregate(self):
        async def _run():
            resolve_mock = AsyncMock(return_value={"status": "resolved", "interaction": {"id": "int_abc123"}})
            push_mock = AsyncMock()
            orig_cfg = dict(feishu_personal.conn.config)
            orig_bindings = list(feishu_personal.conn.bindings)
            try:
                # No local ownerId configured (e.g. owner claimed via daemon claim_owner)
                feishu_personal.conn.config = {"bridgeSecret": "s3cr3t"}
                feishu_personal.conn.bindings = [{"botId": "bot_1", "enabled": True}]
                with patch.object(feishu_personal.conn, "resolve_interaction", new=resolve_mock), \
                     patch.object(feishu_personal.conn, "push_event", new=push_mock):
                    res = await feishu_personal.process_ingest({
                        "senderId": "u_claimed_owner",
                        "senderName": "Owner",
                        "text": "approve #int_abc123",
                    })
                self.assertTrue(res.get("interceptedConfirmation"))
                resolve_mock.assert_awaited_once()
                push_mock.assert_not_called()
            finally:
                feishu_personal.conn.config = orig_cfg
                feishu_personal.conn.bindings = orig_bindings

        asyncio.run(_run())

    def test_check_config_eaddrinuse_probes_health(self):
        orig_cfg = dict(feishu_personal.conn.config)
        srv = ThreadingHTTPServer(("127.0.0.1", 0), feishu_personal.BridgeHttpHandler)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            feishu_personal.conn.config = {"bridgeSecret": "probe-secret", "listenPort": port}
            self.assertEqual(feishu_personal._check_config(), 0)
        finally:
            feishu_personal.conn.config = orig_cfg
            srv.shutdown()
            srv.server_close()

    def test_on_ready_bind_failure_reports_error_and_does_not_mark_started(self):
        async def _run():
            blocker = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            blocker.bind(("127.0.0.1", 0))
            blocker.listen(1)
            busy_port = blocker.getsockname()[1]

            orig_cfg = dict(feishu_personal.conn.config)
            orig_started = feishu_personal._http_started
            orig_server = feishu_personal._http_server
            reported = []

            async def fake_report(state, detail="", metrics=None):
                reported.append((state, detail))

            try:
                feishu_personal._http_started = False
                feishu_personal._http_server = None
                feishu_personal.conn.config = {"listenPort": busy_port, "bridgeSecret": "s"}
                with patch.object(feishu_personal.conn, "report_status", new=AsyncMock(side_effect=fake_report)):
                    await feishu_personal.on_ready()
                self.assertFalse(feishu_personal._http_started)
                self.assertEqual(len(reported), 1)
                self.assertEqual(reported[0][0], "error")
            finally:
                blocker.close()
                feishu_personal.conn.config = orig_cfg
                feishu_personal._http_started = orig_started
                feishu_personal._http_server = orig_server

        asyncio.run(_run())

    def test_port_range_validation_in_parser_check_config_and_on_ready(self):
        # Valid inclusive boundaries and numeric strings
        self.assertEqual(feishu_personal.parse_bridge_port(1024), 1024)
        self.assertEqual(feishu_personal.parse_bridge_port(19820), 19820)
        self.assertEqual(feishu_personal.parse_bridge_port(65535), 65535)
        self.assertEqual(feishu_personal.parse_bridge_port(" 19820 "), 19820)

        invalid_ports = [0, -1, 80, 1023, 65536, 99999, "1023", "65536", "not-a-port", "", True, False, 19820.5, float("inf"), []]
        for bad in invalid_ports:
            with self.assertRaises((ValueError, TypeError, OverflowError), msg=f"Expected {bad!r} to be rejected"):
                feishu_personal.parse_bridge_port(bad)

        # --check-config rejects invalid ports with exit code 1 and clean JSON error
        orig_cfg = dict(feishu_personal.conn.config)
        try:
            for bad in (0, 80, 1023, 65536, "bad", True, float("inf")):
                feishu_personal.conn.config = {"bridgeSecret": "s3cr3t", "listenPort": bad}
                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    rc = feishu_personal._check_config()
                self.assertEqual(rc, 1, f"_check_config should reject listenPort={bad!r}")
                out = json.loads(buf.getvalue())
                self.assertFalse(out["ok"])
                self.assertIn("Invalid listenPort", out["error"])
        finally:
            feishu_personal.conn.config = orig_cfg

        # on_ready startup rejects invalid ports without starting HTTP server
        async def _run():
            orig_cfg2 = dict(feishu_personal.conn.config)
            orig_started = feishu_personal._http_started
            orig_server = feishu_personal._http_server
            orig_loop = feishu_personal._main_loop
            try:
                for bad in (0, 80, 1023, 65536, "bad", True, float("inf")):
                    reported = []

                    async def fake_report(state, detail="", metrics=None):
                        reported.append((state, detail))

                    feishu_personal._http_started = False
                    feishu_personal._http_server = None
                    feishu_personal.conn.config = {"bridgeSecret": "s3cr3t", "listenPort": bad}
                    with patch.object(feishu_personal.conn, "report_status", new=AsyncMock(side_effect=fake_report)):
                        await feishu_personal.on_ready()
                    self.assertFalse(feishu_personal._http_started, f"on_ready must not start server for listenPort={bad!r}")
                    self.assertIsNone(feishu_personal._http_server)
                    self.assertEqual(len(reported), 1)
                    self.assertEqual(reported[0][0], "error")
                    self.assertIn("Invalid listenPort", reported[0][1])
            finally:
                feishu_personal.conn.config = orig_cfg2
                feishu_personal._http_started = orig_started
                feishu_personal._http_server = orig_server
                feishu_personal._main_loop = orig_loop

        asyncio.run(_run())

    def test_ingest_timeout_cancels_future_and_returns_504(self):
        async def _run():
            cancelled_ev = asyncio.Event()

            async def hanging_ingest(_body):
                try:
                    await asyncio.sleep(30)
                except asyncio.CancelledError:
                    cancelled_ev.set()
                    raise

            orig_cfg = dict(feishu_personal.conn.config)
            orig_loop = feishu_personal._main_loop
            srv = ThreadingHTTPServer(("127.0.0.1", 0), feishu_personal.BridgeHttpHandler)
            port = srv.server_address[1]
            t = threading.Thread(target=srv.serve_forever, daemon=True)
            t.start()

            def _post_ingest():
                conn_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                try:
                    conn_http.request(
                        "POST",
                        "/ingest",
                        body=json.dumps({"senderId": "u1", "text": "slow message"}).encode("utf-8"),
                        headers={
                            "X-Bridge-Secret": "timeout-secret",
                            "Content-Type": "application/json",
                        },
                    )
                    resp = conn_http.getresponse()
                    return resp.status, json.loads(resp.read().decode("utf-8"))
                finally:
                    conn_http.close()

            try:
                feishu_personal.conn.config = {"bridgeSecret": "timeout-secret"}
                feishu_personal._main_loop = asyncio.get_running_loop()
                with patch.object(feishu_personal, "INGEST_TIMEOUT_SEC", 0.15), \
                     patch.object(feishu_personal, "process_ingest", side_effect=hanging_ingest):
                    status, payload = await asyncio.to_thread(_post_ingest)
                self.assertEqual(status, 504)
                self.assertIn("timed out", payload.get("error", "").lower())
                await asyncio.wait_for(cancelled_ev.wait(), timeout=2.0)
            finally:
                feishu_personal.conn.config = orig_cfg
                feishu_personal._main_loop = orig_loop
                srv.shutdown()
                srv.server_close()

        asyncio.run(_run())


class TestPythonSdkHardening(unittest.TestCase):
    def test_outbox_ack_failure_never_calls_nack(self):
        from yi_connector import YcpConnector

        async def _run():
            c = YcpConnector(name="unit-sdk")

            @c.on_outbox
            async def deliver(env):
                return "ext_msg_42"

            ack_mock = AsyncMock(side_effect=RuntimeError("ack timeout"))
            nack_mock = AsyncMock()
            with patch.object(c, "outbox_ack", new=ack_mock), patch.object(c, "outbox_nack", new=nack_mock):
                await c._handle_outbox_deliver({"outboxId": "ob_1", "leaseToken": "lt_1"})
            ack_mock.assert_awaited_once_with("ob_1", "lt_1", external_message_id="ext_msg_42")
            nack_mock.assert_not_called()

            # When outbox_handler itself fails, outbox_nack IS called and outbox_ack is NOT
            @c.on_outbox
            async def deliver_fail(env):
                raise RuntimeError("upstream 503")

            ack_mock2 = AsyncMock()
            nack_mock2 = AsyncMock()
            with patch.object(c, "outbox_ack", new=ack_mock2), patch.object(c, "outbox_nack", new=nack_mock2):
                await c._handle_outbox_deliver({"outboxId": "ob_2", "leaseToken": "lt_2"})
            ack_mock2.assert_not_called()
            nack_mock2.assert_awaited_once()

        asyncio.run(_run())

    def test_default_event_type_and_canonical_capabilities(self):
        from yi_connector import YcpConnector

        async def _run():
            c = YcpConnector(name="unit-caps", capabilities=["inbox", "outbox", "context.read", "media.fetch"])
            self.assertIn("resources.context", c.capabilities)
            self.assertIn("resources.media", c.capabilities)
            self.assertNotIn("context.read", c.capabilities)
            self.assertNotIn("media.fetch", c.capabilities)

            captured = []

            async def fake_call(method, params=None, timeout=30.0):
                captured.append((method, params))
                return {"results": []}

            with patch.object(c, "call", new=AsyncMock(side_effect=fake_call)):
                await c.push_event(event_id="e1", text="hi", thread_id="t1", sender_id="u1")
            self.assertEqual(captured[0][0], "inbox/push")
            self.assertEqual(captured[0][1]["events"][0]["type"], "im.message.created")

        asyncio.run(_run())

    def test_context_read_handler_can_call_rpc_without_deadlocking(self):
        from yi_connector import YcpConnector

        async def _run():
            c = YcpConnector(name="unit-ctx")
            sent_frames = []

            async def fake_send(raw: str) -> None:
                msg = json.loads(raw)
                sent_frames.append(msg)
                # Simulate daemon immediately answering kv/get while context/read is in flight
                if msg.get("method") == "kv/get":
                    asyncio.create_task(
                        c._dispatch_frame(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"value": "Alice"}}))
                    )

            c._send_fn = fake_send

            @c.on_context
            async def handle_ctx(params):
                name = await c.kv_get("user:1")
                return {"messages": [{"id": "m1", "sender": {"id": "1", "name": name}, "text": "ok"}]}

            await c._dispatch_frame(json.dumps({"jsonrpc": "2.0", "id": 99, "method": "context/read", "params": {"threadId": "t1"}}))
            if c._bg_tasks:
                await asyncio.wait_for(asyncio.gather(*list(c._bg_tasks)), timeout=3.0)

            responses = [f for f in sent_frames if f.get("id") == 99]
            self.assertEqual(len(responses), 1)
            self.assertEqual(responses[0]["result"]["messages"][0]["sender"]["name"], "Alice")

        asyncio.run(_run())

    def test_call_cleans_up_pending_on_send_error_and_ipv6_host_formatting(self):
        from yi_connector import YcpConnector, _format_host_for_url

        self.assertEqual(_format_host_for_url("::1"), "[::1]")
        self.assertEqual(_format_host_for_url("[::1]"), "[::1]")
        self.assertEqual(_format_host_for_url("127.0.0.1"), "127.0.0.1")

        async def _run():
            c = YcpConnector(name="unit-pending")

            async def failing_send(_raw: str) -> None:
                raise ConnectionError("broken pipe")

            c._send_fn = failing_send
            with self.assertRaises(ConnectionError):
                await c.call("ping", {})
            self.assertEqual(len(c._pending), 0)

        asyncio.run(_run())

    def test_ws_client_fragments_large_payloads(self):
        from yi_connector import WS_MAX_SEND_FRAME_BYTES, _StdlibWsClient

        async def _run():
            received_frames = []
            server_done = asyncio.Event()

            async def handle_client(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                try:
                    # Read raw RFC 6455 frames directly to verify fragmentation opcodes and FIN bits
                    chunks = []
                    while True:
                        hdr = await reader.readexactly(2)
                        fin = (hdr[0] & 0x80) != 0
                        opcode = hdr[0] & 0x0F
                        masked = (hdr[1] & 0x80) != 0
                        length = hdr[1] & 0x7F
                        if length == 126:
                            length = int.from_bytes(await reader.readexactly(2), "big")
                        elif length == 127:
                            length = int.from_bytes(await reader.readexactly(8), "big")
                        mask = await reader.readexactly(4) if masked else b""
                        data = await reader.readexactly(length)
                        if masked:
                            mask_rep = (mask * ((length + 3) // 4))[:length]
                            data = (int.from_bytes(data, "big") ^ int.from_bytes(mask_rep, "big")).to_bytes(length, "big") if length else b""
                        received_frames.append((fin, opcode, len(data)))
                        chunks.append(data)
                        if fin:
                            break
                    self.assertEqual(b"".join(chunks).decode("utf-8"), payload)
                finally:
                    server_done.set()
                    writer.close()
                    await writer.wait_closed()

            payload = "A" * (WS_MAX_SEND_FRAME_BYTES * 2 + 12345)
            srv = await asyncio.start_server(handle_client, "127.0.0.1", 0)
            port = srv.sockets[0].getsockname()[1]
            try:
                r, w = await asyncio.open_connection("127.0.0.1", port)
                ws = _StdlibWsClient(r, w)
                await ws.send_text(payload)
                await asyncio.wait_for(server_done.wait(), timeout=5.0)
                self.assertEqual(len(received_frames), 3)
                self.assertEqual(received_frames[0], (False, 0x1, WS_MAX_SEND_FRAME_BYTES))
                self.assertEqual(received_frames[1], (False, 0x0, WS_MAX_SEND_FRAME_BYTES))
                self.assertEqual(received_frames[2], (True, 0x0, 12345))
                w.close()
                await w.wait_closed()
            finally:
                srv.close()
                await srv.wait_closed()

        asyncio.run(_run())


class TestFeishuBotHelpers(unittest.TestCase):
    def test_parse_post_and_attachments(self):
        content = json.dumps({
            "zh_cn": {
                "title": "P0 Alert",
                "content": [[
                    {"tag": "text", "text": "Service down "},
                    {"tag": "img", "image_key": "img_v2_abc"},
                ]],
            }
        })
        text, atts = feishu_bot.parse_feishu_message("post", content, "om_999")
        self.assertIn("P0 Alert", text)
        self.assertIn("Service down", text)
        self.assertEqual(len(atts), 1)
        self.assertEqual(atts[0]["fetchRef"], "om_999|img_v2_abc|image")

    def test_build_confirm_card(self):
        card = feishu_bot.build_confirm_card(
            "Ops Bot",
            "bot_1",
            {
                "interactionId": "int_123",
                "title": "Restart prod",
                "summary": "Restart checkout service?",
                "options": [
                    {"id": "allow_once", "label": "Approve", "style": "primary"},
                    {"id": "allow_always", "label": "Always", "style": "default"},
                    {"id": "reject", "label": "Reject", "style": "danger"},
                ],
            },
        )
        self.assertEqual(card["header"]["template"], "blue")
        action_blk = [el for el in card["elements"] if el["tag"] == "action"][0]
        self.assertEqual(len(action_blk["actions"]), 3)
        self.assertEqual(action_blk["actions"][0]["value"]["decision"], "allow_once")
        self.assertEqual(action_blk["actions"][1]["value"]["decision"], "allow_always")
        self.assertEqual(action_blk["actions"][2]["value"]["decision"], "reject")


class TestFeishuPersonalConfirmParser(unittest.TestCase):
    def test_confirm_commands(self):
        self.assertEqual(
            feishu_personal.parse_text_confirmation("确认 #int_abc123"),
            ("int_abc123", "allow_once", None, None),
        )
        self.assertEqual(
            feishu_personal.parse_text_confirmation("总是允许 int_abc123"),
            ("int_abc123", "allow_always", None, None),
        )
        self.assertEqual(
            feishu_personal.parse_text_confirmation("拒绝 #int_abc123 先别发"),
            ("int_abc123", "reject", None, "先别发"),
        )
        self.assertEqual(
            feishu_personal.parse_text_confirmation("选择 #int_abc123 2 顺便跑测试"),
            ("int_abc123", "option", "opt_2", "顺便跑测试"),
        )
        self.assertEqual(
            feishu_personal.parse_text_confirmation("option #int_abc123 deploy_canary ship it"),
            ("int_abc123", "option", "deploy_canary", "ship it"),
        )
        self.assertEqual(
            feishu_personal.parse_text_confirmation("option #int_abc123 opt_2"),
            ("int_abc123", "option", "opt_2", None),
        )
        self.assertIsNone(feishu_personal.parse_text_confirmation("今天中午吃什么"))


class TestEmbeddedMcpServer(unittest.TestCase):
    def test_local_mcp_http_server_roundtrip(self):
        import asyncio
        import urllib.error
        import urllib.request
        from yi_connector import LocalMcpHttpServer, McpToolSpec

        async def _run():
            async def echo_fn(args):
                return {"echoed": args.get("msg", "")}

            srv = LocalMcpHttpServer(
                "unit_mcp",
                "1.0.0",
                "Unit test MCP",
                {
                    "unit_echo": McpToolSpec(
                        name="unit_echo",
                        description="Echo a message",
                        read_only=True,
                        destructive=False,
                        input_schema={"type": "object", "properties": {"msg": {"type": "string"}}},
                        handler=echo_fn,
                    )
                },
            )
            ref = srv.start(asyncio.get_running_loop())
            try:
                url = ref["url"]
                auth = ref["headers"]["Authorization"]

                # Missing auth must return 401
                req_noauth = urllib.request.Request(url, data=b'{"jsonrpc":"2.0","id":1,"method":"tools/list"}', method="POST")
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    await asyncio.to_thread(urllib.request.urlopen, req_noauth)
                self.assertEqual(ctx.exception.code, 401)

                def _post(body):
                    r = urllib.request.Request(
                        url,
                        data=json.dumps(body).encode("utf-8"),
                        headers={"Content-Type": "application/json", "Authorization": auth},
                        method="POST",
                    )
                    with urllib.request.urlopen(r, timeout=5) as resp:
                        return json.loads(resp.read().decode("utf-8"))

                # tools/list returns MCP annotations
                tl = await asyncio.to_thread(_post, {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
                tools = tl["result"]["tools"]
                self.assertEqual(len(tools), 1)
                self.assertEqual(tools[0]["name"], "unit_echo")
                self.assertEqual(tools[0]["annotations"]["readOnlyHint"], True)

                # tools/call invokes async handler
                tc = await asyncio.to_thread(
                    _post,
                    {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "unit_echo", "arguments": {"msg": "hi mcp"}}},
                )
                self.assertEqual(tc["result"]["isError"], False)
                self.assertIn("hi mcp", tc["result"]["content"][0]["text"])
            finally:
                await asyncio.to_thread(srv.close)

        asyncio.run(_run())

    def test_local_mcp_close_cancels_inflight_tool_without_deadlock(self):
        import time
        import urllib.request
        from yi_connector import LocalMcpHttpServer, McpToolSpec

        async def _run():
            started = asyncio.Event()

            async def slow_fn(_args):
                started.set()
                await asyncio.sleep(30)
                return {"done": True}

            srv = LocalMcpHttpServer(
                "unit_slow_mcp",
                "1.0.0",
                "Slow MCP",
                {"slow_tool": McpToolSpec(name="slow_tool", description="Slow", handler=slow_fn)},
            )
            ref = srv.start(asyncio.get_running_loop())
            url = ref["url"]
            auth = ref["headers"]["Authorization"]

            def _call_slow():
                req = urllib.request.Request(
                    url,
                    data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "slow_tool", "arguments": {}}}).encode("utf-8"),
                    headers={"Content-Type": "application/json", "Authorization": auth},
                    method="POST",
                )
                try:
                    with urllib.request.urlopen(req, timeout=5) as resp:
                        return json.loads(resp.read().decode("utf-8"))
                except Exception:
                    return None

            req_task = asyncio.create_task(asyncio.to_thread(_call_slow))
            await asyncio.wait_for(started.wait(), timeout=3.0)
            t0 = time.monotonic()
            await asyncio.wait_for(asyncio.to_thread(srv.close), timeout=3.0)
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 2.5)
            await asyncio.wait_for(req_task, timeout=3.0)

        asyncio.run(_run())


class TestYcpProtocolContracts(unittest.TestCase):
    def test_openrpc_and_schema_contracts(self):
        proto_dir = ROOT.parent / "protocol" / "ycp-v1"
        openrpc = json.loads((proto_dir / "openrpc.json").read_text(encoding="utf-8"))
        schema = json.loads((proto_dir / "schemas" / "ycp-v1.schema.json").read_text(encoding="utf-8"))

        ctx_method = [m for m in openrpc["methods"] if m["name"] == "context/read"][0]
        ctx_props = ctx_method["params"][0]["schema"]["properties"]
        self.assertIn("channelId", ctx_props)
        msg_schema = ctx_method["result"]["schema"]["properties"]["messages"]["items"]
        self.assertIn("occurredAt", msg_schema["required"])
        self.assertIn("occurredAt", msg_schema["properties"])
        self.assertNotIn("at", msg_schema["required"])

        mcp_transports = schema["$defs"]["McpServerRef"]["properties"]["transport"]["enum"]
        self.assertEqual(mcp_transports, ["http", "stdio"])
        self.assertNotIn("sse", mcp_transports)

        inter_kinds = schema["$defs"]["InteractionPayload"]["properties"]["kind"]["enum"]
        self.assertIn("send", inter_kinds)
        self.assertIn("upgrade_worktree", inter_kinds)

    def test_manifest_id_pattern_rejects_leading_dash_or_underscore(self):
        proto_dir = ROOT.parent / "protocol" / "ycp-v1"
        schema = json.loads((proto_dir / "schemas" / "ycp-v1.schema.json").read_text(encoding="utf-8"))
        pattern = schema["$defs"]["ConnectorManifest"]["properties"]["id"]["pattern"]
        self.assertEqual(pattern, "^[a-z0-9][a-z0-9_-]{0,63}$")
        rx = re.compile(pattern)
        for valid in ("a", "feishu-bot", "feishu_personal", "my-app_01", "a" * 64):
            self.assertIsNotNone(rx.fullmatch(valid), f"Expected {valid!r} to match {pattern}")
        for invalid in ("", "-bad", "_bad", "Upper", "a" * 65, "../escape", "bad/id", "bad id"):
            self.assertIsNone(rx.fullmatch(invalid), f"Expected {invalid!r} to be rejected by {pattern}")

    def test_example_echo_uses_canonical_channel_types(self):
        tool = example_echo.conn._mcp_tools["echo_simulate_event"]
        ch_enum = tool.input_schema["properties"]["channelType"]["enum"]
        self.assertNotIn("channel", ch_enum)
        self.assertEqual(ch_enum, ["dm", "group"])

        async def _run():
            captured = []

            async def fake_push(**kwargs):
                captured.append(kwargs)
                return {"results": [{"status": "accepted"}]}

            with patch.object(example_echo.conn, "push_event", new=AsyncMock(side_effect=fake_push)):
                await example_echo.tool_simulate_event({"text": "hi", "channelType": "channel"})
                await example_echo.tool_simulate_event({"text": "dm hi", "channelType": "dm"})
            self.assertEqual(captured[0]["channel_type"], "group")
            self.assertEqual(captured[1]["channel_type"], "dm")

        asyncio.run(_run())

    def test_conformance_ws_fragmentation_and_rpc_response_matching(self):
        def _server_frame(opcode: int, payload: bytes, *, fin: bool = True) -> bytes:
            b1 = (0x80 if fin else 0x00) | (opcode & 0x0F)
            n = len(payload)
            if n < 126:
                hdr = bytes([b1, n])
            elif n < 65536:
                hdr = bytes([b1, 126]) + struct.pack("!H", n)
            else:
                hdr = bytes([b1, 127]) + struct.pack("!Q", n)
            return hdr + payload

        # 1. MinimalWsClient.recv_text reassembles fragmented text with interleaved ping & pong
        s1, s2 = socket.socketpair()
        try:
            client = object.__new__(conformance_mod.MinimalWsClient)
            client.sock = s1
            client.buf = b""
            s2.sendall(
                _server_frame(0x1, b'{"hello":', fin=False)
                + _server_frame(0x9, b"hb", fin=True)
                + _server_frame(0xA, b"ignored", fin=True)
                + _server_frame(0x0, b' "world"}', fin=True)
            )
            msg = client.recv_text()
            self.assertEqual(msg, '{"hello": "world"}')
            # Verify Pong was sent back to server
            pong = s2.recv(64)
            self.assertEqual(pong[0], 0x8A)
            self.assertEqual(pong[1] & 0x7F, 2)

            # Reject binary frame and orphan continuation frame cleanly
            s2.sendall(_server_frame(0x2, b"\x00\x01", fin=False))
            with self.assertRaises(ValueError):
                client.recv_text()
            s2.sendall(_server_frame(0x0, b"orphan", fin=True))
            with self.assertRaises(ValueError):
                client.recv_text()
        finally:
            s1.close()
            s2.close()

        # 2. RpcSession.call ignores server requests carrying the same id ("method" in frame)
        class _FakeWs:
            def __init__(self, frames):
                self._frames = list(frames)
                self.sent = []

            def send_text(self, text: str) -> None:
                self.sent.append(json.loads(text))

            def recv_text(self) -> str:
                return self._frames.pop(0)

        fake_ws = _FakeWs([
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": "context/read", "params": {"threadId": "t1"}}),
            json.dumps({"jsonrpc": "2.0", "method": "notifications/bindings/updated", "params": {"bindings": []}}),
            json.dumps({"jsonrpc": "2.0", "id": 1, "result": {"serverTime": 12345}}),
        ])
        rpc = conformance_mod.RpcSession(fake_ws)
        resp = rpc.call("ping")
        self.assertEqual(resp["result"]["serverTime"], 12345)
        self.assertEqual(len(rpc.notifications), 2)
        self.assertEqual(rpc.notifications[0]["method"], "context/read")


class TestReviewFixesCoverage(unittest.TestCase):
    def test_feishu_bot_media_kind_and_malformed_payload_guards(self):
        # "media" message type must map to canonical YCP "video" kind
        text, atts = feishu_bot.parse_feishu_message(
            "media",
            json.dumps({"file_key": "file_v3_123", "file_name": "demo.mp4"}),
            "om_vid1",
        )
        self.assertEqual(len(atts), 1)
        self.assertEqual(atts[0]["kind"], "video")
        self.assertNotEqual(atts[0]["kind"], "media")
        self.assertIn("demo.mp4", text)

        # Non-dict JSON message content must never raise AttributeError
        for raw in ("null", "[1, 2, 3]", "123", '"plain-str"'):
            for mtype in ("text", "post", "image", "file", "audio", "media", "interactive"):
                parsed_text, parsed_atts = feishu_bot.parse_feishu_message(mtype, raw, "om_bad")
                self.assertIsInstance(parsed_text, str)
                self.assertEqual(parsed_atts, [])

        # Malformed post sections/elements and interactive header must never raise AttributeError
        bad_post = json.dumps({
            "zh_cn": "not-a-dict",
            "en_us": {
                "title": "Recovered",
                "content": ["not-a-list", ["not-a-dict", None, {"tag": "text", "text": "ok"}]],
            },
        })
        post_text, _ = feishu_bot.parse_feishu_message("post", bad_post, "om_p1")
        self.assertIn("Recovered", post_text)
        self.assertIn("ok", post_text)

        bad_post2 = json.dumps({"title": "OnlyTitle", "content": "not-a-list"})
        post_text2, _ = feishu_bot.parse_feishu_message("post", bad_post2, "om_p2")
        self.assertEqual(post_text2, "OnlyTitle")

        bad_card = json.dumps({"header": ["not", "a", "dict"]})
        card_text, _ = feishu_bot.parse_feishu_message("interactive", bad_card, "om_c1")
        self.assertIn("header", card_text)

        # Malformed event header / event / mentions / action payloads in handle_feishu_event
        async def _run():
            self.assertEqual(await feishu_bot.handle_feishu_event({"header": "bad", "event": "bad"}), {})
            self.assertEqual(await feishu_bot.handle_feishu_event({"header": ["bad"], "event": 123}), {})
            with patch.object(feishu_bot.feishu, "resolve_user_name", new=AsyncMock(return_value="U")), \
                 patch.object(feishu_bot.conn, "push_event", new=AsyncMock(return_value={})):
                await feishu_bot.handle_feishu_event({
                    "header": {"event_type": "im.message.receive_v1"},
                    "event": {
                        "sender": {"sender_id": "not-a-dict", "sender_type": "user"},
                        "message": {
                            "message_id": "om_m1",
                            "chat_id": "oc_1",
                            "message_type": "text",
                            "content": '{"text":"hi @_user_1"}',
                            "mentions": [{"key": "@_user_1", "name": "Bot", "id": "not-a-dict"}, "bad"],
                            "create_time": "not-an-int",
                        },
                    },
                })
                await feishu_bot.handle_feishu_event({
                    "header": {"event_type": "im.message.receive_v1"},
                    "event": {"sender": "bad", "message": {"message_id": "om_m2", "mentions": "not-a-list"}},
                })

            # _dispatch_data_frame with non-dict header must not raise AttributeError
            acks = []

            class _FakeWs:
                async def send_binary(self, data: bytes) -> None:
                    acks.append(json.loads(feishu_frame.Frame.decode(data).payload.decode("utf-8")))

            f = feishu_frame.Frame(seq_id=1, log_id=1, service=1, method=1)
            await feishu_bot._dispatch_data_frame(_FakeWs(), f, json.dumps({"header": ["bad"], "event": {}}).encode("utf-8"))
            self.assertEqual(acks[-1]["code"], 200)

        asyncio.run(_run())

    def test_feishu_bot_card_action_string_value_and_check_config_http_error(self):
        async def _run():
            recorded = []

            async def fake_resolve(**kwargs):
                recorded.append(kwargs)
                return {"status": "resolved"}

            val_str = json.dumps({
                "interactionId": "int_str_1",
                "botId": "bot_str_1",
                "decision": "allow_once",
                "optionId": "allow_once",
            })
            ev = {
                "header": {"event_type": "card.action.trigger"},
                "event": {
                    "operator": {"open_id": "ou_owner"},
                    "action": {"value": val_str},
                },
            }
            orig_cfg = dict(feishu_bot.conn.config)
            try:
                feishu_bot.conn.config = {"ownerOpenId": "ou_owner"}
                with patch.object(feishu_bot.feishu, "resolve_user_name", new=AsyncMock(return_value="Owner")), \
                     patch.object(feishu_bot.conn, "resolve_interaction", new=AsyncMock(side_effect=fake_resolve)):
                    res = await feishu_bot.handle_feishu_event(ev)
                    self.assertEqual(res["toast"]["type"], "success")
                    self.assertEqual(recorded[-1]["interaction_id"], "int_str_1")
                    self.assertEqual(recorded[-1]["bot_id"], "bot_str_1")

                    # Invalid JSON / non-dict string action.value must not raise
                    ev["event"]["action"]["value"] = "[1, 2, 3]"
                    res2 = await feishu_bot.handle_feishu_event(ev)
                    self.assertEqual(res2["toast"]["type"], "info")
                    ev["event"]["action"]["value"] = "{not-json"
                    res3 = await feishu_bot.handle_feishu_event(ev)
                    self.assertEqual(res3["toast"]["type"], "info")
            finally:
                feishu_bot.conn.config = orig_cfg

        asyncio.run(_run())

        # --check-config surfaces Feishu 4xx JSON code/msg details from HTTPError
        orig_cfg = dict(feishu_bot.conn.config)
        try:
            feishu_bot.conn.config = {"appId": "cli_bad", "appSecret": "sec_bad", "domain": "https://open.feishu.cn"}
            err_fp = io.BytesIO(json.dumps({"code": 10003, "msg": "invalid app_id"}).encode("utf-8"))
            http_err = urllib.error.HTTPError(
                "https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal",
                400,
                "Bad Request",
                {},
                err_fp,
            )
            buf = io.StringIO()
            with patch.object(feishu_bot._NO_REDIRECT_OPENER, "open", side_effect=http_err), \
                 contextlib.redirect_stdout(buf):
                rc = feishu_bot._check_config()
            self.assertEqual(rc, 1)
            out = json.loads(buf.getvalue())
            self.assertFalse(out["ok"])
            self.assertIn("invalid app_id", out["error"])
            self.assertIn("10003", out["error"])
        finally:
            feishu_bot.conn.config = orig_cfg

    def test_feishu_personal_resolve_isolation_server_shutdown_and_health_check(self):
        # 1. Error resolving on bot_1 must not abort resolution for bot_2
        async def _run():
            calls = []

            async def fake_resolve(**kwargs):
                calls.append(kwargs["bot_id"])
                if kwargs["bot_id"] == "bot_1":
                    raise RuntimeError("bot_1 rpc failed")
                return {"status": "resolved", "interaction": {"id": "int_multi1"}}

            orig_cfg = dict(feishu_personal.conn.config)
            orig_bindings = list(feishu_personal.conn.bindings)
            try:
                feishu_personal.conn.config = {"bridgeSecret": "s3cr3t"}
                feishu_personal.conn.bindings = [
                    {"botId": "bot_1", "enabled": True},
                    {"botId": "bot_2", "enabled": True},
                ]
                with patch.object(feishu_personal.conn, "resolve_interaction", new=AsyncMock(side_effect=fake_resolve)), \
                     patch.object(feishu_personal.conn, "push_event", new=AsyncMock()) as push_mock:
                    res = await feishu_personal.process_ingest({
                        "senderId": "u_owner",
                        "text": "approve #int_multi1",
                    })
                self.assertEqual(calls, ["bot_1", "bot_2"])
                self.assertTrue(res.get("interceptedConfirmation"))
                push_mock.assert_not_called()
            finally:
                feishu_personal.conn.config = orig_cfg
                feishu_personal.conn.bindings = orig_bindings

        asyncio.run(_run())

        # 2. BridgeHttpServer attributes, timeout, /health connector field, and shutdown_http_server
        self.assertTrue(feishu_personal.BridgeHttpServer.daemon_threads)
        self.assertFalse(feishu_personal.BridgeHttpServer.block_on_close)
        self.assertEqual(feishu_personal.BridgeHttpHandler.timeout, 15.0)

        fake_srv = MagicMock()
        orig_started = feishu_personal._http_started
        orig_server = feishu_personal._http_server
        try:
            feishu_personal._http_started = True
            feishu_personal._http_server = fake_srv
            feishu_personal.shutdown_http_server()
            fake_srv.shutdown.assert_called_once()
            fake_srv.server_close.assert_called_once()
            self.assertFalse(feishu_personal._http_started)
            self.assertIsNone(feishu_personal._http_server)
        finally:
            feishu_personal._http_started = orig_started
            feishu_personal._http_server = orig_server

        # 3. /health returns connector="feishu-personal" and unrelated HTTP 200 service fails _check_config
        class _ForeignHealthHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                return

            def do_GET(self):
                body = b'{"ok": true, "service": "something-else"}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        orig_cfg = dict(feishu_personal.conn.config)
        foreign_srv = ThreadingHTTPServer(("127.0.0.1", 0), _ForeignHealthHandler)
        foreign_port = foreign_srv.server_address[1]
        threading.Thread(target=foreign_srv.serve_forever, daemon=True).start()
        try:
            feishu_personal.conn.config = {"bridgeSecret": "s3cr3t", "listenPort": foreign_port}
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = feishu_personal._check_config()
            self.assertEqual(rc, 1)
            out = json.loads(buf.getvalue())
            self.assertFalse(out["ok"])
            self.assertIn("another service", out["error"])
        finally:
            feishu_personal.conn.config = orig_cfg
            foreign_srv.shutdown()
            foreign_srv.server_close()

        # 4. Windows socket probe in _check_config must NOT set SO_REUSEADDR
        setsockopt_calls = []

        class _FakeSocket:
            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def setsockopt(self, level, optname, value):
                setsockopt_calls.append((level, optname, value))

            def bind(self, addr):
                return None

        orig_cfg = dict(feishu_personal.conn.config)
        try:
            feishu_personal.conn.config = {"bridgeSecret": "s3cr3t", "listenPort": 19825}
            with patch.object(feishu_personal.sys, "platform", "win32"), \
                 patch.object(socket, "socket", return_value=_FakeSocket()), \
                 contextlib.redirect_stdout(io.StringIO()):
                rc = feishu_personal._check_config()
            self.assertEqual(rc, 0)
            for _lvl, opt, _val in setsockopt_calls:
                self.assertNotEqual(opt, socket.SO_REUSEADDR)
        finally:
            feishu_personal.conn.config = orig_cfg

    def test_python_sdk_disconnect_stop_connect_timeout_binary_frames_and_sanitization(self):
        from yi_connector import (
            LocalMcpHttpServer,
            McpToolSpec,
            YcpConnector,
            _StdlibWsClient,
            _sanitize_mcp_server_name,
        )

        # 1. Sanitize _mcp_server_name
        self.assertEqual(_sanitize_mcp_server_name("My Bot! (v2)"), "My_Bot_v2")
        self.assertEqual(_sanitize_mcp_server_name("!!!"), "connector")
        self.assertEqual(_sanitize_mcp_server_name("   ", fallback="good-name"), "good-name")
        self.assertEqual(len(_sanitize_mcp_server_name("a" * 100)), 64)
        c_san = YcpConnector(name="My Bad/Name!", mcp_server_name="   ***   ")
        self.assertRegex(c_san._mcp_server_name, r"^[A-Za-z0-9_-]{1,64}$")
        self.assertEqual(c_san._mcp_server_name, "My_Bad_Name")

        async def _run():
            # 2. stop() fails pending calls immediately
            c = YcpConnector(name="unit-stop")
            c._send_fn = AsyncMock()
            call_task = asyncio.create_task(c.call("initialize", {}, timeout=15.0))
            await asyncio.sleep(0.02)
            t0 = time.monotonic()
            c.stop()
            with self.assertRaises(ConnectionError):
                await call_task
            self.assertLess(time.monotonic() - t0, 1.0)

            # 2b. WS read_loop exit (peer closes immediately after upgrade) fails handshake immediately
            async def close_after_upgrade(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                try:
                    hdr = await reader.readuntil(b"\r\n\r\n")
                    key = ""
                    for line in hdr.decode("latin1").split("\r\n"):
                        if line.lower().startswith("sec-websocket-key:"):
                            key = line.split(":", 1)[1].strip()
                    from yi_connector import WS_MAGIC
                    import hashlib
                    accept = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode("ascii")).digest()).decode("ascii")
                    writer.write(
                        f"HTTP/1.1 101 Switching Protocols\r\n"
                        f"Upgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n".encode("ascii")
                    )
                    await writer.drain()
                    # Immediately close without responding to initialize
                finally:
                    writer.close()
                    await writer.wait_closed()

            ws_drop_srv = await asyncio.start_server(close_after_upgrade, "127.0.0.1", 0)
            ws_drop_port = ws_drop_srv.sockets[0].getsockname()[1]
            c_drop = YcpConnector(name="unit-ws-drop", gateway_url=f"ws://127.0.0.1:{ws_drop_port}/ycp/v1", transport="ws")
            try:
                orig_fail = c_drop._fail_pending
                fail_seen = asyncio.Event()

                def track_fail(exc):
                    first = not fail_seen.is_set()
                    fail_seen.set()
                    orig_fail(exc)
                    if first:
                        c_drop.stop()

                c_drop._fail_pending = track_fail
                t0 = time.monotonic()
                await asyncio.wait_for(c_drop.run(), timeout=2.0)
                self.assertTrue(fail_seen.is_set())
                self.assertLess(time.monotonic() - t0, 1.5)
            finally:
                ws_drop_srv.close()
                await ws_drop_srv.wait_closed()

            # 3. WS connect timeout fires promptly when handshake stalls
            stall_events = []

            async def stall_handler(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                ev = asyncio.Event()
                stall_events.append((ev, writer))
                await ev.wait()

            srv = await asyncio.start_server(stall_handler, "127.0.0.1", 0)
            port = srv.sockets[0].getsockname()[1]
            try:
                t0 = time.monotonic()
                with self.assertRaises((asyncio.TimeoutError, TimeoutError)):
                    await _StdlibWsClient.connect(f"ws://127.0.0.1:{port}/ycp/v1", timeout=0.15)
                self.assertLess(time.monotonic() - t0, 1.5)
            finally:
                for ev, w in stall_events:
                    ev.set()
                    w.close()
                srv.close()
                await srv.wait_closed()

            # 4. recv_text rejects binary fragmented frames and orphan continuations cleanly
            def _srv_frame(opcode: int, payload: bytes, *, fin: bool = True) -> bytes:
                b1 = (0x80 if fin else 0x00) | (opcode & 0x0F)
                return bytes([b1, len(payload)]) + payload

            async def _make_ws_pair():
                connected = asyncio.Future()

                async def on_conn(r, w):
                    if not connected.done():
                        connected.set_result((r, w))

                s = await asyncio.start_server(on_conn, "127.0.0.1", 0)
                p = s.sockets[0].getsockname()[1]
                cr, cw = await asyncio.open_connection("127.0.0.1", p)
                sr, sw = await connected
                return s, _StdlibWsClient(cr, cw), sr, sw

            s_ws, ws_cli, sr, sw = await _make_ws_pair()
            try:
                sw.write(_srv_frame(0x2, b"\xde\xad", fin=False) + _srv_frame(0x0, b"leak", fin=True))
                await sw.drain()
                with self.assertRaises(ValueError):
                    await ws_cli.recv_text()
            finally:
                await ws_cli.close()
                sw.close()
                await sw.wait_closed()
                s_ws.close()
                await s_ws.wait_closed()

            s_ws2, ws_cli2, sr2, sw2 = await _make_ws_pair()
            try:
                # Fragmented text with interleaved ping works cleanly
                sw2.write(
                    _srv_frame(0x1, b"part1-", fin=False)
                    + _srv_frame(0x9, b"hi", fin=True)
                    + _srv_frame(0x0, b"part2", fin=True)
                )
                await sw2.drain()
                self.assertEqual(await ws_cli2.recv_text(), "part1-part2")

                # Orphan continuation frame rejected
                sw2.write(_srv_frame(0x0, b"orphan", fin=True))
                await sw2.drain()
                with self.assertRaises(ValueError):
                    await ws_cli2.recv_text()
            finally:
                await ws_cli2.close()
                sw2.close()
                await sw2.wait_closed()
                s_ws2.close()
                await s_ws2.wait_closed()

            # 5. YCP non-dict params return -32602 instead of AttributeError
            c_rpc = YcpConnector(name="unit-params")
            sent = []

            async def capture_send(raw: str):
                sent.append(json.loads(raw))

            c_rpc._send_fn = capture_send
            await c_rpc._dispatch_frame(json.dumps({"jsonrpc": "2.0", "id": 7, "method": "context/read", "params": [1, 2]}))
            await c_rpc._dispatch_frame(json.dumps({"jsonrpc": "2.0", "method": "notifications/bindings/updated", "params": "bad"}))
            if c_rpc._bg_tasks:
                await asyncio.wait_for(asyncio.gather(*list(c_rpc._bg_tasks)), timeout=2.0)
            self.assertEqual(len(sent), 1)
            self.assertEqual(sent[0]["id"], 7)
            self.assertEqual(sent[0]["error"]["code"], -32602)

            # 6. Stdio read_loop EOF fails handshake immediately & daemon thread unblocks stop()
            class _EofStdin:
                def readline(self) -> str:
                    return ""

            c_eof = YcpConnector(name="unit-stdio-eof", transport="stdio")
            t0 = time.monotonic()
            with patch.object(sys, "stdin", _EofStdin()), patch.object(sys, "stdout", io.StringIO()):
                with self.assertRaises(ConnectionError):
                    await c_eof.run()
            self.assertLess(time.monotonic() - t0, 1.5)

            unblock_stdin = threading.Event()

            class _BlockingStdin:
                def readline(self) -> str:
                    unblock_stdin.wait(timeout=5.0)
                    return ""

            c_blk = YcpConnector(name="unit-stdio-stop", transport="stdio")
            try:
                with patch.object(sys, "stdin", _BlockingStdin()), patch.object(sys, "stdout", io.StringIO()):
                    run_task = asyncio.create_task(c_blk.run())
                    await asyncio.sleep(0.05)
                    t0 = time.monotonic()
                    c_blk.stop()
                    with self.assertRaises(ConnectionError):
                        await asyncio.wait_for(run_task, timeout=1.5)
                    self.assertLess(time.monotonic() - t0, 1.0)
            finally:
                unblock_stdin.set()

            # 7. LocalMcpHttpServer validates dict params/arguments (-32602) and cancels fut on timeout
            cancelled_ev = asyncio.Event()

            async def hanging_tool(_args):
                try:
                    await asyncio.sleep(30)
                except asyncio.CancelledError:
                    cancelled_ev.set()
                    raise

            mcp_srv = LocalMcpHttpServer(
                "bad/name!",
                "1.0.0",
                "Timeout and validation MCP",
                {"hang": McpToolSpec(name="hang", description="Hangs", handler=hanging_tool)},
                tool_timeout=0.15,
            )
            self.assertEqual(mcp_srv.server_name, "bad_name")
            ref = mcp_srv.start(asyncio.get_running_loop())
            try:
                url = ref["url"]
                auth = ref["headers"]["Authorization"]

                def _post(body):
                    req = urllib.request.Request(
                        url,
                        data=json.dumps(body).encode("utf-8"),
                        headers={"Content-Type": "application/json", "Authorization": auth},
                        method="POST",
                    )
                    with urllib.request.urlopen(req, timeout=5) as resp:
                        return json.loads(resp.read().decode("utf-8"))

                # Non-dict params -> -32602
                r1 = await asyncio.to_thread(_post, {"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": ["bad"]})
                self.assertEqual(r1["error"]["code"], -32602)

                # Non-dict arguments -> -32602
                r2 = await asyncio.to_thread(
                    _post,
                    {"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "hang", "arguments": [1, 2]}},
                )
                self.assertEqual(r2["error"]["code"], -32602)

                # Tool timeout explicitly cancels the future on the event loop
                r3 = await asyncio.to_thread(
                    _post,
                    {"jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": {"name": "hang", "arguments": {}}},
                )
                self.assertTrue(r3["result"]["isError"])
                await asyncio.wait_for(cancelled_ev.wait(), timeout=2.0)
            finally:
                await asyncio.to_thread(mcp_srv.close)

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
