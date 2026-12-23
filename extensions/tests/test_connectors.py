#!/usr/bin/env python3
"""Unit tests for the Python YCP SDK, Feishu protobuf Frame codec, card builders, and Personal Feishu confirmation parser."""

import asyncio
import base64
import collections
import contextlib
import http.client
import importlib.util
import io
import json
import os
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
        self.assertIn("task_ready", inter_kinds)
        self.assertIn("upgrade_worktree", inter_kinds)

    def test_manifest_id_pattern_rejects_leading_dash_or_underscore(self):
        proto_dir = ROOT.parent / "protocol" / "ycp-v1"
        schema = json.loads((proto_dir / "schemas" / "ycp-v1.schema.json").read_text(encoding="utf-8"))
        pattern = schema["$defs"]["ConnectorManifest"]["properties"]["id"]["pattern"]
        self.assertEqual(pattern, "^[a-z0-9][a-z0-9_-]{0,63}$")
        rx = re.compile(pattern)
        for valid in ("a", "feishu-bot", "custom_connector", "my-app_01", "a" * 64):
            self.assertIsNotNone(rx.fullmatch(valid), f"Expected {valid!r} to match {pattern}")
        for invalid in ("", "-bad", "_bad", "Upper", "a" * 65, "../escape", "bad/id", "bad id"):
            self.assertIsNone(rx.fullmatch(invalid), f"Expected {invalid!r} to be rejected by {pattern}")

    def test_official_manifests_provide_complete_zh_i18n_and_schema_contract(self):
        proto_dir = ROOT.parent / "protocol" / "ycp-v1"
        schema = json.loads((proto_dir / "schemas" / "ycp-v1.schema.json").read_text(encoding="utf-8"))
        manifest_props = schema["$defs"]["ConnectorManifest"]["properties"]
        self.assertIn("i18n", manifest_props)
        self.assertIn("ConnectorManifestI18n", schema["$defs"])
        self.assertIn("ConnectorSetupI18n", schema["$defs"])

        official_ids = ("email", "example-echo", "feishu-bot", "gitlab", "jira", "webhook", "wechat-ilink")
        for cid in official_ids:
            manifest = json.loads((ROOT / "connectors" / cid / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["id"], cid)
            zh_meta = manifest.get("i18n", {}).get("zh")
            self.assertIsInstance(zh_meta, dict, f"{cid}: missing i18n.zh")
            self.assertTrue(isinstance(zh_meta.get("name"), str) and zh_meta["name"].strip(), f"{cid}: missing i18n.zh.name")
            self.assertTrue(
                isinstance(zh_meta.get("description"), str) and zh_meta["description"].strip(),
                f"{cid}: missing i18n.zh.description",
            )
            setup_steps = manifest.get("setup", {}).get("steps")
            if isinstance(setup_steps, list) and setup_steps:
                zh_steps = zh_meta.get("setup", {}).get("steps")
                self.assertIsInstance(zh_steps, list, f"{cid}: missing i18n.zh.setup.steps")
                self.assertEqual(len(zh_steps), len(setup_steps), f"{cid}: i18n.zh.setup.steps length mismatch")

            props = manifest.get("configSchema", {}).get("properties", {})
            for field_key, prop in props.items():
                self.assertIsInstance(prop.get("title"), str, f"{cid}.{field_key}: base title must remain a string")
                zh_field = prop.get("x-i18n", {}).get("zh")
                self.assertIsInstance(zh_field, dict, f"{cid}.{field_key}: missing x-i18n.zh")
                self.assertTrue(
                    isinstance(zh_field.get("title"), str) and zh_field["title"].strip(),
                    f"{cid}.{field_key}: missing x-i18n.zh.title",
                )
                if isinstance(prop.get("description"), str) and prop["description"].strip():
                    self.assertTrue(
                        isinstance(zh_field.get("description"), str) and zh_field["description"].strip(),
                        f"{cid}.{field_key}: missing x-i18n.zh.description",
                    )

    def test_example_echo_uses_canonical_channel_types(self):
        tool = example_echo.conn._mcp_tools["echo_simulate_event"]
        self.assertEqual(tool.to_mcp_wire()["annotations"]["yiDomain"], "debug")
        props = tool.input_schema["properties"]
        self.assertIn("threadId", props)
        self.assertEqual(props["threadId"]["type"], "string")
        ch_enum = props["channelType"]["enum"]
        self.assertNotIn("channel", ch_enum)
        self.assertEqual(ch_enum, ["dm", "group", "topic", "email", "ticket", "webhook", "system"])

    def test_example_echo_history_bounded_deque_and_context_slicing(self):
        orig_history = list(example_echo.HISTORY)
        example_echo.HISTORY.clear()
        try:
            async def _run():
                self.assertIsInstance(example_echo.HISTORY, collections.deque)
                self.assertEqual(example_echo.HISTORY.maxlen, 500)
                with contextlib.redirect_stderr(io.StringIO()):
                    for i in range(600):
                        await example_echo.on_outbox({"action": "send", "payload": {"text": f"msg-{i}"}})
                self.assertEqual(len(example_echo.HISTORY), 500)
                self.assertIn("msg-100", example_echo.HISTORY[0]["text"])
                self.assertIn("msg-599", example_echo.HISTORY[-1]["text"])

                ctx = await example_echo.on_context({"limit": 10})
                self.assertIsInstance(ctx["messages"], list)
                self.assertEqual(len(ctx["messages"]), 10)
                self.assertIn("msg-590", ctx["messages"][0]["text"])
                self.assertIn("msg-599", ctx["messages"][-1]["text"])

                captured = []

                async def fake_push(**kwargs):
                    captured.append(kwargs)
                    return {"results": [{"status": "accepted"}]}

                with patch.object(example_echo.conn, "push_event", new=AsyncMock(side_effect=fake_push)):
                    await example_echo.tool_simulate_event(
                        {"text": "ticket update", "threadId": "ticket_thread_42", "channelType": "ticket"}
                    )
                self.assertEqual(captured[-1]["thread_id"], "ticket_thread_42")
                self.assertEqual(captured[-1]["channel_type"], "ticket")

            asyncio.run(_run())
        finally:
            example_echo.HISTORY.clear()
            example_echo.HISTORY.extend(orig_history)

    def test_all_official_connectors_declare_explicit_domains_on_mcp_tools(self):
        import ast

        connectors_root = ROOT / "connectors"
        total_checked = 0
        for py_path in sorted(connectors_root.glob("*/*.py")):
            tree = ast.parse(py_path.read_text(encoding="utf-8"), filename=str(py_path))
            for node in ast.walk(tree):
                if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    continue
                for dec in node.decorator_list:
                    if (
                        isinstance(dec, ast.Call)
                        and isinstance(dec.func, ast.Attribute)
                        and dec.func.attr == "mcp_tool"
                    ):
                        kw = {k.arg: k.value for k in dec.keywords if k.arg is not None}
                        name_node = kw.get("name") or (dec.args[0] if dec.args else None)
                        dom_node = kw.get("domain")
                        self.assertIsInstance(name_node, ast.Constant, f"Non-literal tool name in {py_path}:{dec.lineno}")
                        self.assertIsInstance(
                            dom_node,
                            ast.Constant,
                            f"Official MCP tool {name_node.value!r} in {py_path}:{dec.lineno} must declare explicit domain=",
                        )
                        self.assertIsInstance(dom_node.value, str)
                        self.assertTrue(
                            re.fullmatch(r"[a-z0-9_]{1,32}", dom_node.value),
                            f"Invalid domain {dom_node.value!r} in {py_path}:{dec.lineno}",
                        )
                        total_checked += 1
        # feishu (58) + gitlab (12) + jira (11) + email (6) + webhook (2) + wechat-ilink (2) + example-echo (2) = 93
        self.assertEqual(total_checked, 93)

    def test_example_echo_simulate_event_channel_mapping(self):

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


class TestYcpSdkPhase0Helpers(unittest.TestCase):
    def test_outbox_error_propagates_disposition_and_retry_after(self):
        from yi_connector import OutboxError, YcpConnector

        async def _run():
            c = YcpConnector(name="t-outbox-err", capabilities=["outbox"])
            nacks = []

            async def _fake_nack(outbox_id, lease_token, error, disposition="retryable", retry_after_sec=None):
                nacks.append((outbox_id, lease_token, error, disposition, retry_after_sec))
                return {}

            c.outbox_nack = _fake_nack  # type: ignore[method-assign]

            @c.on_outbox
            async def _handler(env):
                mode = env["payload"].get("text")
                if mode == "perm":
                    raise OutboxError("bad token", disposition="permanent")
                if mode == "rate":
                    raise OutboxError("rate limited", disposition="retryable", retry_after_sec=42)
                if mode == "gone":
                    raise OutboxError("deleted", disposition="gone")
                raise RuntimeError("generic failure")

            await c._handle_outbox_deliver({"outboxId": "o1", "leaseToken": "l1", "payload": {"text": "perm"}})
            await c._handle_outbox_deliver({"outboxId": "o2", "leaseToken": "l2", "payload": {"text": "rate"}})
            await c._handle_outbox_deliver({"outboxId": "o3", "leaseToken": "l3", "payload": {"text": "gone"}})
            await c._handle_outbox_deliver({"outboxId": "o4", "leaseToken": "l4", "payload": {"text": "other"}})

            self.assertEqual(nacks[0], ("o1", "l1", "bad token", "permanent", None))
            self.assertEqual(nacks[1], ("o2", "l2", "rate limited", "retryable", 42))
            self.assertEqual(nacks[2], ("o3", "l3", "deleted", "gone", None))
            self.assertEqual(nacks[3], ("o4", "l4", "generic failure", "retryable", None))

        asyncio.run(_run())

    def test_push_event_priority_and_auth_channel(self):
        from yi_connector import AuthChannel, YcpConnector

        async def _run():
            c = YcpConnector(name="t-prio", capabilities=["inbox"])
            pushed = []

            async def _fake_push(events):
                pushed.extend(events)
                return {"results": []}

            c.push_events = _fake_push  # type: ignore[method-assign]
            await c.push_event(
                event_id="e1",
                text="alert",
                thread_id="t1",
                sender_id="s1",
                priority="high",
                meta={"severity": "critical"},
            )
            self.assertEqual(pushed[0]["routing"]["priority"], "high")
            self.assertEqual(pushed[0]["meta"]["severity"], "critical")

        asyncio.run(_run())

        out = io.StringIO()
        inp = io.StringIO(json.dumps({"action": "submit", "input": {"code": "123456"}}) + "\n")
        ch = AuthChannel(out_stream=out, in_stream=inp)
        ch.emit_qr(qr_content="https://example.test/qr", expires_in_sec=120, user_code="ABCD-1234")
        ch.emit_status("scanned", account_hint="alice")
        ch.request_input("Enter 2FA code", {"required": ["code"], "properties": {"code": {"type": "string"}}})
        got = ch.read_input()
        self.assertEqual(got, {"code": "123456"})
        ch.emit_confirmed({"botToken": "secret"}, account_label="alice", owner_hint={"id": "u_alice"})

        lines = [json.loads(line) for line in out.getvalue().splitlines() if line.strip()]
        self.assertEqual([x["event"] for x in lines], ["qr", "status", "input_required", "confirmed"])
        self.assertEqual(lines[0]["qrContent"], "https://example.test/qr")
        self.assertEqual(lines[1]["accountHint"], "alice")
        self.assertEqual(lines[3]["configPatch"]["botToken"], "secret")


class TestSdkAndConformanceWave1Fixes(unittest.TestCase):
    def test_report_status_omits_metrics_when_none_and_sends_when_explicit(self):
        from yi_connector import YcpConnector

        async def _run():
            c = YcpConnector(name="unit-status")
            calls = []

            async def fake_call(method, params=None, timeout=30.0):
                calls.append((method, params))
                return {"ok": True}

            with patch.object(c, "call", new=AsyncMock(side_effect=fake_call)):
                await c.report_status("ok", "polling active")
                await c.report_status("healthy", "still good")
                await c.report_status("ok", "with metrics", metrics={"uatAuthorized": True})
                await c.report_status("ok", "clear metrics", metrics={})

            self.assertEqual(calls[0], ("status/report", {"state": "ok", "detail": "polling active"}))
            self.assertNotIn("metrics", calls[0][1])
            self.assertEqual(calls[1], ("status/report", {"state": "ok", "detail": "still good"}))
            self.assertNotIn("metrics", calls[1][1])
            self.assertEqual(
                calls[2],
                ("status/report", {"state": "ok", "detail": "with metrics", "metrics": {"uatAuthorized": True}}),
            )
            self.assertEqual(calls[3], ("status/report", {"state": "ok", "detail": "clear metrics", "metrics": {}}))

        asyncio.run(_run())

    def test_handshake_includes_client_info_pid(self):
        from yi_connector import YcpConnector

        async def _run():
            c = YcpConnector(name="unit-pid", version="2.3.4", token="ycp_v1_tok.secret")
            captured = []

            async def fake_call(method, params=None, timeout=30.0):
                captured.append((method, params))
                return {"connectorId": "conn_1", "sessionId": "sess_1", "bindings": [], "heartbeatMs": 30000}

            c._send_fn = AsyncMock()
            with patch.object(c, "call", new=AsyncMock(side_effect=fake_call)):
                await c._handshake()

            self.assertEqual(captured[0][0], "initialize")
            ci = captured[0][1]["clientInfo"]
            self.assertEqual(ci["name"], "unit-pid")
            self.assertEqual(ci["version"], "2.3.4")
            self.assertEqual(ci["language"], "python")
            self.assertEqual(ci["pid"], os.getpid())

        asyncio.run(_run())

    def test_ws_handshake_strict_101_status_line(self):
        import hashlib
        from yi_connector import WS_MAGIC, _StdlibWsClient

        async def _run():
            responses = [
                "HTTP/1.1 500 Internal Error 101",
                "HTTP/1.1 500 Error 101 occurred",
                "HTTP/1.1 1010 Weird Status",
                "HTTP/1.1 101 Switching Protocols",
            ]
            idx = [0]

            async def handler(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                try:
                    hdr = await reader.readuntil(b"\r\n\r\n")
                    key = ""
                    for line in hdr.decode("latin1").split("\r\n"):
                        if line.lower().startswith("sec-websocket-key:"):
                            key = line.split(":", 1)[1].strip()
                    accept = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode("ascii")).digest()).decode("ascii")
                    status_line = responses[idx[0]]
                    idx[0] += 1
                    writer.write(
                        f"{status_line}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n".encode("ascii")
                    )
                    await writer.drain()
                    await asyncio.sleep(0.05)
                finally:
                    writer.close()
                    with contextlib.suppress(Exception):
                        await writer.wait_closed()

            srv = await asyncio.start_server(handler, "127.0.0.1", 0)
            port = srv.sockets[0].getsockname()[1]
            url = f"ws://127.0.0.1:{port}/ycp/v1"
            try:
                for _ in range(3):
                    with self.assertRaises(ConnectionError):
                        await _StdlibWsClient.connect(url, timeout=2.0)
                ws = await _StdlibWsClient.connect(url, timeout=2.0)
                await ws.close()
            finally:
                srv.close()
                await srv.wait_closed()

        asyncio.run(_run())

    def test_ws_backoff_jitter_and_terminal_disconnect_handling(self):
        import hashlib
        from yi_connector import WS_MAGIC, YcpConnector, _is_terminal_disconnect_reason, _jittered_backoff

        # 1) Jitter bounds (+-25%) and variance
        samples = [_jittered_backoff(4.0) for _ in range(100)]
        self.assertTrue(all(3.0 <= s <= 5.0 for s in samples))
        self.assertGreater(len(set(samples)), 10)

        # 2) Terminal vs non-terminal disconnect classification
        for reason in (
            "revoked",
            "token revoked",
            "disabled",
            "Connector disabled",
            "Connector deleted",
            "Connector token rotated",
            "superseded",
            "Superseded by a newer connection",
            "switched to managed",
            "Connector switched to managed mode",
        ):
            self.assertTrue(_is_terminal_disconnect_reason(reason), f"Expected terminal: {reason}")
        for reason in ("", "Heartbeat timeout", "Daemon shutting down", "Disconnected by owner"):
            self.assertFalse(_is_terminal_disconnect_reason(reason), f"Expected non-terminal: {reason}")

        # 2b) Dispatching superseded / switched-to-managed disconnect notifications stops connector
        async def _check_terminal_dispatch():
            for term_reason in ("Superseded by a newer connection", "Switched to managed mode"):
                c_chk = YcpConnector(name="unit-term-dispatch")
                await c_chk._dispatch_frame(
                    json.dumps(
                        {
                            "jsonrpc": "2.0",
                            "method": "notifications/disconnect",
                            "params": {"reason": term_reason},
                        }
                    )
                )
                self.assertTrue(c_chk._stop.is_set(), f"Expected stop on {term_reason!r}")
                self.assertEqual(c_chk._terminal_disconnect_reason, term_reason)

        asyncio.run(_check_terminal_dispatch())

        def _srv_text_frame(obj: dict) -> bytes:
            data = json.dumps(obj).encode("utf-8")
            n = len(data)
            if n < 126:
                hdr = bytes([0x81, n])
            else:
                hdr = bytes([0x81, 126]) + struct.pack("!H", n)
            return hdr + data

        async def _read_masked_client_frame(reader: asyncio.StreamReader) -> dict:
            hdr = await reader.readexactly(2)
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
            if length == 126:
                length = struct.unpack("!H", await reader.readexactly(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", await reader.readexactly(8))[0]
            mask = await reader.readexactly(4) if masked else b""
            payload = await reader.readexactly(length)
            if masked:
                payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            return json.loads(payload.decode("utf-8"))

        async def _run():
            # 3) Terminal disconnect stops WS reconnect loop after 1 connection
            conn_count_term = [0]

            async def term_server(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                conn_count_term[0] += 1
                try:
                    hdr = await reader.readuntil(b"\r\n\r\n")
                    key = ""
                    for line in hdr.decode("latin1").split("\r\n"):
                        if line.lower().startswith("sec-websocket-key:"):
                            key = line.split(":", 1)[1].strip()
                    accept = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode("ascii")).digest()).decode("ascii")
                    writer.write(
                        f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n".encode("ascii")
                    )
                    await writer.drain()
                    init_req = await _read_masked_client_frame(reader)
                    writer.write(
                        _srv_text_frame(
                            {
                                "jsonrpc": "2.0",
                                "id": init_req["id"],
                                "result": {"connectorId": "c1", "sessionId": "s1", "bindings": [], "heartbeatMs": 30000},
                            }
                        )
                    )
                    writer.write(
                        _srv_text_frame(
                            {
                                "jsonrpc": "2.0",
                                "method": "notifications/disconnect",
                                "params": {"reason": "Connector disabled"},
                            }
                        )
                    )
                    await writer.drain()
                finally:
                    writer.close()
                    with contextlib.suppress(Exception):
                        await writer.wait_closed()

            srv1 = await asyncio.start_server(term_server, "127.0.0.1", 0)
            p1 = srv1.sockets[0].getsockname()[1]
            c_term = YcpConnector(name="unit-term", gateway_url=f"ws://127.0.0.1:{p1}/ycp/v1", transport="ws")
            try:
                await asyncio.wait_for(c_term.run(), timeout=3.0)
                self.assertEqual(conn_count_term[0], 1)
                self.assertEqual(c_term._terminal_disconnect_reason, "Connector disabled")
            finally:
                srv1.close()
                await srv1.wait_closed()

            # 4) Non-terminal disconnect reconnects using jittered backoff
            conn_count_reconn = [0]
            c_reconn_holder = []

            async def reconn_server(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
                conn_count_reconn[0] += 1
                try:
                    hdr = await reader.readuntil(b"\r\n\r\n")
                    key = ""
                    for line in hdr.decode("latin1").split("\r\n"):
                        if line.lower().startswith("sec-websocket-key:"):
                            key = line.split(":", 1)[1].strip()
                    accept = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode("ascii")).digest()).decode("ascii")
                    writer.write(
                        f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n".encode("ascii")
                    )
                    await writer.drain()
                    init_req = await _read_masked_client_frame(reader)
                    writer.write(
                        _srv_text_frame(
                            {
                                "jsonrpc": "2.0",
                                "id": init_req["id"],
                                "result": {"connectorId": "c2", "sessionId": "s2", "bindings": [], "heartbeatMs": 30000},
                            }
                        )
                    )
                    if conn_count_reconn[0] == 1:
                        writer.write(
                            _srv_text_frame(
                                {
                                    "jsonrpc": "2.0",
                                    "method": "notifications/disconnect",
                                    "params": {"reason": "Daemon shutting down"},
                                }
                            )
                        )
                        await writer.drain()
                    else:
                        await writer.drain()
                        await asyncio.sleep(0.02)
                        c_reconn_holder[0].stop()
                finally:
                    writer.close()
                    with contextlib.suppress(Exception):
                        await writer.wait_closed()

            srv2 = await asyncio.start_server(reconn_server, "127.0.0.1", 0)
            p2 = srv2.sockets[0].getsockname()[1]
            c_reconn = YcpConnector(name="unit-reconn", gateway_url=f"ws://127.0.0.1:{p2}/ycp/v1", transport="ws")
            c_reconn_holder.append(c_reconn)
            observed_delays = []

            def fake_jitter(b: float) -> float:
                observed_delays.append(b)
                return 0.02

            try:
                with patch("yi_connector._jittered_backoff", side_effect=fake_jitter):
                    await asyncio.wait_for(c_reconn.run(), timeout=3.0)
                self.assertEqual(conn_count_reconn[0], 2)
                self.assertEqual(observed_delays, [1.0])
                self.assertIsNone(c_reconn._terminal_disconnect_reason)
            finally:
                srv2.close()
                await srv2.wait_closed()

        asyncio.run(_run())

    def test_outbox_pull_and_extend_helpers(self):
        from yi_connector import YcpConnector

        async def _run():
            c = YcpConnector(name="unit-outbox-helpers")
            calls = []

            async def fake_call(method, params=None, timeout=30.0):
                calls.append((method, params))
                if method == "outbox/pull":
                    return {"items": [{"outboxId": "ob_1"}]}
                return {"leaseExpiresAt": 1700000999000}

            with patch.object(c, "call", new=AsyncMock(side_effect=fake_call)):
                res1 = await c.outbox_pull()
                res2 = await c.outbox_pull(bot_id="bot_42", limit=100, lease_sec=1)
                res3 = await c.outbox_extend("ob_1", "lt_1", extend_sec=120)
                res4 = await c.outbox_extend("ob_1", "lt_1", 9999)
                res5 = await c.outbox_extend("ob_1", "lt_1", lease_sec=15)

            self.assertEqual(res1, {"items": [{"outboxId": "ob_1"}]})
            self.assertEqual(res2, {"items": [{"outboxId": "ob_1"}]})
            self.assertEqual(res3, {"leaseExpiresAt": 1700000999000})
            self.assertEqual(res4, {"leaseExpiresAt": 1700000999000})
            self.assertEqual(res5, {"leaseExpiresAt": 1700000999000})
            self.assertEqual(calls[0], ("outbox/pull", {"limit": 20, "leaseSec": 60}))
            self.assertEqual(calls[1], ("outbox/pull", {"botId": "bot_42", "limit": 50, "leaseSec": 5}))
            self.assertEqual(calls[2], ("outbox/extend", {"outboxId": "ob_1", "leaseToken": "lt_1", "leaseSec": 120}))
            self.assertEqual(calls[3], ("outbox/extend", {"outboxId": "ob_1", "leaseToken": "lt_1", "leaseSec": 600}))
            self.assertEqual(calls[4], ("outbox/extend", {"outboxId": "ob_1", "leaseToken": "lt_1", "leaseSec": 15}))

        asyncio.run(_run())

    def test_conformance_test6_handles_filtered_disabled_bot_and_dedupe(self):
        class _FakeRpc:
            def __init__(self, responses):
                self._responses = list(responses)

            def call(self, method, params=None):
                assert method == "inbox/push"
                return self._responses.pop(0)

        # 1) Disabled bot: filtered without yiEventId on push1 -> filtered on push2 (no spurious duplicate failure)
        rpc_disabled = _FakeRpc([
            {
                "result": {
                    "results": [
                        {"eventId": "ev_dis", "status": "filtered", "yiEventId": None, "reason": "Bot is disabled"},
                        {"eventId": "ev_dis_unauth", "status": "rejected"},
                    ]
                }
            },
            {
                "result": {
                    "results": [
                        {"eventId": "ev_dis", "status": "filtered", "yiEventId": None, "reason": "Bot is disabled"},
                    ]
                }
            },
        ])
        msg_dis = conformance_mod._verify_inbox_push_and_dedupe(rpc_disabled, "bot_disabled", ev_id="ev_dis")
        self.assertIn("dedupe skipped", msg_dis)
        self.assertIn("Bot is disabled", msg_dis)

        # 2) Enabled bot: accepted -> duplicate
        rpc_enabled = _FakeRpc([
            {
                "result": {
                    "results": [
                        {"eventId": "ev_ok", "status": "accepted", "yiEventId": "yi_1"},
                        {"eventId": "ev_ok_unauth", "status": "rejected"},
                    ]
                }
            },
            {"result": {"results": [{"eventId": "ev_ok", "status": "duplicate"}]}},
        ])
        msg_ok = conformance_mod._verify_inbox_push_and_dedupe(rpc_enabled, "bot_enabled", ev_id="ev_ok")
        self.assertIn("idempotent deduplication", msg_ok)

        # 3) Enabled bot with L1 Drop rule (persisted yiEventId): filtered -> duplicate
        rpc_l1_drop = _FakeRpc([
            {
                "result": {
                    "results": [
                        {"eventId": "ev_l1", "status": "filtered", "yiEventId": "yi_2", "reason": "L1 drop"},
                        {"eventId": "ev_l1_unauth", "status": "rejected"},
                    ]
                }
            },
            {"result": {"results": [{"eventId": "ev_l1", "status": "duplicate"}]}},
        ])
        msg_l1 = conformance_mod._verify_inbox_push_and_dedupe(rpc_l1_drop, "bot_enabled", ev_id="ev_l1")
        self.assertIn("idempotent deduplication", msg_l1)

        # 4) Inconsistent disabled-bot response (filtered -> accepted) still fails assertion
        rpc_inconsistent = _FakeRpc([
            {
                "result": {
                    "results": [
                        {"eventId": "ev_bad", "status": "filtered", "yiEventId": None, "reason": "Bot is disabled"},
                        {"eventId": "ev_bad_unauth", "status": "rejected"},
                    ]
                }
            },
            {"result": {"results": [{"eventId": "ev_bad", "status": "accepted"}]}},
        ])
        with self.assertRaises(AssertionError):
            conformance_mod._verify_inbox_push_and_dedupe(rpc_inconsistent, "bot_disabled", ev_id="ev_bad")


if __name__ == "__main__":
    unittest.main()
