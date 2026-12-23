"""Shared MCP tool helpers plus Domain 10 & 11 tools: Contacts (User), OAuth management, and AskUserQuestion."""

from __future__ import annotations

import datetime
import re
import secrets
import time
import urllib.parse
from typing import Any, Dict, List, Optional, Tuple

from auth import UatAuthManager
from client import FeishuClient, validate_feishu_id
from messaging import build_ask_user_form_card
from scopes import all_unique_user_scopes, filter_non_sensitive_scopes, scopes_for_action

ASYNC_TOOL_BUDGET_SEC = 40.0

_FEISHU_DOC_URL_RE = re.compile(
    r"https?://[^/\s]+/(?:docx|docs|wiki|sheets|base|file)/([A-Za-z0-9_-]{8,128})",
    re.IGNORECASE,
)


def parse_doc_or_url_token(raw: Any, field_name: str = "doc_id") -> Tuple[str, Optional[str]]:
    """Extract `(token, kind_hint)` from a raw Feishu token or Feishu URL, validating the token strictly."""
    if not isinstance(raw, str) or not raw:
        raise ValueError(f"Missing required {field_name}")
    if raw.startswith(("http://", "https://")) and raw == raw.strip():
        m = _FEISHU_DOC_URL_RE.search(raw)
        if not m:
            raise ValueError(f"Unable to extract Feishu document token from URL: {raw!r}")
        token = validate_feishu_id(m.group(1), field_name)
        kind = None
        for k in ("/wiki/", "/docx/", "/docs/", "/sheets/", "/base/", "/file/"):
            if k in raw.lower():
                kind = k.strip("/")
                break
        return token, kind
    return validate_feishu_id(raw, field_name), None


async def resolve_wiki_token_if_needed(
    feishu: FeishuClient,
    uat: Optional[str],
    token: str,
    kind_hint: Optional[str],
) -> Tuple[str, str]:
    """If `kind_hint == 'wiki'`, resolve Wiki node token to its underlying `(obj_token, obj_type)`."""
    if kind_hint != "wiki":
        return token, kind_hint or "docx"
    safe = validate_feishu_id(token, "wikiToken")
    res = await feishu.api(
        "GET",
        "/open-apis/wiki/v2/spaces/get_node",
        query={"token": safe},
        token_override=uat,
    )
    node = (res.get("data") or {}).get("node") or {}
    obj_tok = str(node.get("obj_token") or token)
    obj_type = str(node.get("obj_type") or "docx")
    return obj_tok, obj_type


def resolve_relative_time_range(relative_time: Optional[str]) -> Tuple[Optional[str], Optional[str]]:
    """Convert relative time shorthand (`today`, `yesterday`, `last_7_days`, `last_30_days`, `this_week`)
    into Unix epoch second strings `(start_time, end_time)`."""
    if not relative_time:
        return None, None
    key = relative_time.strip().lower()
    now = datetime.datetime.now()
    today_start = now.replace(hour=0, minute=0, second=0, microsecond=0)
    if key == "today":
        start, end = today_start, now
    elif key == "yesterday":
        start = today_start - datetime.timedelta(days=1)
        end = today_start - datetime.timedelta(seconds=1)
    elif key in ("last_7_days", "last7days", "7d"):
        start, end = now - datetime.timedelta(days=7), now
    elif key in ("last_30_days", "last30days", "30d"):
        start, end = now - datetime.timedelta(days=30), now
    elif key in ("this_week", "week"):
        start = today_start - datetime.timedelta(days=today_start.weekday())
        end = now
    elif key in ("this_month", "month"):
        start = today_start.replace(day=1)
        end = now
    else:
        return None, None
    return str(int(start.timestamp())), str(int(end.timestamp()))


