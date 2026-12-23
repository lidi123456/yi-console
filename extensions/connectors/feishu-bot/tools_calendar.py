"""Domain 8 MCP tools: Feishu Calendar, Events, Attendees & FreeBusy (5 tools: 2 read, 2 write, 1 destructive)."""

from __future__ import annotations

import datetime
import re
import urllib.parse
from typing import Any, Dict, Optional

from auth import UatAuthManager
from client import FeishuClient, validate_path_segment
from scopes import scopes_for_action

_INT_STR_RE = re.compile(r"\A-?\d+\Z")
_DATE_ONLY_RE = re.compile(r"\A\d{4}-\d{2}-\d{2}\Z")


def _norm_calendar_time(val: Any) -> Optional[Dict[str, Any]]:
    """Normalize Calendar v4 start_time/end_time into `{"timestamp": "<unix_sec>"}` or `{"date": "YYYY-MM-DD"}`."""
    if val is None:
        return None
    if isinstance(val, dict):
        return val
    if isinstance(val, bool):
        raise ValueError(f"Invalid calendar time value: {val!r}")
    if isinstance(val, (int, float)):
        ts = int(val)
        if abs(ts) >= 10**12:
            ts //= 1000
        return {"timestamp": str(ts)}
    if isinstance(val, str):
        s = val.strip()
        if not s:
            return None
        if _INT_STR_RE.fullmatch(s):
            ts = int(s)
            if len(s.lstrip("-")) >= 13:
                ts //= 1000
            return {"timestamp": str(ts)}
        if _DATE_ONLY_RE.fullmatch(s):
            datetime.date.fromisoformat(s)
            return {"date": s}
        iso = s[:-1] + "+00:00" if s.endswith(("Z", "z")) else s
        try:
            dt = datetime.datetime.fromisoformat(iso)
        except ValueError as exc:
            raise ValueError(
                f"Invalid calendar time {val!r}: expected Unix seconds, YYYY-MM-DD, or ISO 8601 datetime"
            ) from exc
        return {"timestamp": str(int(dt.timestamp()))}
    raise ValueError(f"Unsupported calendar time value: {val!r}")


def _norm_calendar_query_time(val: Any) -> Optional[str]:
    """Normalize Calendar v4 query parameter start_time/end_time into a Unix timestamp string."""
    norm = _norm_calendar_time(val)
    if norm is None:
        return None
    if "timestamp" in norm and norm["timestamp"] is not None:
        return str(norm["timestamp"])
    if "date" in norm and norm["date"]:
        dt = datetime.datetime.fromisoformat(f"{norm['date']}T00:00:00+00:00")
        return str(int(dt.timestamp()))
    raise ValueError(f"Unsupported calendar query time value: {val!r}")


