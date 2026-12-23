#!/usr/bin/env python3
"""Unit tests for Feishu UAT encrypted token store (incl. Win64 DPAPI & macOS security -i stdin),
RFC 8628 Device Flow, refresh locking, 99991672/99991679 guidance cards, hosted Docs MCP JSON+SSE,
Docs 8+1 tools, and Drive/Wiki/Search/Perm tools."""

from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock, patch

REPO_ROOT = Path(__file__).resolve().parents[2]
FEISHU_DIR = REPO_ROOT / "extensions" / "connectors" / "feishu-bot"
SDK_DIR = REPO_ROOT / "extensions" / "sdks" / "python"
for p in (str(FEISHU_DIR), str(SDK_DIR)):
    if p not in sys.path:
        sys.path.insert(0, p)

import auth as feishu_auth  # noqa: E402
import client as feishu_client  # noqa: E402
import scopes as feishu_scopes  # noqa: E402
import token_store as feishu_store  # noqa: E402
from yi_connector import YcpConnector  # noqa: E402
from tools_docs import register_docs_tools  # noqa: E402
from tools_drive_wiki import register_drive_wiki_tools  # noqa: E402


class TestTokenStoreAndPlatformBackends(unittest.TestCase):
    def test_token_store_roundtrip_and_isolation(self):
        with tempfile.TemporaryDirectory() as td:
            with patch.dict(os.environ, {"YCP_DATA_DIR": td}):
                store = feishu_store.UatTokenStore()
                exp_ts = int(time.time()) + 3600
                rec = {
                    "accessToken": "u-secret-access-token",
                    "refreshToken": "ur-secret-refresh-token",
                    "expiresAt": exp_ts,
                    "scope": "docx:document:readonly bitable:app:readonly",
                    "userOpenId": "ou_u1",
                    "userName": "Alice",
                }
                store.save_token("ext_test_ts", "cli_app_1", "ou_u1", rec)
                loaded = store.load_token("ext_test_ts", "cli_app_1", "ou_u1")
                self.assertIsNotNone(loaded)
                self.assertEqual(loaded["accessToken"], "u-secret-access-token")
                self.assertEqual(loaded["refreshToken"], "ur-secret-refresh-token")
                self.assertIsNone(store.load_token("ext_test_ts", "cli_app_1", "ou_other"))
                metas = store.list_tokens_meta("ext_test_ts", "cli_app_1")
                self.assertEqual(len(metas), 1)
                self.assertEqual(metas[0]["userName"], "Alice")
                self.assertEqual(metas[0]["expiresAt"], exp_ts)

                # On Windows, verify ciphertext file on disk does NOT contain plaintext token (DPAPI encrypted!)
                if sys.platform == "win32":
                    sec_dir = Path(td) / "connector-secrets" / "feishu-uat" / "ext_test_ts"
                    dpapi_files = list(sec_dir.glob("*.dpapi"))
                    self.assertTrue(dpapi_files, "Windows must persist DPAPI-encrypted .dpapi file")
                    raw_blob = dpapi_files[0].read_bytes()
                    self.assertNotIn(b"u-secret-access-token", raw_blob)

                # On POSIX (Linux), verify 0700 dir and 0600 file permissions
                if os.name == "posix" and sys.platform != "darwin":
                    sec_dir = Path(td) / "connector-secrets" / "feishu-uat" / "ext_test_ts"
                    self.assertEqual(sec_dir.stat().st_mode & 0o777, 0o700)
                    files = [p for p in sec_dir.glob("*.json") if p.name != "index.json"]
                    self.assertTrue(files)
                    self.assertEqual(files[0].stat().st_mode & 0o777, 0o600)

                store.delete_token("ext_test_ts", "cli_app_1", "ou_u1")
                self.assertIsNone(store.load_token("ext_test_ts", "cli_app_1", "ou_u1"))

    def test_macos_keychain_uses_stdin_never_argv_and_decodes_hex(self):
        # Verify security -i stdin commands contain zero secrets in argv and hex output decodes cleanly
        hex_payload = json.dumps({"access_token": "u-mac-123"}).encode("utf-8").hex()
        seen_cmds = []

        def fake_run(cmd, input=None, **kwargs):
            seen_cmds.append((cmd, input, kwargs.get("timeout")))
            proc = MagicMock()
            proc.returncode = 0
            proc.stdout = f"0x{hex_payload}\n"
            proc.stderr = ""
            return proc

        with patch.object(feishu_store.sys, "platform", "darwin"), patch("subprocess.run", side_effect=fake_run):
            ok = feishu_store._macos_keychain_save("acct_1", '{"access_token":"u-mac-secret"}')
            self.assertTrue(ok)
            self.assertEqual(seen_cmds[-1][0], ["security", "-i"])
            self.assertNotIn("u-mac-secret", " ".join(seen_cmds[-1][0]))
            self.assertEqual(seen_cmds[-1][2], 5.0)

            got = feishu_store._macos_keychain_load("acct_1")
            self.assertEqual(json.loads(got)["access_token"], "u-mac-123")

    def test_macos_keychain_stderr_on_rc0_falls_back_to_file_and_preserves_token(self):
        # M3 regression: macOS `security -i` often exits 0 while printing errors to stderr;
        # store MUST treat non-empty stderr as failure and persist/load the 0600 fallback file!
        with tempfile.TemporaryDirectory() as td:
            with patch.dict(os.environ, {"YCP_DATA_DIR": td}):
                def fake_run_err(cmd, input=None, **kwargs):
                    proc = MagicMock()
                    proc.returncode = 0
                    proc.stdout = ""
                    proc.stderr = "security: SecKeychainAddGenericPassword: User interaction is not allowed.\n"
                    return proc

                with patch.object(feishu_store.sys, "platform", "darwin"), patch("subprocess.run", side_effect=fake_run_err):
                    store = feishu_store.UatTokenStore()
                    store.save_token("ext_mac_fb", "cli_mac", "ou_mac", {
                        "accessToken": "u-fallback-ok",
                        "refreshToken": "ur-fallback-ok",
                        "expiresAt": int(time.time()) + 3600,
                        "userOpenId": "ou_mac",
                        "userName": "MacUser",
                    })
                    metas = store.list_tokens_meta("ext_mac_fb", "cli_mac")
                    self.assertEqual(len(metas), 1)
                    self.assertEqual(metas[0]["backend"], "file")
                    loaded = store.load_token("ext_mac_fb", "cli_mac", "ou_mac")
                    self.assertIsNotNone(loaded)
                    self.assertEqual(loaded["accessToken"], "u-fallback-ok")
                    # delete_token runs inside lock and cleans fallback file + index
                    self.assertTrue(store.delete_token("ext_mac_fb", "cli_mac", "ou_mac"))
                    self.assertIsNone(store.load_token("ext_mac_fb", "cli_mac", "ou_mac"))


