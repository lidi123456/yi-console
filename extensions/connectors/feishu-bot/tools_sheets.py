"""Domain 7 MCP tools: Feishu Sheets (2 tools: 1 read with sandbox export <=40s, 1 write)."""

from __future__ import annotations

import asyncio
import time
import urllib.parse
from typing import Any, Dict, List, Optional

from auth import UatAuthManager
from client import FeishuClient, validate_feishu_id
from media import save_sandbox_download
from scopes import scopes_for_action
from tools_common import ASYNC_TOOL_BUDGET_SEC, parse_doc_or_url_token, resolve_wiki_token_if_needed

MAX_SHEET_WRITE_ROWS = 5000
MAX_SHEET_WRITE_COLS = 100


def _validate_sheet_range(value: Any) -> str:
    if not isinstance(value, str):
        raise ValueError(f"Invalid sheet range: {value!r}")
    rng = value.strip()
    if not rng or len(rng) > 256:
        raise ValueError(f"Invalid sheet range: {value!r}")
    if rng in (".", "..") or ".." in rng:
        raise ValueError(f"Path traversal forbidden in sheet range: {value!r}")
    if any(ch in rng for ch in ("/", "\\", "?", "#", "%")) or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in rng):
        raise ValueError(f"Forbidden characters in sheet range: {value!r}")
    return rng