def register_calendar_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register all 5 Calendar tools (2 read, 2 write, 1 destructive)."""

    async def _resolve_calendar_id(inp: Dict[str, Any], tok: Optional[str]) -> str:
        raw_cid = inp.get("calendar_id")
        if raw_cid is not None and str(raw_cid).strip():
            return validate_path_segment(raw_cid, "calendar_id", allow_email_chars=True)
        res = await feishu.api("POST", "/open-apis/calendar/v4/calendars/primary", {}, token_override=tok)
        cals = (res.get("data") or {}).get("calendars") or []
        if cals and isinstance(cals[0], dict):
            cal = cals[0].get("calendar") or {}
            if cal.get("calendar_id"):
                return validate_path_segment(str(cal["calendar_id"]), "calendar_id", allow_email_chars=True)
        return "primary"

    # #43 read
    @conn.mcp_tool(
        name="feishu_calendar_read",
        domain="calendar",
        description="List/get calendars, get primary calendar, or query user free/busy (`list`|`get`|`primary`|`freebusy`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "get", "primary", "freebusy"]},
                "calendar_id": {"type": "string"},
                "user_ids": {"type": "array", "items": {"type": "string"}},
                "time_min": {"type": "string"},
                "time_max": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_calendar_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "list":
                res = await feishu.api(
                    "GET",
                    "/open-apis/calendar/v4/calendars",
                    query={"page_size": inp.get("page_size") or 50, "page_token": inp.get("page_token")},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "primary":
                res = await feishu.api("POST", "/open-apis/calendar/v4/calendars/primary", {}, token_override=tok)
                return res.get("data") or {}
            if action == "get":
                cid = validate_path_segment(inp.get("calendar_id"), "calendar_id", allow_email_chars=True)
                res = await feishu.api(
                    "GET",
                    f"/open-apis/calendar/v4/calendars/{urllib.parse.quote(cid, safe='')}",
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "freebusy":
                raw_uids = inp.get("user_ids")
                if not isinstance(raw_uids, list) or not raw_uids:
                    raise ValueError("freebusy requires a non-empty `user_ids` array")
                uids = [str(u).strip() for u in raw_uids if isinstance(u, str) and u.strip()]
                if not uids:
                    raise ValueError("freebusy requires at least one non-empty user ID in `user_ids`")
                time_min = str(inp.get("time_min") or "").strip()
                time_max = str(inp.get("time_max") or "").strip()
                if not time_min or not time_max:
                    raise ValueError("freebusy requires non-empty `time_min` and `time_max`")
                body: Dict[str, Any] = {
                    "time_min": time_min,
                    "time_max": time_max,
                    "user_ids": uids,
                }
                res = await feishu.api(
                    "POST",
                    "/open-apis/calendar/v4/freebusy/batch",
                    body,
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"calendar.{action}"),
            fn=_run,
        )

    # #44 read
    @conn.mcp_tool(
        name="feishu_calendar_event_read",
        domain="calendar",
        description="Read/search calendar events, recurring instances, or attendees (`list`|`get`|`search`|`instances`|`instance_view`|`list_attendees`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "get", "search", "instances", "instance_view", "list_attendees"],
                },
                "calendar_id": {"type": "string"},
                "event_id": {"type": "string"},
                "query": {"type": "string"},
                "start_time": {"type": "string"},
                "end_time": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_calendar_event_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            cid = await _resolve_calendar_id(inp, tok)
            enc_cid = urllib.parse.quote(cid, safe="")
            norm_start = _norm_calendar_query_time(inp.get("start_time"))
            norm_end = _norm_calendar_query_time(inp.get("end_time"))
            if action == "list":
                res = await feishu.api(
                    "GET",
                    f"/open-apis/calendar/v4/calendars/{enc_cid}/events",
                    query={
                        "start_time": norm_start,
                        "end_time": norm_end,
                        "page_size": inp.get("page_size") or 50,
                        "page_token": inp.get("page_token"),
                    },
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "instance_view":
                res = await feishu.api(
                    "GET",
                    f"/open-apis/calendar/v4/calendars/{enc_cid}/events/instance_view",
                    query={"start_time": norm_start, "end_time": norm_end},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "search":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/calendar/v4/calendars/{enc_cid}/events/search",
                    {"query": str(inp.get("query") or "")},
                    query={"page_size": inp.get("page_size") or 50, "page_token": inp.get("page_token")},
                    token_override=tok,
                )
                return res.get("data") or {}
            eid = validate_path_segment(inp.get("event_id"), "event_id")
            enc_eid = urllib.parse.quote(eid, safe="")
            if action == "get":
                res = await feishu.api("GET", f"/open-apis/calendar/v4/calendars/{enc_cid}/events/{enc_eid}", token_override=tok)
                return res.get("data") or {}
            if action == "instances":
                res = await feishu.api(
                    "GET",
                    f"/open-apis/calendar/v4/calendars/{enc_cid}/events/{enc_eid}/instances",
                    query={
                        "start_time": norm_start,
                        "end_time": norm_end,
                        "page_size": inp.get("page_size") or 50,
                    },
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "list_attendees":
                res = await feishu.api(
                    "GET",
                    f"/open-apis/calendar/v4/calendars/{enc_cid}/events/{enc_eid}/attendees",
                    query={"user_id_type": "open_id", "page_size": inp.get("page_size") or 50, "page_token": inp.get("page_token")},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("calendar.event.list"),
            fn=_run,
        )

    # #45 write
    @conn.mcp_tool(
        name="feishu_calendar_event_write",
        domain="calendar",
        description="Create, update, or RSVP to a Feishu calendar event (`create`|`patch`|`reply`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "patch", "reply"]},
                "calendar_id": {"type": "string"},
                "event_id": {"type": "string"},
                "summary": {"type": "string"},
                "description": {"type": "string"},
                "start_time": {"type": ["object", "string"]},
                "end_time": {"type": ["object", "string"]},
                "location": {"type": "object"},
                "recurrence": {"type": "string"},
                "reminders": {"type": "array"},
                "vchat": {"type": "object"},
                "attendees": {"type": "array"},
                "rsvp_status": {"type": "string", "enum": ["accept", "decline", "tentative"]},
            },
            "required": ["action"],
        },
    )
    async def tool_calendar_event_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            cid = await _resolve_calendar_id(inp, tok)
            enc_cid = urllib.parse.quote(cid, safe="")
            if action == "reply":
                eid = validate_path_segment(inp.get("event_id"), "event_id")
                res = await feishu.api(
                    "POST",
                    f"/open-apis/calendar/v4/calendars/{enc_cid}/events/{urllib.parse.quote(eid, safe='')}/reply",
                    {"rsvp_status": str(inp.get("rsvp_status") or "accept")},
                    token_override=tok,
                )
                return res.get("data") or {"replied": True}

            body: Dict[str, Any] = {}
            for k in ("summary", "description", "location", "recurrence", "reminders", "vchat"):
                if inp.get(k) is not None:
                    body[k] = inp[k]
            if inp.get("start_time") is not None:
                body["start_time"] = _norm_calendar_time(inp["start_time"])
            if inp.get("end_time") is not None:
                body["end_time"] = _norm_calendar_time(inp["end_time"])

            if action == "create":
                res = await feishu.api("POST", f"/open-apis/calendar/v4/calendars/{enc_cid}/events", body, token_override=tok)
                data = res.get("data") or {}
                ev = data.get("event") or {}
                if ev.get("event_id") and isinstance(inp.get("attendees"), list) and inp["attendees"]:
                    created_eid = validate_path_segment(str(ev["event_id"]), "event_id")
                    await feishu.api(
                        "POST",
                        f"/open-apis/calendar/v4/calendars/{enc_cid}/events/{urllib.parse.quote(created_eid, safe='')}/attendees",
                        {"attendees": inp["attendees"], "need_notification": True},
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                return data
            if action == "patch":
                eid = validate_path_segment(inp.get("event_id"), "event_id")
                res = await feishu.api(
                    "PATCH",
                    f"/open-apis/calendar/v4/calendars/{enc_cid}/events/{urllib.parse.quote(eid, safe='')}",
                    body,
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        req_scopes = list(scopes_for_action(f"calendar.event.{action}"))
        if action == "create" and isinstance(inp.get("attendees"), list) and inp["attendees"]:
            for sc in scopes_for_action("calendar.attendee.create"):
                if sc not in req_scopes:
                    req_scopes.append(sc)
        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=req_scopes,
            fn=_run,
        )

    # #46 write
    @conn.mcp_tool(
        name="feishu_calendar_attendee_add",
        domain="calendar",
        description="Add attendees to an existing Feishu calendar event.",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "calendar_id": {"type": "string"},
                "event_id": {"type": "string"},
                "attendees": {"type": "array", "items": {"type": "object"}},
                "need_notification": {"type": "boolean", "default": True},
            },
            "required": ["event_id", "attendees"],
        },
    )
    async def tool_calendar_attendee_add(inp: Dict[str, Any]) -> Dict[str, Any]:
        eid = validate_path_segment(inp.get("event_id"), "event_id")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            cid = await _resolve_calendar_id(inp, tok)
            res = await feishu.api(
                "POST",
                f"/open-apis/calendar/v4/calendars/{urllib.parse.quote(cid, safe='')}/events/{urllib.parse.quote(eid, safe='')}/attendees",
                {
                    "attendees": inp.get("attendees") or [],
                    "need_notification": bool(inp.get("need_notification", True)),
                },
                query={"user_id_type": "open_id"},
                token_override=tok,
            )
            return res.get("data") or {}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("calendar.attendee.create"),
            fn=_run,
        )

    # #47 destructive (`calendar:calendar.event:delete`)
    @conn.mcp_tool(
        name="feishu_calendar_event_delete",
        domain="calendar",
        description="Permanently delete a Feishu calendar event (high-sensitivity destructive).",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "calendar_id": {"type": "string"},
                "event_id": {"type": "string"},
                "need_notification": {"type": "boolean", "default": True},
            },
            "required": ["event_id"],
        },
    )
    async def tool_calendar_event_delete(inp: Dict[str, Any]) -> Dict[str, Any]:
        eid = validate_path_segment(inp.get("event_id"), "event_id")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            cid = await _resolve_calendar_id(inp, tok)
            await feishu.api(
                "DELETE",
                f"/open-apis/calendar/v4/calendars/{urllib.parse.quote(cid, safe='')}/events/{urllib.parse.quote(eid, safe='')}",
                query={"need_notification": bool(inp.get("need_notification", True))},
                token_override=tok,
            )
            return {"deleted": True, "calendarId": cid, "eventId": eid}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("calendar.event.delete"),
            fn=_run,
        )

    return {}