class TestUatDeviceFlowAndScopeCards(unittest.TestCase):
    def test_scopes_registry_excludes_four_sensitive_scopes_from_batch(self):
        self.assertEqual(len(feishu_scopes.REQUIRED_APP_SCOPES), 20)
        self.assertEqual(len(feishu_scopes.SENSITIVE_SCOPES), 4)
        all_u = feishu_scopes.all_unique_user_scopes()
        self.assertGreaterEqual(len(all_u), 50)
        safe = feishu_scopes.filter_non_sensitive_scopes(all_u)
        for s in feishu_scopes.SENSITIVE_SCOPES:
            self.assertNotIn(s, safe)

    def test_ten_concurrent_refreshes_share_single_lock_and_http_call(self):
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_ref"}):
                    conn = YcpConnector(name="t-ref", version="1.0.0", capabilities=["mcp"])
                    conn.config = {"appId": "cli_1", "appSecret": "sec_1", "ownerOpenId": "ou_1"}
                    feishu = feishu_client.FeishuClient(config_getter=lambda: conn.config)
                    mgr = feishu_auth.UatAuthManager(feishu, conn)
                    mgr.store.save_token("ext_ref", "cli_1", "ou_1", {
                        "accessToken": "u-old",
                        "refreshToken": "ur-old",
                        "expiresAt": int(time.time()) - 10,
                        "scope": "docx:document:readonly",
                        "userOpenId": "ou_1",
                    })
                    refresh_calls = 0

                    def fake_http(method, url, body=None, *args, **kwargs):
                        nonlocal refresh_calls
                        refresh_calls += 1
                        time.sleep(0.05)
                        return {
                            "code": 0,
                            "access_token": "u-refreshed-1",
                            "refresh_token": "ur-refreshed-1",
                            "expires_in": 7200,
                            "scope": "docx:document:readonly",
                        }

                    with patch.object(feishu, "_http_sync", side_effect=fake_http):
                        res_list = await asyncio.gather(*(mgr.get_valid_uat("ou_1") for _ in range(10)))
                        toks = [r[0] for r in res_list]
                        self.assertEqual(refresh_calls, 1)
                        self.assertEqual(set(toks), {"u-refreshed-1"})

        asyncio.run(_run())

    def test_99991679_and_99991672_guidance_cards_and_non_blocking_return(self):
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_card"}):
                    conn = YcpConnector(name="t-card", version="1.0.0", capabilities=["mcp"])
                    conn.config = {"appId": "cli_1", "appSecret": "sec_1", "ownerOpenId": "ou_1", "defaultChatId": "oc_dm"}
                    feishu = feishu_client.FeishuClient(config_getter=lambda: conn.config)
                    mgr = feishu_auth.UatAuthManager(feishu, conn)
                    cards_sent = []

                    async def fake_api(method, path, body=None, **kwargs):
                        if path.startswith("/open-apis/im/v1/messages"):
                            cards_sent.append(json.loads(body["content"]))
                            return {"code": 0, "data": {"message_id": "om_card_auth"}}
                        return {"code": 0, "data": {}}

                    async def fake_start_df(scopes):
                        return {
                            "deviceCode": "dev_1",
                            "userCode": "CODE-9999",
                            "verificationUri": "https://accounts.feishu.cn/verify",
                            "verificationUriComplete": "https://accounts.feishu.cn/verify?code=CODE-9999",
                            "requestedScopes": list(scopes),
                            "expiresIn": 240,
                            "interval": 5,
                        }

                    def fake_spawn(coro):
                        coro.close()
                        return MagicMock()

                    with patch.object(feishu, "api", side_effect=fake_api), \
                         patch.object(mgr, "request_device_authorization", side_effect=fake_start_df), \
                         patch.object(mgr, "_spawn_bg", side_effect=fake_spawn):
                        # 99991679 user scope missing -> returns non-blocking guidance dict & sends Feishu card
                        async def fail_user(_tok):
                            raise feishu_client.FeishuApiError(99991679, "missing user scope", "/x", {"code": 99991679})

                        res = await mgr.invoke_with_auth(
                            auth_mode="uat",
                            required_scopes=["docx:document:readonly"],
                            fn=fail_user,
                        )
                        self.assertEqual(res.get("status"), "authorization_pending")
                        self.assertEqual(res.get("userCode"), "CODE-9999")
                        self.assertTrue(cards_sent)

                        # 99991672 app scope missing -> sends App Scope card with `app_scope_done` button
                        cards_sent.clear()
                        async def fail_app(_tok):
                            raise feishu_client.FeishuApiError(99991672, "missing app scope", "/x", {"code": 99991672})

                        res2 = await mgr.invoke_with_auth(
                            auth_mode="tat",
                            required_scopes=["docx:document:readonly"],
                            fn=fail_app,
                        )
                        self.assertEqual(res2.get("status"), "app_scope_missing")
                        self.assertTrue(cards_sent)
                        self.assertIn("app_scope_done", json.dumps(cards_sent[0]))

        asyncio.run(_run())

    def test_m2_group_message_without_owner_never_sends_oauth_or_app_scope_card(self):
        async def _run():
            import messaging as feishu_messaging

            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_m2_grp"}):
                    conn = YcpConnector(name="t-m2", version="1.0.0", capabilities=["inbox", "outbox", "mcp"])
                    # Explicitly NO ownerOpenId and NO _ownerIds in bindings!
                    conn.config = {"appId": "cli_m2", "appSecret": "sec_m2", "defaultChatId": "oc_ext_grp"}
                    conn.bindings = []
                    feishu = feishu_client.FeishuClient(config_getter=lambda: conn.config)
                    mgr = feishu_auth.UatAuthManager(feishu, conn)
                    proc = feishu_messaging.FeishuEventProcessor(
                        feishu,
                        conn,
                        mgr,
                        None,
                        lambda coro, _label="bg": asyncio.create_task(coro),
                    )
                    sent_msgs = []

                    async def fake_send(rid_type, rid, mtype, content):
                        sent_msgs.append((rid_type, rid, mtype))
                        return "om_should_never_send"

                    async def fake_start_df(scopes):
                        return {
                            "deviceCode": "dev_m2",
                            "userCode": "NO-GROUP",
                            "verificationUri": "https://accounts.feishu.cn/verify",
                            "verificationUriComplete": "https://accounts.feishu.cn/verify?code=NO-GROUP",
                            "requestedScopes": list(scopes),
                            "expiresIn": 240,
                            "interval": 5,
                        }

                    def fake_spawn(coro):
                        coro.close()
                        return MagicMock()

                    with patch.object(feishu, "send_message", side_effect=fake_send), \
                         patch.object(feishu, "resolve_user_name", new=AsyncMock(return_value="Stranger")), \
                         patch.object(conn, "push_event", new=AsyncMock(return_value={})), \
                         patch.object(mgr, "request_device_authorization", side_effect=fake_start_df), \
                         patch.object(mgr, "_spawn_bg", side_effect=fake_spawn):
                        # Receive external group chat message
                        await proc.handle_event({
                            "header": {"event_type": "im.message.receive_v1", "app_id": "cli_m2"},
                            "event": {
                                "sender": {"sender_id": {"open_id": "ou_stranger"}, "sender_type": "user"},
                                "message": {
                                    "message_id": "om_grp_in",
                                    "chat_id": "oc_ext_grp",
                                    "chat_type": "group",
                                    "message_type": "text",
                                    "content": json.dumps({"text": "Trigger UAT"}),
                                },
                            },
                        })
                        # Active chat context must NOT be polluted by group chat
                        self.assertEqual(mgr._active_chat_id, "")

                        res_oauth = await mgr.start_device_auth_nonblocking(["docx:document:readonly"])
                        self.assertFalse(res_oauth["cardSent"], "M2: must NOT send OAuth card to group chat")

                        res_scope = await mgr.handle_app_scope_missing(["docx:document:readonly"])
                        self.assertFalse(res_scope["cardSent"], "M2: must NOT send App Scope card to group chat")

                        self.assertEqual(sent_msgs, [], "M2: zero cards may be sent to external group chat")

        asyncio.run(_run())