def register_common_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register Domain 10 & 11 tools (6 tools: 3 read, 2 write, 1 destructive)."""

    @conn.mcp_tool(
        name="feishu_get_user",
        domain="user",
        description="Get Feishu user profile(s) by openId/user_id, batch user_ids, or current UAT user.",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "openId": {"type": "string", "description": "Legacy compatible user open_id"},
                "user_id": {"type": "string", "description": "Single user open_id"},
                "user_ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Batch list of open_ids (max 50)",
                },
                "user_id_type": {"type": "string", "enum": ["open_id", "union_id", "user_id"]},
            },
        },
    )
    async def tool_get_user(inp: Dict[str, Any]) -> Dict[str, Any]:
        id_type = str(inp.get("user_id_type") or "open_id")
        if id_type not in ("open_id", "union_id", "user_id"):
            raise ValueError(f"Invalid user_id_type: {id_type!r}")

        raw_batch = inp.get("user_ids")
        if isinstance(raw_batch, list) and raw_batch:
            valid_ids = [validate_feishu_id(x, "user_id") for x in raw_batch[:50]]

            async def _batch(tok: Optional[str]) -> Dict[str, Any]:
                res = await feishu.api(
                    "POST",
                    "/open-apis/contact/v3/users/basic_batch",
                    {"user_ids": valid_ids},
                    query={"user_id_type": id_type},
                    token_override=tok,
                )
                return {"users": (res.get("data") or {}).get("users") or []}

            return await auth_mgr.invoke_with_auth(
                auth_mode="uat_or_tat",
                required_scopes=scopes_for_action("contact.user.batch"),
                fn=_batch,
            )

        raw_oid = inp.get("openId") if "openId" in inp else inp.get("user_id")
        if raw_oid is not None:
            oid = validate_feishu_id(raw_oid, "openId")

            async def _single(tok: Optional[str]) -> Dict[str, Any]:
                res = await feishu.api(
                    "GET",
                    f"/open-apis/contact/v3/users/{urllib.parse.quote(oid, safe='')}?user_id_type={id_type}",
                    token_override=tok,
                )
                u = (res.get("data") or {}).get("user") or {}
                return {
                    "openId": oid,
                    "name": u.get("name"),
                    "enName": u.get("en_name"),
                    "email": u.get("email"),
                    "mobile": u.get("mobile"),
                    "departmentIds": u.get("department_ids") or [],
                }

            return await auth_mgr.invoke_with_auth(
                auth_mode="uat_or_tat",
                required_scopes=scopes_for_action("contact.user.get"),
                fn=_single,
            )

        # Omit IDs -> inspect current authorized UAT user
        async def _self_user(tok: Optional[str]) -> Dict[str, Any]:
            res = await feishu.api("GET", "/open-apis/authen/v1/user_info", token_override=tok)
            u = res.get("data") or {}
            return {
                "openId": u.get("open_id"),
                "name": u.get("name"),
                "enName": u.get("en_name"),
                "email": u.get("email"),
            }

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("contact.user.get"),
            fn=_self_user,
        )

    @conn.mcp_tool(
        name="feishu_search_user",
        domain="user",
        description="Search Feishu directory users by keyword (UAT).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["query"],
        },
    )
    async def tool_search_user(inp: Dict[str, Any]) -> Dict[str, Any]:
        q = str(inp.get("query") or "").strip()
        if not q:
            raise ValueError("query is required")
        ps = min(50, max(1, int(inp.get("page_size") or 20)))

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            res = await feishu.api(
                "GET",
                "/open-apis/search/v1/user",
                query={"query": q, "page_size": ps, "page_token": inp.get("page_token")},
                token_override=tok,
            )
            data = res.get("data") or {}
            return {
                "users": data.get("users") or [],
                "hasMore": bool(data.get("has_more")),
                "pageToken": data.get("page_token"),
            }

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("contact.user.search"),
            fn=_run,
        )

    @conn.mcp_tool(
        name="feishu_oauth_status",
        domain="oauth",
        description="Check current Feishu UAT user authorization status and granted scopes (no raw tokens).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {"user_open_id": {"type": "string"}},
        },
    )
    async def tool_oauth_status(inp: Dict[str, Any]) -> Dict[str, Any]:
        uid = auth_mgr.default_user_open_id(inp.get("user_open_id"))
        metas = auth_mgr.store.list_tokens_meta(auth_mgr.connector_id(), feishu.app_id if feishu.app_id else None)
        matched = [m for m in metas if not uid or m.get("userOpenId") == uid]
        if not matched:
            return {
                "authorized": False,
                "userOpenId": uid or None,
                "scopes": [],
                "expiresAt": None,
            }
        rec = matched[0]
        scopes = [s for s in str(rec.get("scope") or "").split() if s and s != "offline_access"]
        exp = int(rec.get("expiresAt") or 0)
        return {
            "authorized": True,
            "userOpenId": rec.get("userOpenId"),
            "userName": rec.get("userName") or None,
            "scopeCount": len(scopes),
            "scopes": scopes,
            "expiresAt": exp * 1000 if exp else None,
            "expired": bool(exp and exp <= int(time.time())),
        }

    @conn.mcp_tool(
        name="feishu_oauth_authorize",
        domain="oauth",
        description="Start non-blocking Feishu UAT OAuth Device Flow (`authorize` or `batch_auth`, excludes sensitive scopes).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["authorize", "batch_auth"], "default": "authorize"},
                "scopes": {"type": "array", "items": {"type": "string"}},
                "user_open_id": {"type": "string"},
                "chat_id": {"type": "string"},
                "send_card": {"type": "boolean", "default": True},
            },
        },
    )
    async def tool_oauth_authorize(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "authorize").strip().lower()
        raw_scopes = inp.get("scopes")
        if action == "batch_auth":
            base_scopes = (
                [str(s).strip() for s in raw_scopes if str(s).strip()]
                if isinstance(raw_scopes, list) and raw_scopes
                else all_unique_user_scopes(include_sensitive=False)
            )
            requested = filter_non_sensitive_scopes(base_scopes)
        else:
            if isinstance(raw_scopes, list) and raw_scopes:
                requested = [str(s).strip() for s in raw_scopes if str(s).strip()]
            else:
                requested = all_unique_user_scopes(include_sensitive=False)

        missing_app = await auth_mgr.scope_checker.missing_app_scopes(feishu, requested, token_type="user")
        if missing_app:
            return await auth_mgr.handle_app_scope_missing(
                missing_app,
                chat_id=inp.get("chat_id"),
                user_open_id=inp.get("user_open_id"),
            )

        return await auth_mgr.start_device_auth_nonblocking(
            requested,
            user_open_id=inp.get("user_open_id"),
            chat_id=inp.get("chat_id"),
            send_card=bool(inp.get("send_card", True)),
        )

    @conn.mcp_tool(
        name="feishu_oauth_revoke",
        domain="oauth",
        description="Revoke and permanently delete stored Feishu UAT user credentials.",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {"user_open_id": {"type": "string"}},
        },
    )
    async def tool_oauth_revoke(inp: Dict[str, Any]) -> Dict[str, Any]:
        user_oid = str(inp.get("user_open_id") or "").strip() or None
        removed = auth_mgr.store.delete_all_for_connector(auth_mgr.connector_id(), user_open_id=user_oid)
        auth_mgr.clear_memory_cache()
        await auth_mgr.push_status_metrics("ok", "UAT credentials revoked")
        return {"revoked": True, "removedCount": removed}

    @conn.mcp_tool(
        name="feishu_ask_user_question",
        domain="im",
        description="Send a Feishu CardKit v2 interactive form card to collect structured answers.",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "chat_id": {"type": "string", "description": "Target chat_id (oc_...) or open_id (ou_...)"},
                "questions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "header": {"type": "string"},
                            "question": {"type": "string"},
                            "options": {"type": "array"},
                            "multiSelect": {"type": "boolean"},
                        },
                        "required": ["question"],
                    },
                },
            },
            "required": ["chat_id", "questions"],
        },
    )
    async def tool_ask_user_question(inp: Dict[str, Any]) -> Dict[str, Any]:
        target = validate_feishu_id(inp.get("chat_id"), "chat_id")
        questions = inp.get("questions")
        if not isinstance(questions, list) or not questions:
            raise ValueError("questions must be a non-empty array")
        req_id = f"ask_{secrets.token_hex(6)}"
        card = build_ask_user_form_card(req_id, target, questions)
        rtype = "open_id" if target.startswith("ou_") else "chat_id"
        mid = await feishu.send_message(rtype, target, "interactive", card)
        return {"sent": True, "requestId": req_id, "messageId": mid}

    return {"tool_get_user": tool_get_user}
