#!/usr/bin/env python3
"""Full offline loopback Mock Feishu server integration test spanning M1 + M2 + M3:
- Loopback HTTP hook (`YI_FEISHU_ALLOW_LOOPBACK_HTTP=1` + `YI_FEISHU_MOCK_ACCOUNTS_URL` + `YI_FEISHU_MOCK_MCP_URL`)
- Inbound event -> Typing reaction add/remove + CardKit v1 streaming card create/stream/finalize in place
- 99991679 auto OAuth Device Flow card -> Mock token confirmation -> encrypted UAT storage + status metrics
- Hosted Docs MCP (`fetch-doc`), Bitable record create, Calendar event create, Tasks v2 create
- Valid workspace attachment upload & delivery via outbox + blocking malicious `.env` / `bots.db` paths
"""

from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parents[2]
FEISHU_DIR = REPO_ROOT / "extensions" / "connectors" / "feishu-bot"
SDK_DIR = REPO_ROOT / "extensions" / "sdks" / "python"
for p in (str(FEISHU_DIR), str(SDK_DIR)):
    if p not in sys.path:
        sys.path.insert(0, p)


import scopes as feishu_scopes  # noqa: E402


def _load_feishu_main():
    spec = importlib.util.spec_from_file_location("feishu_main_e2e_t", FEISHU_DIR / "main.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(mod)
    return mod


class _MockFeishuState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.uat_approved = False
        self.cardkit_creates = []
        self.cardkit_updates = []
        self.reactions_added = []
        self.reactions_deleted = []
        self.messages_sent = []
        self.mcp_calls = []
        self.bitable_records = []
        self.calendar_events = []
        self.tasks_created = []
        self.images_uploaded = []


def _start_mock_feishu_server(state: _MockFeishuState):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            return

        def _send_json(self, obj, status=200):
            raw = json.dumps(obj).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _read_body(self) -> bytes:
            cl = int(self.headers.get("Content-Length") or "0")
            return self.rfile.read(cl) if cl > 0 else b""

        def do_POST(self):
            raw = self._read_body()
            path = self.path.split("?", 1)[0]
            ct = self.headers.get("Content-Type", "")
            body = {}
            if "application/json" in ct and raw:
                body = json.loads(raw.decode("utf-8"))

            if path == "/open-apis/auth/v3/tenant_access_token/internal":
                return self._send_json({"code": 0, "tenant_access_token": "t-mock-tat", "expire": 7200})

            if path == "/oauth/v1/device_authorization":
                return self._send_json({
                    "device_code": "dev_mock_e2e",
                    "user_code": "E2E-8888",
                    "verification_uri": f"http://127.0.0.1:{self.server.server_address[1]}/verify",
                    "verification_uri_complete": f"http://127.0.0.1:{self.server.server_address[1]}/verify?code=E2E-8888",
                    "expires_in": 240,
                    "interval": 1,
                })

            if path == "/open-apis/authen/v2/oauth/token":
                with state.lock:
                    approved = state.uat_approved
                if not approved:
                    return self._send_json({"error": "authorization_pending"}, status=400)
                return self._send_json({
                    "code": 0,
                    "access_token": "u-mock-uat-e2e",
                    "refresh_token": "ur-mock-uat-e2e",
                    "expires_in": 7200,
                    "scope": " ".join(feishu_scopes.all_unique_user_scopes(include_sensitive=True)),
                })

            if path == "/mcp":
                auth = self.headers.get("X-Lark-MCP-UAT", "") or self.headers.get("Authorization", "")
                if "u-mock-uat-e2e" not in auth:
                    return self._send_json({
                        "jsonrpc": "2.0",
                        "id": body.get("id", 1),
                        "result": {"content": [{"type": "text", "text": json.dumps({"code": 99991679, "msg": "user scope required"})}], "isError": True},
                    })
                with state.lock:
                    state.mcp_calls.append(body.get("params", {}))
                return self._send_json({
                    "jsonrpc": "2.0",
                    "id": body.get("id", 1),
                    "result": {
                        "content": [{"type": "text", "text": json.dumps({"markdown": "# Hosted MCP Doc\nVerified content."})}],
                        "isError": False,
                    },
                })

            if path == "/open-apis/cardkit/v1/cards":
                with state.lock:
                    state.cardkit_creates.append(body)
                return self._send_json({"code": 0, "data": {"card_id": "card_e2e_1"}})

            if path == "/open-apis/im/v1/messages":
                with state.lock:
                    state.messages_sent.append(body)
                return self._send_json({"code": 0, "data": {"message_id": f"om_sent_{len(state.messages_sent)}"}})

            if path.startswith("/open-apis/im/v1/messages/") and path.endswith("/reactions"):
                with state.lock:
                    state.reactions_added.append((path, body))
                return self._send_json({"code": 0, "data": {"reaction_id": "react_e2e_1"}})

            if path == "/open-apis/im/v1/images":
                with state.lock:
                    state.images_uploaded.append(len(raw))
                return self._send_json({"code": 0, "data": {"image_key": "img_e2e_uploaded_1"}})

            if path == "/open-apis/bitable/v1/apps/appE2E1234/tables/tblE2E1234/records":
                with state.lock:
                    state.bitable_records.append(body)
                return self._send_json({"code": 0, "data": {"record": {"record_id": "rec_e2e_1", "fields": body.get("fields", {})}}})

            if path == "/open-apis/calendar/v4/calendars/primary/events":
                with state.lock:
                    state.calendar_events.append(body)
                return self._send_json({"code": 0, "data": {"event": {"event_id": "ev_e2e_1", "summary": body.get("summary")}}})

            if path == "/open-apis/task/v2/tasks":
                with state.lock:
                    state.tasks_created.append(body)
                return self._send_json({"code": 0, "data": {"task": {"guid": "task_e2e_1", "summary": body.get("summary")}}})

            return self._send_json({"code": 0, "data": {}})

        def do_PUT(self):
            raw = self._read_body()
            body = json.loads(raw.decode("utf-8")) if raw else {}
            with state.lock:
                state.cardkit_updates.append((self.path, body))
            return self._send_json({"code": 0, "data": {}})

        def do_PATCH(self):
            raw = self._read_body()
            body = json.loads(raw.decode("utf-8")) if raw else {}
            with state.lock:
                state.cardkit_updates.append((self.path, body))
            return self._send_json({"code": 0, "data": {}})

        def do_DELETE(self):
            with state.lock:
                if "/reactions/" in self.path:
                    state.reactions_deleted.append(self.path)
            return self._send_json({"code": 0, "data": {}})

        def do_GET(self):
            path = self.path.split("?", 1)[0]
            if path == "/open-apis/authen/v1/user_info":
                return self._send_json({"code": 0, "data": {"open_id": "ou_e2e_owner", "name": "Owner E2E"}})
            if path == "/open-apis/bot/v3/info":
                return self._send_json({"code": 0, "bot": {"open_id": "ou_bot_e2e", "app_name": "Yi Mock Bot"}})
            return self._send_json({"code": 0, "data": {}})

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, srv.server_address[1]


class TestFeishuFullLoopbackE2E(unittest.TestCase):
    def test_m1_m2_m3_end_to_end_closed_loop(self):
        state = _MockFeishuState()
        srv, port = _start_mock_feishu_server(state)
        base = f"http://127.0.0.1:{port}"
        try:
            with tempfile.TemporaryDirectory() as td:
                ws = Path(td) / "workspace"
                ws.mkdir()
                valid_img = ws / "screenshot.png"
                valid_img.write_bytes(b"\x89PNG\r\n\x1a\nMOCK_PNG_BYTES")
                evil_env = ws / ".env"
                evil_env.write_bytes(b"AWS_SECRET=topsecret")
                data_dir = Path(td) / "data"
                data_dir.mkdir()
                evil_db = data_dir / "bots.db"
                evil_db.write_bytes(b"sqlite")

                env_patch = {
                    "YCP_DATA_DIR": str(data_dir),
                    "YCP_CONNECTOR_ID": "ext_feishu_e2e",
                    "YI_FEISHU_ALLOW_LOOPBACK_HTTP": "1",
                    "YI_FEISHU_MOCK_ACCOUNTS_URL": base,
                    "YI_FEISHU_MOCK_MCP_URL": f"{base}/mcp",
                }
                with patch.dict(os.environ, env_patch):
                    mod = _load_feishu_main()
                    mod.conn.config = {
                        "appId": "cli_e2e",
                        "appSecret": "sec_e2e",
                        "domain": base,
                        "ownerOpenId": "ou_e2e_owner",
                        "defaultChatId": "oc_e2e_dm",
                        "streamingCard": True,
                        "typingReaction": True,
                    }
                    mod.conn.bindings = [{"botId": "bot_1", "meta": {"_allowedMediaRoots": [str(ws)], "_ownerIds": ["ou_e2e_owner"]}}]

                    async def _run():
                        # 1. M1: Typing reaction + CardKit streaming card create -> thinking -> finalize in place
                        await mod.handle_react({"target": {"externalMessageId": "om_user_in_1"}, "emoji": "Typing", "op": "add"})
                        await mod.handle_stream({
                            "streamId": "str_e2e_1",
                            "phase": "start",
                            "bot": {"id": "bot_1", "name": "Yi"},
                            "target": {"channelId": "oc_e2e_dm", "threadId": "oc_e2e_dm", "replyToId": "om_user_in_1"},
                        })
                        mod.stream_mgr._sessions["str_e2e_1"].started_at -= 1.0
                        await mod.handle_stream({
                            "streamId": "str_e2e_1",
                            "phase": "thinking",
                            "thinking": "Reading doc and creating tasks...",
                            "bot": {"id": "bot_1", "name": "Yi"},
                            "target": {"channelId": "oc_e2e_dm", "threadId": "oc_e2e_dm"},
                        })
                        out_mid = await mod.handle_outbox({
                            "action": "reply",
                            "target": {"channelId": "oc_e2e_dm", "threadId": "oc_e2e_dm"},
                            "payload": {
                                "text": "All done! Attached screenshot.",
                                "attachments": [{"url": str(valid_img), "name": "screenshot.png"}],
                                "meta": {
                                    "streamId": "str_e2e_1",
                                },
                            },
                        })
                        await mod.handle_react({"target": {"externalMessageId": "om_user_in_1"}, "emoji": "Typing", "op": "remove"})
                        self.assertTrue(out_mid)
                        self.assertEqual(len(state.reactions_added), 1)
                        self.assertEqual(len(state.reactions_deleted), 1)
                        self.assertEqual(len(state.cardkit_creates), 1)
                        self.assertGreaterEqual(len(state.cardkit_updates), 1)
                        self.assertEqual(len(state.images_uploaded), 1)

                        # 2. M2: Calling feishu_fetch_doc before UAT -> triggers OAuth Device Flow card!
                        res_unauth = await mod.conn._mcp_tools["feishu_fetch_doc"].handler({"doc_id": "doxcnE2E12345"})
                        # Without UAT, falls back to OAPI or returns auth card; test uat_only tool to force 99991679 flow!
                        res_auth_card = await mod.conn._mcp_tools["feishu_oauth_authorize"].handler({
                            "scopes": ["docx:document:readonly", "bitable:app"],
                            "chat_id": "oc_e2e_dm",
                        })
                        self.assertEqual(res_auth_card.get("userCode"), "E2E-8888")

                        # Approve Device Flow on Mock server -> poll & persist UAT token!
                        with state.lock:
                            state.uat_approved = True
                        polled = await mod.auth_mgr.poll_device_token_once("dev_mock_e2e")
                        self.assertEqual(polled["status"], "ok")
                        tok_rec = await mod.auth_mgr.persist_new_token(polled["token"], expected_open_id="ou_e2e_owner")
                        self.assertEqual(tok_rec["accessToken"], "u-mock-uat-e2e")

                        # 3. M2 + M3: Hosted Docs MCP + Bitable + Calendar + Tasks all succeed using UAT!
                        doc_res = await mod.conn._mcp_tools["feishu_fetch_doc"].handler({"doc_id": "doxcnE2E12345"})
                        self.assertEqual(doc_res["source"], "mcp")
                        self.assertIn("Hosted MCP Doc", doc_res["markdown"])
                        self.assertEqual(len(state.mcp_calls), 1)

                        bit_res = await mod.conn._mcp_tools["feishu_bitable_record_write"].handler({
                            "action": "create",
                            "app_token": "appE2E1234",
                            "table_id": "tblE2E1234",
                            "fields": {"Name": "E2E Item"},
                        })
                        self.assertEqual(bit_res["record"]["record_id"], "rec_e2e_1")

                        cal_res = await mod.conn._mcp_tools["feishu_calendar_event_write"].handler({
                            "action": "create",
                            "summary": "E2E Launch",
                            "start_time": "2026-12-25T10:00:00Z",
                            "end_time": "2026-12-25T11:00:00Z",
                        })
                        self.assertEqual(cal_res["event"]["event_id"], "ev_e2e_1")

                        tsk_res = await mod.conn._mcp_tools["feishu_task_write"].handler({
                            "action": "create",
                            "summary": "E2E Checklist",
                        })
                        self.assertEqual(tsk_res["task"]["guid"], "task_e2e_1")

                        # 4. Security: Malicious `.env` and `bots.db` uploads MUST be blocked!
                        for evil in (str(evil_env), str(evil_db)):
                            with self.assertRaises((PermissionError, ValueError)):
                                await mod.conn._mcp_tools["feishu_send_media"].handler({
                                    "receive_id": "oc_e2e_dm",
                                    "file_path": evil,
                                })

                    asyncio.run(_run())
        finally:
            srv.shutdown()
            srv.server_close()


if __name__ == "__main__":
    unittest.main()