class TestHostedMcpAndDocsDriveWikiTools(unittest.TestCase):
    def test_hosted_mcp_json_and_sse_dual_parser_and_domain_allowlist(self):
        self.assertEqual(feishu_client.derive_hosted_mcp_url("https://open.feishu.cn"), "https://mcp.feishu.cn/mcp")
        self.assertEqual(feishu_client.derive_hosted_mcp_url("https://open.larksuite.com"), "https://mcp.larksuite.com/mcp")
        # Private/custom domain returns None (forces pure OAPI fallback!)
        self.assertIsNone(feishu_client.derive_hosted_mcp_url("https://open.custom-corp.example.com"))

        # Test SSE body parsing
        sse_raw = (
            "event: message\n"
            'data: {"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"{\\"markdown\\":\\"# Hello\\"}"}],"isError":false}}\n\n'
        )
        parsed = feishu_client.parse_sse_jsonrpc(sse_raw, 1)
        self.assertEqual(parsed["result"]["content"][0]["type"], "text")

    def test_docs_tools_reject_destructive_modes_on_update_and_sandbox_download(self):
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_docs_t"}):
                    conn = YcpConnector(name="t-docs", version="1.0.0", capabilities=["mcp"])
                    conn.config = {"appId": "cli_1", "appSecret": "sec_1", "ownerOpenId": "ou_1"}
                    feishu = feishu_client.FeishuClient(config_getter=lambda: conn.config)
                    auth_mgr = feishu_auth.UatAuthManager(feishu, conn)
                    auth_mgr.store.save_token("ext_docs_t", "cli_1", "ou_1", {
                        "accessToken": "u-ok",
                        "refreshToken": "ur-ok",
                        "expiresAt": int(time.time()) + 3600,
                        "scope": " ".join(feishu_scopes.all_unique_user_scopes()),
                        "userOpenId": "ou_1",
                    })
                    register_docs_tools(conn, feishu, auth_mgr)
                    register_drive_wiki_tools(conn, feishu, auth_mgr)

                    # 1. feishu_update_doc MUST reject overwrite / delete_range!
                    upd_fn = conn._mcp_tools["feishu_update_doc"].handler
                    with self.assertRaises(ValueError):
                        await upd_fn({"doc_id": "doxcn12345678", "mode": "overwrite", "markdown": "boom"})
                    with self.assertRaises(ValueError):
                        await upd_fn({"doc_id": "doxcn12345678", "mode": "delete_range"})

                    # 2. feishu_fetch_doc tries Hosted MCP first and falls back to OAPI on error!
                    with patch.object(feishu, "call_hosted_mcp", new=AsyncMock(return_value={"markdown": "# From MCP"})):
                        res_mcp = await conn._mcp_tools["feishu_fetch_doc"].handler({"doc_id": "doxcn12345678"})
                        self.assertEqual(res_mcp["source"], "mcp")
                        self.assertIn("# From MCP", res_mcp["markdown"])

                    with patch.object(feishu, "call_hosted_mcp", new=AsyncMock(side_effect=RuntimeError("mcp down"))), \
                         patch.object(feishu, "api", new=AsyncMock(return_value={"code": 0, "data": {"content": "OAPI fallback body"}})):
                        res_oapi = await conn._mcp_tools["feishu_fetch_doc"].handler({"doc_id": "doxcn12345678"})
                        self.assertEqual(res_oapi["source"], "oapi")
                        self.assertIn("OAPI fallback body", res_oapi["content"])

                    # 3. feishu_doc_media_download writes strictly into sandbox dir (no output_path param!)
                    dl_spec = conn._mcp_tools["feishu_doc_media_download"]
                    self.assertNotIn("output_path", dl_spec.input_schema.get("properties", {}))
                    self.assertEqual(dl_spec.annotations.get("yiSandboxDownload"), True)
                    with patch.object(feishu, "download_raw_path", new=AsyncMock(return_value=(b"\x89PNG\r\n\x1a\nDATA", "image/png"))):
                        dl_res = await dl_spec.handler({"resource_token": "boxcn12345678", "type": "image"})
                        saved_p = Path(dl_res["savedPath"])
                        self.assertTrue(saved_p.is_file())
                        self.assertIn("connector-downloads", str(saved_p))

                    # 4. Wiki node read & Drive list
                    with patch.object(feishu, "api", new=AsyncMock(return_value={"code": 0, "data": {"items": [{"name": "Spec.docx"}]}})):
                        drv = await conn._mcp_tools["feishu_drive_file_read"].handler({"action": "list"})
                        self.assertEqual(drv["items"][0]["name"], "Spec.docx")

        asyncio.run(_run())

    def test_oapi_fallback_rejects_non_append_update_modes(self):
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_docs_fb"}):
                    conn = YcpConnector(name="t-docs-fb", version="1.0.0", capabilities=["mcp"])
                    # Custom domain disables Hosted Docs MCP so OAPI fallback is exercised directly
                    conn.config = {
                        "appId": "cli_fb",
                        "appSecret": "sec_fb",
                        "domain": "https://open.custom-corp.example.com",
                        "ownerOpenId": "ou_1",
                    }
                    feishu = feishu_client.FeishuClient(config_getter=lambda: conn.config)
                    auth_mgr = feishu_auth.UatAuthManager(feishu, conn)
                    auth_mgr.store.save_token("ext_docs_fb", "cli_fb", "ou_1", {
                        "accessToken": "u-ok",
                        "refreshToken": "ur-ok",
                        "expiresAt": int(time.time()) + 3600,
                        "scope": " ".join(feishu_scopes.all_unique_user_scopes()),
                        "userOpenId": "ou_1",
                    })
                    register_docs_tools(conn, feishu, auth_mgr)

                    api_calls = []

                    async def fake_api(method, path, body=None, **kwargs):
                        api_calls.append((method, path, body))
                        return {"code": 0, "data": {}}

                    with patch.object(feishu, "api", side_effect=fake_api):
                        # Destructive overwrite & delete_range MUST fail explicitly in OAPI fallback
                        for dmode in ("overwrite", "delete_range"):
                            with self.assertRaises(RuntimeError) as ctx:
                                await conn._mcp_tools["feishu_doc_overwrite_or_delete"].handler({
                                    "doc_id": "doxcn12345678",
                                    "mode": dmode,
                                    "markdown": "new content",
                                })
                            self.assertIn("Hosted Docs MCP", str(ctx.exception))

                        # Non-append update modes MUST fail explicitly instead of silently appending
                        for umode in ("insert_before", "insert_after", "replace_range", "replace_all"):
                            with self.assertRaises(RuntimeError) as ctx:
                                await conn._mcp_tools["feishu_update_doc"].handler({
                                    "doc_id": "doxcn12345678",
                                    "mode": umode,
                                    "markdown": "replacement",
                                })
                            self.assertIn("Hosted Docs MCP", str(ctx.exception))

                        self.assertEqual(api_calls, [], "No OAPI block append calls may occur for unsupported modes")

                        # `append` continues to work via OAPI fallback
                        res_append = await conn._mcp_tools["feishu_update_doc"].handler({
                            "doc_id": "doxcn12345678",
                            "mode": "append",
                            "markdown": "Appended paragraph",
                        })
                        self.assertTrue(res_append["updated"])
                        self.assertEqual(res_append["source"], "oapi")
                        self.assertEqual(len(api_calls), 1)

        asyncio.run(_run())