def register_sheets_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register Sheets tools (#41 read, #42 write)."""

    async def _resolve_sheet_token(inp: Dict[str, Any], tok: Optional[str]) -> str:
        raw = inp.get("url") or inp.get("spreadsheet_token")
        token, kind_hint = parse_doc_or_url_token(raw, "spreadsheet_token")
        obj_token, _ = await resolve_wiki_token_if_needed(feishu, tok, token, kind_hint)
        return validate_feishu_id(obj_token, "spreadsheet_token")

    # #41 read — B2: ZERO arbitrary output_path; export writes to sandbox download dir with <=40s budget!
    @conn.mcp_tool(
        name="feishu_sheet_read",
        domain="sheet",
        description="Inspect sheet metadata, read cells, find values, or export to sandbox directory (`info`|`read`|`find`|`export`).",
        read_only=True,
        destructive=False,
        annotations={"yiSandboxDownloadActions": ["export"]},
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["info", "read", "find", "export"]},
                "url": {"type": "string"},
                "spreadsheet_token": {"type": "string"},
                "sheet_id": {"type": "string"},
                "range": {"type": "string", "description": "A1 range, e.g. Sheet1!A1:D20"},
                "include_formulas": {"type": "boolean"},
                "find": {"type": "string"},
                "match_case": {"type": "boolean"},
                "search_by_regex": {"type": "boolean"},
                "file_extension": {"type": "string", "enum": ["xlsx", "csv", "pdf"], "default": "xlsx"},
                "task_id": {"type": "string", "description": "Check an in-progress export task ticket"},
            },
            "required": ["action"],
        },
    )
    async def tool_sheet_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        deadline = time.monotonic() + ASYNC_TOOL_BUDGET_SEC

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            stoken = await _resolve_sheet_token(inp, tok)
            enc_st = urllib.parse.quote(stoken, safe="")

            if action == "info":
                meta = await feishu.api("GET", f"/open-apis/sheets/v3/spreadsheets/{enc_st}", token_override=tok)
                sheets = await feishu.api("GET", f"/open-apis/sheets/v3/spreadsheets/{enc_st}/sheets/query", token_override=tok)
                return {
                    "spreadsheet": (meta.get("data") or {}).get("spreadsheet") or {},
                    "sheets": (sheets.get("data") or {}).get("sheets") or [],
                }

            if action == "read":
                raw_rng = str(inp.get("range") or "").strip()
                if not raw_rng:
                    sid = str(inp.get("sheet_id") or "").strip()
                    if not sid:
                        sheets = await feishu.api("GET", f"/open-apis/sheets/v3/spreadsheets/{enc_st}/sheets/query", token_override=tok)
                        slist = (sheets.get("data") or {}).get("sheets") or []
                        if not slist:
                            return {"values": []}
                        sid = str(slist[0].get("sheet_id") or "")
                    sid = validate_feishu_id(sid, "sheet_id")
                    rng = f"{sid}!A1:Z200"
                else:
                    rng = _validate_sheet_range(raw_rng)
                render_opt = "Formula" if inp.get("include_formulas") else "ToString"
                res = await feishu.api(
                    "GET",
                    f"/open-apis/sheets/v2/spreadsheets/{enc_st}/values/{urllib.parse.quote(rng, safe='!:')}",
                    query={"valueRenderOption": render_opt},
                    token_override=tok,
                )
                return res.get("data") or {}

            if action == "find":
                sid = validate_feishu_id(inp.get("sheet_id"), "sheet_id")
                find_str = str(inp.get("find") or "")
                if not find_str:
                    raise ValueError("find text is required")
                cond: Dict[str, Any] = {
                    "range": str(inp.get("range") or sid),
                    "match_case": bool(inp.get("match_case")),
                    "search_by_regex": bool(inp.get("search_by_regex")),
                }
                res = await feishu.api(
                    "POST",
                    f"/open-apis/sheets/v3/spreadsheets/{enc_st}/sheets/{urllib.parse.quote(sid, safe='')}/find",
                    {"find_condition": cond, "find": find_str},
                    token_override=tok,
                )
                return res.get("data") or {}

            if action == "export":
                ext = str(inp.get("file_extension") or "xlsx").lower()
                if ext not in ("xlsx", "csv", "pdf"):
                    raise ValueError("file_extension must be xlsx, csv, or pdf")
                raw_ticket = inp.get("task_id")
                if raw_ticket is not None and str(raw_ticket).strip():
                    ticket = validate_feishu_id(raw_ticket, "task_id")
                else:
                    create_body: Dict[str, Any] = {
                        "file_extension": ext,
                        "token": stoken,
                        "type": "sheet",
                    }
                    if ext == "csv" and inp.get("sheet_id"):
                        create_body["sub_id"] = validate_feishu_id(inp["sheet_id"], "sheet_id")
                    created = await feishu.api(
                        "POST",
                        "/open-apis/drive/v1/export_tasks",
                        create_body,
                        token_override=tok,
                    )
                    raw_created_ticket = (created.get("data") or {}).get("ticket")
                    if not raw_created_ticket:
                        raise RuntimeError("Feishu export_tasks returned no ticket")
                    ticket = validate_feishu_id(str(raw_created_ticket), "ticket")

                enc_ticket = urllib.parse.quote(ticket, safe="")
                while time.monotonic() < deadline - 2.0:
                    poll_timeout = min(15.0, max(2.0, deadline - time.monotonic()))
                    poll = await feishu.api(
                        "GET",
                        f"/open-apis/drive/v1/export_tasks/{enc_ticket}",
                        query={"token": stoken},
                        token_override=tok,
                        timeout=poll_timeout,
                    )
                    res_obj = (poll.get("data") or {}).get("result") or {}
                    job_status = int(res_obj.get("job_status", 1))
                    if job_status == 0 and res_obj.get("file_token"):
                        ftok = validate_feishu_id(res_obj["file_token"], "file_token")
                        raw, mime = await feishu.download_raw_path(
                            f"/open-apis/drive/v1/export_tasks/file/{urllib.parse.quote(ftok, safe='')}/download",
                            token_override=tok,
                            max_bytes=30 * 1024 * 1024,
                        )
                        fname = f"{res_obj.get('file_name') or stoken}.{ext}"
                        saved = save_sandbox_download(
                            auth_mgr.connector_id(),
                            raw,
                            suggested_name=fname,
                            mime_type=mime,
                        )
                        saved["spreadsheetToken"] = stoken
                        saved["taskId"] = ticket
                        return saved
                    if job_status >= 3:
                        raise RuntimeError(f"Sheet export failed: {res_obj.get('job_error_msg') or job_status}")
                    await asyncio.sleep(1.0)

                return {
                    "status": "in_progress",
                    "task_id": ticket,
                    "message": "Call feishu_sheet_read(action='export') again with task_id to check completion",
                }

            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"sheet.{action}"),
            fn=_run,
        )

    # #42 write
    @conn.mcp_tool(
        name="feishu_sheet_write",
        domain="sheet",
        description="Create a spreadsheet, write cell range, or append rows (`create`|`write`|`append`, max 5000x100).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "write", "append"]},
                "url": {"type": "string"},
                "spreadsheet_token": {"type": "string"},
                "title": {"type": "string"},
                "folder_token": {"type": "string"},
                "headers": {"type": "array", "items": {"type": "string"}},
                "data": {"type": "array", "items": {"type": "array"}},
                "range": {"type": "string"},
                "values": {"type": "array", "items": {"type": "array"}},
            },
            "required": ["action"],
        },
    )
    async def tool_sheet_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        def _validate_matrix(rows: Any) -> List[List[Any]]:
            if not isinstance(rows, list):
                return []
            if len(rows) > MAX_SHEET_WRITE_ROWS:
                raise ValueError(f"Row count ({len(rows)}) exceeds maximum {MAX_SHEET_WRITE_ROWS}")
            for row in rows:
                if isinstance(row, list) and len(row) > MAX_SHEET_WRITE_COLS:
                    raise ValueError(f"Column count ({len(row)}) exceeds maximum {MAX_SHEET_WRITE_COLS}")
            return rows

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "create":
                init_rows: List[List[Any]] = []
                if isinstance(inp.get("headers"), list) and inp["headers"]:
                    init_rows.append(inp["headers"])
                if isinstance(inp.get("data"), list):
                    init_rows.extend(inp["data"])
                if init_rows:
                    _validate_matrix(init_rows)
                body: Dict[str, Any] = {"title": str(inp.get("title") or "Untitled Sheet")}
                if inp.get("folder_token"):
                    body["folder_token"] = validate_feishu_id(inp["folder_token"], "folder_token")
                created = await feishu.api("POST", "/open-apis/sheets/v3/spreadsheets", body, token_override=tok)
                sp = (created.get("data") or {}).get("spreadsheet") or {}
                stoken = str(sp.get("spreadsheet_token") or "")
                if stoken and init_rows:
                    safe_st = validate_feishu_id(stoken, "spreadsheet_token")
                    enc_created_st = urllib.parse.quote(safe_st, safe="")
                    sheets = await feishu.api(
                        "GET",
                        f"/open-apis/sheets/v3/spreadsheets/{enc_created_st}/sheets/query",
                        token_override=tok,
                    )
                    slist = (sheets.get("data") or {}).get("sheets") or []
                    if slist:
                        sid = validate_feishu_id(slist[0].get("sheet_id"), "sheet_id")
                        await feishu.api(
                            "PUT",
                            f"/open-apis/sheets/v2/spreadsheets/{enc_created_st}/values",
                            {"valueRange": {"range": f"{sid}!A1", "values": init_rows}},
                            token_override=tok,
                        )
                return sp

            stoken = await _resolve_sheet_token(inp, tok)
            enc_st = urllib.parse.quote(stoken, safe="")
            rng = _validate_sheet_range(inp.get("range"))
            values = _validate_matrix(inp.get("values") or inp.get("data") or [])
            if action == "write":
                res = await feishu.api(
                    "PUT",
                    f"/open-apis/sheets/v2/spreadsheets/{enc_st}/values",
                    {"valueRange": {"range": rng, "values": values}},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "append":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/sheets/v2/spreadsheets/{enc_st}/values_append",
                    {"valueRange": {"range": rng, "values": values}},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"sheet.{action}"),
            fn=_run,
        )

    return {}
