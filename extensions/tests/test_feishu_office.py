#!/usr/bin/env python3
"""Unit tests for Feishu Bitable (10), Sheets (2), Calendar (5), Tasks v2 (4), Contacts/OAuth/AskUser (6),
6-layer media guard (UNC/ADS/sensitive/OGG/MP4/sandbox `.bin` neutralization/PinnedHTTPSConnection),
and exact 58-tool ledger & annotations contract."""

from __future__ import annotations

import asyncio
import datetime
import importlib.util
import json
import os
import struct
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

REPO_ROOT = Path(__file__).resolve().parents[2]
FEISHU_DIR = REPO_ROOT / "extensions" / "connectors" / "feishu-bot"
SDK_DIR = REPO_ROOT / "extensions" / "sdks" / "python"
for p in (str(FEISHU_DIR), str(SDK_DIR)):
    if p not in sys.path:
        sys.path.insert(0, p)

import media as feishu_media  # noqa: E402
import client as feishu_client  # noqa: E402
import scopes as feishu_scopes  # noqa: E402
import token_store as feishu_store  # noqa: E402


def _load_feishu_main():
    spec = importlib.util.spec_from_file_location("feishu_main_office_t", FEISHU_DIR / "main.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(mod)
    return mod


feishu_main = _load_feishu_main()


class TestExact58ToolLedgerAndAnnotations(unittest.TestCase):
    def test_exact_58_tools_and_risk_distribution(self):
        tools = feishu_main.conn._mcp_tools
        self.assertEqual(len(tools), 58)
        read_tools = [n for n, t in tools.items() if t.read_only and not t.destructive]
        write_tools = [n for n, t in tools.items() if not t.read_only and not t.destructive]
        destructive_tools = [n for n, t in tools.items() if t.destructive]
        # 24 standard read + 1 compat alias feishu_read_doc = 25
        self.assertEqual(len(read_tools), 25)
        self.assertIn("feishu_read_doc", read_tools)
        self.assertEqual(len(write_tools), 22)
        self.assertEqual(len(destructive_tools), 11)

        # Verify 4 legacy tools remain registered
        for legacy in ("feishu_list_chats", "feishu_get_user", "feishu_read_doc", "feishu_send_message"):
            self.assertIn(legacy, tools)

        # Verify security annotations on download & local-upload tools
        self.assertTrue(tools["feishu_im_fetch_resource"].annotations.get("yiSandboxDownload"))
        self.assertTrue(tools["feishu_doc_media_download"].annotations.get("yiSandboxDownload"))
        self.assertEqual(tools["feishu_drive_file_read"].annotations.get("yiSandboxDownloadActions"), ["download"])
        self.assertEqual(tools["feishu_sheet_read"].annotations.get("yiSandboxDownloadActions"), ["export"])
        for up in ("feishu_send_media", "feishu_doc_media_insert", "feishu_drive_file_write", "feishu_task_attachment_agent"):
            self.assertEqual(tools[up].annotations.get("yiLocalFileParams"), ["file_path"])

        # Zero output_path parameter on any read download/export tool
        for dl in ("feishu_im_fetch_resource", "feishu_doc_media_download", "feishu_drive_file_read", "feishu_sheet_read"):
            props = tools[dl].input_schema.get("properties", {})
            self.assertNotIn("output_path", props, f"{dl} must NOT expose output_path")

        # All 58 tools emit explicit annotations.yiDomain covering all 10 clean domains (zero orphans)
        domain_counts = {}
        for name, spec in tools.items():
            wire_ann = spec.to_mcp_wire().get("annotations") or {}
            dom = wire_ann.get("yiDomain")
            self.assertTrue(isinstance(dom, str) and dom.strip(), f"{name} missing explicit annotations.yiDomain")
            domain_counts[dom] = domain_counts.get(dom, 0) + 1
        self.assertEqual(
            domain_counts,
            {
                "im": 12,
                "bitable": 10,
                "doc": 9,
                "drive": 6,
                "wiki": 5,
                "calendar": 5,
                "task": 4,
                "oauth": 3,
                "sheet": 2,
                "user": 2,
            },
        )


class TestMediaSecurityAndParsers(unittest.TestCase):
    def test_ogg_and_mp4_duration_parsers(self):
        # Minimal valid OggS page with granule_position = 96000 -> 2000 ms at 48kHz
        ogg = b"OggS" + b"\x00\x04" + struct.pack("<Q", 96000) + b"\x00" * 14
        self.assertEqual(feishu_media.parse_ogg_opus_duration(ogg), 2000)

        # Minimal valid MP4 mvhd v0 atom (version+flags=0, ctime=0, mtime=0, timescale=1000, duration=5432)
        mvhd_body = struct.pack(">5I", 0, 0, 0, 1000, 5432) + b"\x00" * 80
        mvhd_box = struct.pack(">I4s", 8 + len(mvhd_body), b"mvhd") + mvhd_body
        moov_box = struct.pack(">I4s", 8 + len(mvhd_box), b"moov") + mvhd_box
        self.assertEqual(feishu_media.parse_mp4_duration(moov_box), 5432)

    def test_sandbox_download_neutralizes_exec_extensions_and_enforces_limits(self):
        with tempfile.TemporaryDirectory() as td:
            with patch.dict(os.environ, {"YCP_DATA_DIR": td}):
                # Executable extension .exe / .ps1 / .sh MUST be neutralized to .bin!
                for evil_name in ("payload.exe", "script.ps1", "run.sh", "evil.bat"):
                    res = feishu_media.save_sandbox_download(
                        connector_id="ext_sbox",
                        data=b"harmless test bytes",
                        suggested_name=evil_name,
                    )
                    saved = Path(res["savedPath"])
                    self.assertTrue(saved.is_file())
                    self.assertEqual(saved.suffix, ".bin", f"{evil_name} must be rewritten to .bin")

                # Safe extension .png stays .png
                res_png = feishu_media.save_sandbox_download(
                    connector_id="ext_sbox",
                    data=b"\x89PNG\r\n\x1a\n1234",
                    suggested_name="diagram.png",
                )
                self.assertEqual(Path(res_png["savedPath"]).suffix, ".png")

    def test_python_six_layer_media_guard_blocks_unc_ads_sensitive_and_private_ip(self):
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / "ws"
            ws.mkdir()
            safe = ws / "ok.txt"
            safe.write_bytes(b"safe")
            env_f = ws / ".env"
            env_f.write_bytes(b"SECRET=1")
            data_dir = Path(td) / "data"
            data_dir.mkdir()
            bots_db = data_dir / "bots.db"
            bots_db.write_bytes(b"sqlite")

            with patch.dict(os.environ, {"YCP_DATA_DIR": str(data_dir)}):
                roots = [str(ws)]
                # Valid file passes
                p = feishu_media.validate_local_media_path(str(safe), allowed_roots=roots, connector_id="ext_1")
                self.assertEqual(p.resolve(), safe.resolve())

                # Blocked paths
                for bad in (
                    str(env_f),
                    str(bots_db),
                    r"\\evil-host\share\a.txt",
                    r"\\?\C:\Windows\win.ini",
                    f"{safe}:ads",
                    "../escape.txt",
                ):
                    with self.assertRaises((PermissionError, ValueError), msg=f"Must block {bad}"):
                        feishu_media.validate_local_media_path(bad, allowed_roots=roots, connector_id="ext_1")

        # SSRF DNS-pinning blocks loopback / RFC1918 / link-local URLs!
        with self.assertRaises((PermissionError, ValueError)):
            feishu_client.fetch_pinned_remote_bytes("http://169.254.169.254/latest/meta-data/", max_bytes=1024)
        with self.assertRaises((PermissionError, ValueError)):
            feishu_client.fetch_pinned_remote_bytes("https://127.0.0.1/secret", max_bytes=1024)

    def test_m4_media_guard_rejects_cross_connector_forbidden_roots_and_fake_outbox(self):
        with tempfile.TemporaryDirectory() as td:
            data_dir = Path(td) / "yi_data"
            own_dl = data_dir / "connector-downloads" / "ext_mine"
            other_dl = data_dir / "connector-downloads" / "ext_other"
            bot_outbox = data_dir / "bots" / "bot_1" / "outbox"
            fake_outbox = data_dir / "misc" / "outbox"
            fake_tasks = data_dir / "misc" / "tasks"
            for d in (own_dl, other_dl, bot_outbox, fake_outbox, fake_tasks):
                d.mkdir(parents=True, exist_ok=True)
            f_own = own_dl / "ok.png"
            f_other = other_dl / "stolen.png"
            f_bot = bot_outbox / "report.pdf"
            f_fake_out = fake_outbox / "leak.txt"
            f_fake_tsk = fake_tasks / "leak.txt"
            for f in (f_own, f_other, f_bot, f_fake_out, f_fake_tsk):
                f.write_bytes(b"data")

            with patch.dict(os.environ, {"YCP_DATA_DIR": str(data_dir), "YCP_CONNECTOR_ID": "ext_mine"}):
                class _DummyConn:
                    connector_id = "ext_mine"
                    bindings = [{"meta": {"_allowedMediaRoots": ["/", str(Path.home()), str(data_dir), str(bot_outbox)]}}]
                    config = {"allowedMediaRoots": [str(Path.home()), str(data_dir)]}

                roots = feishu_media.collect_allowed_roots(_DummyConn())
                root_keys = {feishu_media._norm_key(r) for r in roots}
                self.assertNotIn(feishu_media._norm_key(Path(os.path.realpath(str(Path.home())))), root_keys)
                self.assertNotIn(feishu_media._norm_key(Path(os.path.realpath(str(data_dir)))), root_keys)
                self.assertNotIn("/", root_keys)

                # Own connector download & Bot outbox succeed
                self.assertEqual(
                    feishu_media.validate_local_media_path(str(f_own), [own_dl], connector_id="ext_mine").resolve(),
                    f_own.resolve(),
                )
                self.assertEqual(
                    feishu_media.validate_local_media_path(str(f_bot), [bot_outbox], connector_id="ext_mine").resolve(),
                    f_bot.resolve(),
                )
                # Cross-connector download dir & arbitrary /outbox/ or /tasks/ under data_dir MUST be blocked!
                for bad, root in ((f_other, other_dl), (f_fake_out, fake_outbox), (f_fake_tsk, fake_tasks)):
                    with self.assertRaises(PermissionError, msg=f"M4: must block {bad}"):
                        feishu_media.validate_local_media_path(str(bad), [root], connector_id="ext_mine")


class TestOfficeDomainTools(unittest.TestCase):
    def test_bitable_sheets_calendar_tasks_and_ask_user_question(self):
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_office"}):
                    orig_cfg = dict(feishu_main.conn.config)
                    feishu_main.conn.config = {"appId": "cli_office", "appSecret": "sec_office", "ownerOpenId": "ou_owner"}
                    feishu_main.auth_mgr.store.save_token("ext_office", "cli_office", "ou_owner", {
                        "accessToken": "u-office-tok",
                        "refreshToken": "ur-office-tok",
                        "expiresAt": int(time.time()) + 3600,
                        "scope": " ".join(feishu_scopes.all_unique_user_scopes(include_sensitive=True)),
                        "userOpenId": "ou_owner",
                    })
                    calls = []

                    async def fake_api(method, path, body=None, query=None, **kwargs):
                        calls.append((method, path, body, query))
                        if path.endswith("/bitable/v1/apps/app123456/tables/tbl123456") and method == "DELETE":
                            return {"code": 0, "data": {}}
                        if path.endswith("/bitable/v1/apps/app123456/tables/tbl123456/records") and method == "POST":
                            return {"code": 0, "data": {"record": {"record_id": "rec_1"}}}
                        if "/sheets/v2/spreadsheets/sht123456/values/" in path:
                            return {"code": 0, "data": {"valueRange": {"values": [["A", "B"], [1, 2]]}}}
                        if "/calendar/v4/calendars/primary/events" in path and method == "POST":
                            return {"code": 0, "data": {"event": {"event_id": "ev_cal_1"}}}
                        if path.endswith("/task/v2/tasks") and method == "POST":
                            return {"code": 0, "data": {"task": {"guid": "tsk_v2_1"}}}
                        if path.startswith("/open-apis/im/v1/messages"):
                            return {"code": 0, "data": {"message_id": "om_form_1"}}
                        return {"code": 0, "data": {}}

                    try:
                        with patch.object(feishu_main.feishu, "api", side_effect=fake_api):
                            # Bitable create record + destructive table delete
                            r_rec = await feishu_main.conn._mcp_tools["feishu_bitable_record_write"].handler({
                                "action": "create",
                                "app_token": "app123456",
                                "table_id": "tbl123456",
                                "fields": {"Title": "Task 1"},
                            })
                            self.assertEqual(r_rec["record"]["record_id"], "rec_1")

                            r_del = await feishu_main.conn._mcp_tools["feishu_bitable_table_delete"].handler({
                                "action": "delete_table",
                                "app_token": "app123456",
                                "table_id": "tbl123456",
                            })
                            self.assertTrue(r_del["deleted"])

                            # Sheets read + 5000x100 write limit guard
                            r_sh = await feishu_main.conn._mcp_tools["feishu_sheet_read"].handler({
                                "action": "read",
                                "spreadsheet_token": "sht123456",
                                "range": "Sheet1!A1:B2",
                            })
                            self.assertEqual(len(r_sh["valueRange"]["values"]), 2)
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_sheet_write"].handler({
                                    "action": "write",
                                    "spreadsheet_token": "sht123456",
                                    "range": "Sheet1!A1:A5001",
                                    "values": [[i] for i in range(5001)],
                                })

                            # Calendar create event (M1: ISO 8601 -> exact Unix seconds timestamp!)
                            r_cal = await feishu_main.conn._mcp_tools["feishu_calendar_event_write"].handler({
                                "action": "create",
                                "summary": "Release Sync",
                                "start_time": "2026-12-24T09:00:00+08:00",
                                "end_time": "2026-12-24T10:00:00+08:00",
                            })
                            self.assertEqual(r_cal["event"]["event_id"], "ev_cal_1")
                            cal_calls = [
                                b for m, p, b, _q in calls
                                if m == "POST" and "/calendar/v4/calendars/primary/events" in p
                            ]
                            self.assertTrue(cal_calls, "Calendar create API must be invoked")
                            expected_start = str(int(datetime.datetime.fromisoformat("2026-12-24T09:00:00+08:00").timestamp()))
                            expected_end = str(int(datetime.datetime.fromisoformat("2026-12-24T10:00:00+08:00").timestamp()))
                            self.assertTrue(cal_calls[-1]["start_time"]["timestamp"].isdigit())
                            self.assertEqual(cal_calls[-1]["start_time"]["timestamp"], expected_start)
                            self.assertEqual(cal_calls[-1]["end_time"]["timestamp"], expected_end)

                            # Tasks v2 create
                            r_tsk = await feishu_main.conn._mcp_tools["feishu_task_write"].handler({
                                "action": "create",
                                "summary": "Verify E2E screenshots",
                            })
                            self.assertEqual(r_tsk["task"]["guid"], "tsk_v2_1")

                            # AskUserQuestion form card (N6: standard schema + card content assertion)
                            r_ask = await feishu_main.conn._mcp_tools["feishu_ask_user_question"].handler({
                                "chat_id": "oc_1",
                                "questions": [{
                                    "header": "Environment",
                                    "question": "Choose target environment",
                                    "options": [{"label": "staging"}, {"label": "prod"}],
                                }],
                            })
                            self.assertEqual(r_ask["messageId"], "om_form_1")
                            form_calls = [b for m, p, b, _q in calls if m == "POST" and p.startswith("/open-apis/im/v1/messages")]
                            self.assertTrue(form_calls)
                            card_json_str = str(form_calls[-1].get("content") or "")
                            self.assertIn("Choose target environment", card_json_str)
                            self.assertIn("staging", card_json_str)

                            # B2 regression: `..` path traversal rejected BEFORE any OpenAPI HTTP call!
                            calls_before_b2 = len(calls)
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_calendar_read"].handler({"action": "get", "calendar_id": ".."})
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_calendar_event_delete"].handler({"calendar_id": "primary", "event_id": ".."})
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_drive_perm_delete"].handler({
                                    "token": "doxcn12345",
                                    "type": "docx",
                                    "member_type": "openid",
                                    "member_id": "..",
                                })
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_sheet_read"].handler({
                                    "action": "export",
                                    "spreadsheet_token": "sht123456",
                                    "task_id": "..",
                                })
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_sheet_read"].handler({
                                    "action": "read",
                                    "spreadsheet_token": "sht123456",
                                    "range": "..",
                                })
                            self.assertEqual(len(calls), calls_before_b2, "B2: path traversal must fail before HTTP call")

                            # B2 positive check: valid group calendar ID & email member_id pass validate_path_segment
                            self.assertEqual(
                                feishu_client.validate_path_segment(
                                    "feishu.cn_abc123@group.calendar.feishu.cn",
                                    "calendar_id",
                                    allow_email_chars=True,
                                ),
                                "feishu.cn_abc123@group.calendar.feishu.cn",
                            )
                            self.assertEqual(
                                feishu_client.validate_path_segment(
                                    "alice+ops@example.com",
                                    "member_id",
                                    allow_email_chars=True,
                                ),
                                "alice+ops@example.com",
                            )
                    finally:
                        feishu_main.conn.config = orig_cfg

        asyncio.run(_run())

    def test_m1_calendar_time_normalization_variants(self):
        import tools_calendar
        self.assertEqual(tools_calendar._norm_calendar_time(1798074000), {"timestamp": "1798074000"})
        self.assertEqual(tools_calendar._norm_calendar_time(1798074000123), {"timestamp": "1798074000"})
        self.assertEqual(tools_calendar._norm_calendar_time("1798074000000"), {"timestamp": "1798074000"})
        self.assertEqual(tools_calendar._norm_calendar_time("2026-12-24"), {"date": "2026-12-24"})
        self.assertEqual(tools_calendar._norm_calendar_time("2026-12-24T01:00:00Z"), {"timestamp": "1798074000"})
        with self.assertRaises(ValueError):
            tools_calendar._norm_calendar_time("not-a-timestamp")

    def test_wave1_ssrf_http_close_caches_and_tool_fixes(self):
        import io
        import urllib.error

        # FEISHU-08: _is_ip_public rejects CGNAT, NAT64, 6to4, Teredo, non-global, and %zone
        for blocked_ip in (
            "100.64.0.1",
            "100.100.100.200",
            "100.127.255.254",
            "::ffff:100.64.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b::8.8.8.8",
            "64:ff9b:1::1",
            "2002:a9fe:a9fe::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            "fe80::1%eth0",
            "2606:4700:4700::1111%eth0",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
        ):
            self.assertFalse(feishu_client._is_ip_public(blocked_ip), f"Must reject non-public IP {blocked_ip}")
        for public_ip in ("8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"):
            self.assertTrue(feishu_client._is_ip_public(public_ip), f"Must allow public IP {public_ip}")

        # FEISHU-03: HTTPError.close() called in client._http_sync and main._check_config
        closed_flags = []

        class _SpyHTTPError(urllib.error.HTTPError):
            def close(self):
                closed_flags.append(True)
                super().close()

        cli = feishu_client.FeishuClient(config_getter=lambda: {"appId": "cli_1", "appSecret": "sec_1"})
        err_1 = _SpyHTTPError(
            "https://open.feishu.cn/x",
            429,
            "Too Many Requests",
            {"Retry-After": "7"},
            io.BytesIO(b'{"code":230020,"msg":"rate limited"}'),
        )
        with patch.object(feishu_client._NO_REDIRECT_OPENER, "open", side_effect=err_1):
            with self.assertRaises(feishu_client.FeishuHttpError) as ctx:
                cli._http_sync("GET", "https://open.feishu.cn/x")
            self.assertEqual(ctx.exception.status_code, 429)
            self.assertEqual(ctx.exception.retry_after_sec, 7)
        self.assertEqual(len(closed_flags), 1)

        err_2 = _SpyHTTPError(
            "https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal",
            400,
            "Bad Request",
            {},
            io.BytesIO(b'{"code":10003,"msg":"invalid app"}'),
        )
        orig_cfg = dict(feishu_main.conn.config)
        try:
            feishu_main.conn.config = {"appId": "cli_1", "appSecret": "sec_1", "domain": "https://open.feishu.cn"}
            with patch.object(feishu_main._NO_REDIRECT_OPENER, "open", side_effect=err_2), \
                 patch("sys.stdout", new_callable=io.StringIO):
                rc = feishu_main._check_config()
            self.assertEqual(rc, 1)
            self.assertEqual(len(closed_flags), 2)
        finally:
            feishu_main.conn.config = orig_cfg

        # FEISHU-10: _name_cache and _chat_type_cache are LRU-bounded at 2000
        for i in range(2050):
            cli.cache_user_name(f"ou_{i}", f"User {i}")
            cli.cache_chat_type(f"oc_{i}", "group")
        self.assertEqual(len(cli._name_cache), feishu_client.NAME_CACHE_MAX_ENTRIES)
        self.assertEqual(len(cli._chat_type_cache), feishu_client.CHAT_TYPE_CACHE_MAX_ENTRIES)
        self.assertNotIn("ou_0", cli._name_cache)
        self.assertIn("ou_2049", cli._name_cache)
        self.assertNotIn("oc_0", cli._chat_type_cache)
        self.assertIn("oc_2049", cli._chat_type_cache)

        # FEISHU-05 & FEISHU-09 across IM, Calendar, Drive, Sheets, Tasks, and Bitable
        async def _run():
            with tempfile.TemporaryDirectory() as td:
                with patch.dict(os.environ, {"YCP_DATA_DIR": td, "YCP_CONNECTOR_ID": "ext_wave1_tools"}):
                    saved_cfg = dict(feishu_main.conn.config)
                    feishu_main.conn.config = {"appId": "cli_w1", "appSecret": "sec_w1", "ownerOpenId": "ou_w1"}
                    feishu_main.auth_mgr.store.save_token("ext_wave1_tools", "cli_w1", "ou_w1", {
                        "accessToken": "u-w1",
                        "refreshToken": "ur-w1",
                        "expiresAt": int(time.time()) + 3600,
                        "scope": " ".join(feishu_scopes.all_unique_user_scopes(include_sensitive=True)),
                        "userOpenId": "ou_w1",
                    })
                    calls = []

                    async def fake_api(method, path, body=None, query=None, **kwargs):
                        calls.append((method, path, body, query))
                        if path == "/open-apis/drive/v1/files/upload_prepare":
                            return {"code": 0, "data": {"upload_id": ""}}
                        if path == "/open-apis/sheets/v3/spreadsheets" and method == "POST":
                            return {"code": 0, "data": {"spreadsheet": {"spreadsheet_token": "sht_created_1"}}}
                        if path.endswith("/sheets/query"):
                            return {"code": 0, "data": {"sheets": [{"sheet_id": "../evil"}]}}
                        return {"code": 0, "data": {}}

                    try:
                        with patch.object(feishu_main.feishu, "api", side_effect=fake_api):
                            # FEISHU-05: task comment/subtask action="patch" never sends POST create
                            calls.clear()
                            await feishu_main.conn._mcp_tools["feishu_task_write"].handler({
                                "resource": "comment",
                                "action": "patch",
                                "comment_id": "cmt_42",
                                "content": "Updated comment",
                            })
                            self.assertEqual(len(calls), 1)
                            self.assertEqual(calls[0][0], "PATCH")
                            self.assertIn("/task/v2/comments/cmt_42", calls[0][1])

                            calls.clear()
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_task_write"].handler({
                                    "resource": "comment",
                                    "action": "patch",
                                    "task_guid": "tsk_1",
                                    "content": "Missing comment_id",
                                })
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_task_write"].handler({
                                    "resource": "subtask",
                                    "action": "patch",
                                    "task_guid": "tsk_parent",
                                    "summary": "Missing subtask_guid",
                                })
                            self.assertEqual(calls, [], "No POST create may run for invalid comment/subtask patch")

                            await feishu_main.conn._mcp_tools["feishu_task_write"].handler({
                                "resource": "subtask",
                                "action": "patch",
                                "subtask_guid": "sub_99",
                                "summary": "Renamed subtask",
                            })
                            self.assertEqual(len(calls), 1)
                            self.assertEqual(calls[0][0], "PATCH")
                            self.assertIn("/task/v2/tasks/sub_99", calls[0][1])

                            # FEISHU-09: tools_im.py wraps plain text content in {"text": ...}
                            calls.clear()
                            await feishu_main.conn._mcp_tools["feishu_im_message_edit"].handler({
                                "action": "update",
                                "message_id": "om_edit_1",
                                "content": "Plain updated text",
                            })
                            self.assertEqual(calls[-1][0], "PUT")
                            self.assertEqual(json.loads(calls[-1][2]["content"]), {"text": "Plain updated text"})

                            # Already-JSON string is preserved verbatim
                            await feishu_main.conn._mcp_tools["feishu_im_message_edit"].handler({
                                "action": "update",
                                "message_id": "om_edit_2",
                                "content": '{"text":"Already JSON"}',
                            })
                            self.assertEqual(calls[-1][2]["content"], '{"text":"Already JSON"}')

                            # feishu_send_message works with replyToMessageId without receiveId
                            calls.clear()
                            await feishu_main.conn._mcp_tools["feishu_send_message"].handler({
                                "replyToMessageId": "om_parent_1",
                                "text": "Reply without receiveId",
                            })
                            self.assertEqual(calls[-1][0], "POST")
                            self.assertIn("/messages/om_parent_1/reply", calls[-1][1])

                            # FEISHU-09: tools_calendar.py normalizes ISO-8601 in read & validates freebusy
                            calls.clear()
                            await feishu_main.conn._mcp_tools["feishu_calendar_event_read"].handler({
                                "action": "list",
                                "calendar_id": "primary",
                                "start_time": "2026-12-24T01:00:00Z",
                                "end_time": "2026-12-24T02:00:00Z",
                            })
                            self.assertEqual(calls[-1][3]["start_time"], "1798074000")
                            self.assertEqual(calls[-1][3]["end_time"], "1798077600")

                            calls.clear()
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_calendar_read"].handler({"action": "freebusy"})
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_calendar_read"].handler({
                                    "action": "freebusy",
                                    "user_ids": ["ou_1"],
                                    "time_min": "",
                                    "time_max": "2026-12-24T02:00:00Z",
                                })
                            self.assertEqual(calls, [])

                            # Calendar create with attendees pre-checks calendar:calendar.event:update scope
                            seen_scopes = []
                            orig_invoke = feishu_main.auth_mgr.invoke_with_auth

                            async def spy_invoke(**kw):
                                seen_scopes.append(list(kw.get("required_scopes") or []))
                                return await orig_invoke(**kw)

                            with patch.object(feishu_main.auth_mgr, "invoke_with_auth", side_effect=spy_invoke):
                                await feishu_main.conn._mcp_tools["feishu_calendar_event_write"].handler({
                                    "action": "create",
                                    "calendar_id": "primary",
                                    "summary": "With Attendees",
                                    "attendees": [{"type": "user", "user_id": "ou_2"}],
                                })
                            self.assertIn("calendar:calendar.event:create", seen_scopes[-1])
                            self.assertIn("calendar:calendar.event:update", seen_scopes[-1])

                            # FEISHU-09: tools_drive_wiki.py base64 cap, binascii.Error, and empty upload_id
                            calls.clear()
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_drive_file_write"].handler({
                                    "action": "upload",
                                    "file_content_base64": "%%%invalid-base64%%%",
                                })
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_drive_file_write"].handler({
                                    "action": "upload",
                                    "file_content_base64": "A" * (40 * 1024 * 1024 + 4),
                                })
                            self.assertEqual(calls, [])

                            # Empty upload_id on chunked upload raises RuntimeError cleanly
                            import base64 as _b64
                            with patch("tools_drive_wiki.UPLOAD_ALL_LIMIT_BYTES", 4):
                                with self.assertRaises(RuntimeError) as up_ctx:
                                    await feishu_main.conn._mcp_tools["feishu_drive_file_write"].handler({
                                        "action": "upload",
                                        "file_content_base64": _b64.b64encode(b"1234567890").decode("ascii"),
                                    })
                                self.assertIn("upload_id", str(up_ctx.exception))

                            # FEISHU-09: tools_sheets.py caps headers + data <= 5000 before creating & validates sid
                            calls.clear()
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_sheet_write"].handler({
                                    "action": "create",
                                    "title": "Too Big",
                                    "headers": ["H1"],
                                    "data": [[i] for i in range(5000)],
                                })
                            self.assertEqual(calls, [], "Sheet create must reject >5000 total rows before POST create")

                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_sheet_write"].handler({
                                    "action": "create",
                                    "title": "Bad Sheet ID",
                                    "headers": ["H1"],
                                    "data": [[1]],
                                })

                            # FEISHU-09: tools_task.py validates required tasklist_guid on section list
                            calls.clear()
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_task_read"].handler({
                                    "resource": "section",
                                    "action": "list",
                                })
                            self.assertEqual(calls, [])

                            # FEISHU-09: tools_bitable.py rejects view/batch_create clearly
                            with self.assertRaises(ValueError):
                                await feishu_main.conn._mcp_tools["feishu_bitable_table_write"].handler({
                                    "resource": "view",
                                    "action": "batch_create",
                                    "app_token": "app123",
                                    "table_id": "tbl123",
                                })
                    finally:
                        feishu_main.conn.config = saved_cfg

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