class TestUatRefreshHardeningAndPollerDedup(unittest.TestCase):
    def test_transient_503_refresh_preserves_uat_and_does_not_spam_auth_card(self):
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_ref_503"}):
                    conn = YcpConnector(name="t-ref-503", version="1.0.0", capabilities=["mcp"])
                    conn.config = {"appId": "cli_503", "appSecret": "sec_503", "ownerOpenId": "ou_1"}
                    feishu = feishu_client.FeishuClient(config_getter=lambda: conn.config)
                    mgr = feishu_auth.UatAuthManager(feishu, conn)
                    mgr.store.save_token("ext_ref_503", "cli_503", "ou_1", {
                        "accessToken": "u-expired",
                        "refreshToken": "ur-single-use",
                        "expiresAt": int(time.time()) - 10,
                        "scope": "docx:document:readonly",
                        "userOpenId": "ou_1",
                    })
                    http_calls = 0

                    def fake_503(*args, **kwargs):
                        nonlocal http_calls
                        http_calls += 1
                        raise feishu_client.FeishuHttpError(503, "Service Unavailable")

                    start_df_mock = AsyncMock()
                    with patch.object(feishu, "_http_sync", side_effect=fake_503), \
                         patch.object(mgr, "start_device_auth_nonblocking", new=start_df_mock):
                        with self.assertRaises(feishu_auth.UatTransientRefreshError):
                            await mgr.invoke_with_auth(
                                auth_mode="uat",
                                required_scopes=["docx:document:readonly"],
                                fn=AsyncMock(),
                                user_open_id="ou_1",
                            )
                        # Must NEVER blindly retry single-use rotating refresh_token
                        self.assertEqual(http_calls, 1)
                        # Must NEVER wipe stored UAT or trigger Device Flow card on transient 503
                        stored = mgr.store.load_token("ext_ref_503", "cli_503", "ou_1")
                        self.assertIsNotNone(stored)
                        self.assertEqual(stored["refreshToken"], "ur-single-use")
                        start_df_mock.assert_not_awaited()

                    # Non-fatal HTTP 400/401 responses MUST raise transient error and preserve stored UAT
                    for status_code, body_text in (
                        (400, json.dumps({"error": "temporarily_unavailable"})),
                        (401, json.dumps({"error": "invalid_client"})),
                        (400, "<html>Bad Gateway Proxy</html>"),
                    ):
                        def fake_nonfatal(*args, _sc=status_code, _bt=body_text, **kwargs):
                            raise feishu_client.FeishuHttpError(_sc, _bt)

                        with patch.object(feishu, "_http_sync", side_effect=fake_nonfatal):
                            with self.assertRaises(feishu_auth.UatTransientRefreshError):
                                await mgr.refresh_token_locked("ou_1")
                            kept = mgr.store.load_token("ext_ref_503", "cli_503", "ou_1")
                            self.assertIsNotNone(kept, f"Non-fatal HTTP {status_code} ({body_text}) must not wipe UAT")
                            self.assertEqual(kept["refreshToken"], "ur-single-use")

                    # Permanent invalid_grant (400) DOES clear token and returns None
                    def fake_invalid_grant(*args, **kwargs):
                        raise feishu_client.FeishuHttpError(400, json.dumps({"error": "invalid_grant"}))

                    with patch.object(feishu, "_http_sync", side_effect=fake_invalid_grant):
                        res = await mgr.refresh_token_locked("ou_1")
                        self.assertIsNone(res)
                        self.assertIsNone(mgr.store.load_token("ext_ref_503", "cli_503", "ou_1"))

        asyncio.run(_run())

    def test_concurrent_device_auth_deduplicates_pollers_per_user(self):
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_dedup_poll"}):
                    conn = YcpConnector(name="t-dedup-poll", version="1.0.0", capabilities=["mcp"])
                    conn.config = {"appId": "cli_dp", "appSecret": "sec_dp", "ownerOpenId": "ou_dp"}
                    feishu = feishu_client.FeishuClient(config_getter=lambda: conn.config)
                    mgr = feishu_auth.UatAuthManager(feishu, conn)
                    dev_calls = 0

                    async def fake_dev_auth(scopes):
                        nonlocal dev_calls
                        dev_calls += 1
                        await asyncio.sleep(0.02)
                        clean_no_offline = [s for s in scopes if s != "offline_access"]
                        return {
                            "deviceCode": f"dev_{dev_calls}",
                            "userCode": f"CODE-{dev_calls}",
                            "verificationUri": "https://accounts.feishu.cn/verify",
                            "verificationUriComplete": f"https://accounts.feishu.cn/verify?code={dev_calls}",
                            "requestedScopes": clean_no_offline,
                            "expiresIn": 120,
                            "interval": 5,
                        }

                    async def fake_poll(_dc):
                        return {"status": "authorization_pending"}

                    with patch.object(mgr, "request_device_authorization", side_effect=fake_dev_auth), \
                         patch.object(mgr, "poll_device_token_once", side_effect=fake_poll), \
                         patch.object(feishu, "send_message", new=AsyncMock(return_value="om_card_dp")):
                        try:
                            r1, r2 = await asyncio.gather(
                                mgr.start_device_auth_nonblocking(
                                    ["offline_access", "docx:document:readonly", "bitable:app"],
                                    user_open_id="ou_dp",
                                    poll_interval_override=1.0,
                                ),
                                mgr.start_device_auth_nonblocking(
                                    ["offline_access", "docx:document:readonly"],
                                    user_open_id="ou_dp",
                                    poll_interval_override=1.0,
                                ),
                            )
                            self.assertEqual(dev_calls, 1)
                            self.assertEqual(r1["userCode"], r2["userCode"])
                            self.assertEqual(len(mgr._device_poll_tasks), 1)
                            self.assertEqual(len(mgr._bg_tasks), 1)
                            first_poller = mgr._device_poll_tasks["ou_dp"]

                            # Incremental caller passing offline_access + subset scope still reuses active poller
                            r3 = await mgr.start_device_auth_nonblocking(
                                ["offline_access", "bitable:app"],
                                user_open_id="ou_dp",
                                poll_interval_override=1.0,
                            )
                            self.assertEqual(dev_calls, 1)
                            self.assertEqual(r3["userCode"], r1["userCode"])
                            self.assertIs(mgr._device_poll_tasks["ou_dp"], first_poller)
                        finally:
                            await mgr.shutdown()
                            self.assertEqual(len(mgr._device_poll_tasks), 0)
                            self.assertEqual(len(mgr._bg_tasks), 0)

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
