"""Domain 6 MCP tools: Feishu Bitable / Base (10 tools: 3 read, 4 write, 3 destructive)."""

from __future__ import annotations

import urllib.parse
from typing import Any, Dict, Optional

from auth import UatAuthManager
from client import FeishuClient, validate_feishu_id
from scopes import scopes_for_action


def register_bitable_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register all 10 Bitable tools (3 read, 4 write, 3 destructive)."""

    # #31 read
    @conn.mcp_tool(
        name="feishu_bitable_app_read",
        domain="bitable",
        description="Get a Bitable app or list Bitable apps in Drive (`get`|`list`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["get", "list"]},
                "app_token": {"type": "string"},
                "folder_token": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_bitable_app_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "get":
                at = validate_feishu_id(inp.get("app_token"), "app_token")
                res = await feishu.api(
                    "GET",
                    f"/open-apis/bitable/v1/apps/{urllib.parse.quote(at, safe='')}",
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "list":
                res = await feishu.api(
                    "GET",
                    "/open-apis/drive/v1/files",
                    query={
                        "folder_token": inp.get("folder_token"),
                        "page_size": inp.get("page_size") or 50,
                        "page_token": inp.get("page_token"),
                    },
                    token_override=tok,
                )
                files = [
                    f
                    for f in ((res.get("data") or {}).get("files") or [])
                    if isinstance(f, dict) and f.get("type") == "bitable"
                ]
                return {"apps": files, "hasMore": bool((res.get("data") or {}).get("has_more"))}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"bitable.app.{action}"),
            fn=_run,
        )

    # #32 write
    @conn.mcp_tool(
        name="feishu_bitable_app_write",
        domain="bitable",
        description="Create, update, or copy a Bitable app (`create`|`patch`|`copy`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "patch", "copy"]},
                "app_token": {"type": "string"},
                "name": {"type": "string"},
                "folder_token": {"type": "string"},
                "is_advanced": {"type": "boolean"},
            },
            "required": ["action"],
        },
    )
    async def tool_bitable_app_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "create":
                body: Dict[str, Any] = {"name": str(inp.get("name") or "New Bitable")}
                if inp.get("folder_token"):
                    body["folder_token"] = validate_feishu_id(inp["folder_token"], "folder_token")
                res = await feishu.api("POST", "/open-apis/bitable/v1/apps", body, token_override=tok)
                return res.get("data") or {}
            at = validate_feishu_id(inp.get("app_token"), "app_token")
            enc_at = urllib.parse.quote(at, safe="")
            if action == "patch":
                body = {}
                if inp.get("name"):
                    body["name"] = str(inp["name"])
                if inp.get("is_advanced") is not None:
                    body["is_advanced"] = bool(inp["is_advanced"])
                res = await feishu.api("PUT", f"/open-apis/bitable/v1/apps/{enc_at}", body, token_override=tok)
                return res.get("data") or {}
            if action == "copy":
                body = {"name": str(inp.get("name") or "Bitable Copy")}
                if inp.get("folder_token"):
                    body["folder_token"] = validate_feishu_id(inp["folder_token"], "folder_token")
                res = await feishu.api("POST", f"/open-apis/bitable/v1/apps/{enc_at}/copy", body, token_override=tok)
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"bitable.app.{action}"),
            fn=_run,
        )

    # #33 read
    @conn.mcp_tool(
        name="feishu_bitable_table_read",
        domain="bitable",
        description="List tables, fields, or views (or get a view) in a Bitable app (`table`|`field`|`view`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "resource": {"type": "string", "enum": ["table", "field", "view"], "default": "table"},
                "action": {"type": "string", "enum": ["list", "get"], "default": "list"},
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "view_id": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["app_token"],
        },
    )
    async def tool_bitable_table_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        resource = str(inp.get("resource") or "table").strip().lower()
        action = str(inp.get("action") or "list").strip().lower()
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        enc_at = urllib.parse.quote(at, safe="")
        q = {"page_size": inp.get("page_size") or 50, "page_token": inp.get("page_token")}

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if resource == "table":
                res = await feishu.api("GET", f"/open-apis/bitable/v1/apps/{enc_at}/tables", query=q, token_override=tok)
                return res.get("data") or {}
            tid = validate_feishu_id(inp.get("table_id"), "table_id")
            enc_tid = urllib.parse.quote(tid, safe="")
            if resource == "field":
                res = await feishu.api(
                    "GET",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/fields",
                    query=q,
                    token_override=tok,
                )
                return res.get("data") or {}
            if resource == "view":
                if action == "get":
                    vid = validate_feishu_id(inp.get("view_id"), "view_id")
                    res = await feishu.api(
                        "GET",
                        f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/views/{urllib.parse.quote(vid, safe='')}",
                        token_override=tok,
                    )
                    return res.get("data") or {}
                res = await feishu.api(
                    "GET",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/views",
                    query=q,
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported resource `{resource}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"bitable.{resource}.list"),
            fn=_run,
        )

    # #34 write
    @conn.mcp_tool(
        name="feishu_bitable_table_write",
        domain="bitable",
        description="Create or update Bitable tables (`create`|`batch_create`|`patch`) or views (`create`|`patch`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "resource": {"type": "string", "enum": ["table", "view"], "default": "table"},
                "action": {
                    "type": "string",
                    "enum": ["create", "batch_create", "patch"],
                    "description": "Operation to perform (`batch_create` is supported for `table` only).",
                },
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "table": {"type": "object"},
                "tables": {"type": "array", "items": {"type": "object"}},
                "name": {"type": "string"},
                "view_id": {"type": "string"},
                "view_name": {"type": "string"},
                "view_type": {"type": "string"},
            },
            "required": ["action", "app_token"],
        },
    )
    async def tool_bitable_table_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        resource = str(inp.get("resource") or "table").strip().lower()
        action = str(inp.get("action") or "").strip().lower()
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        enc_at = urllib.parse.quote(at, safe="")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if resource == "table":
                if action == "create":
                    tbl = inp.get("table") if isinstance(inp.get("table"), dict) else {"name": str(inp.get("name") or "Table")}
                    res = await feishu.api(
                        "POST",
                        f"/open-apis/bitable/v1/apps/{enc_at}/tables",
                        {"table": tbl},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "batch_create":
                    res = await feishu.api(
                        "POST",
                        f"/open-apis/bitable/v1/apps/{enc_at}/tables/batch_create",
                        {"tables": inp.get("tables") or []},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "patch":
                    tid = validate_feishu_id(inp.get("table_id"), "table_id")
                    res = await feishu.api(
                        "PATCH",
                        f"/open-apis/bitable/v1/apps/{enc_at}/tables/{urllib.parse.quote(tid, safe='')}",
                        {"name": str(inp.get("name") or "")},
                        token_override=tok,
                    )
                    return res.get("data") or {}
            elif resource == "view":
                tid = validate_feishu_id(inp.get("table_id"), "table_id")
                enc_tid = urllib.parse.quote(tid, safe="")
                if action == "create":
                    body: Dict[str, Any] = {"view_name": str(inp.get("view_name") or "View")}
                    if inp.get("view_type"):
                        body["view_type"] = str(inp["view_type"])
                    res = await feishu.api(
                        "POST",
                        f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/views",
                        body,
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "patch":
                    vid = validate_feishu_id(inp.get("view_id"), "view_id")
                    res = await feishu.api(
                        "PATCH",
                        f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/views/{urllib.parse.quote(vid, safe='')}",
                        {"view_name": str(inp.get("view_name") or "")},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "batch_create":
                    raise ValueError("`batch_create` is only supported for resource='table', not resource='view'")
            raise ValueError(f"Unsupported {resource}/{action}")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"bitable.{resource}.{action}"),
            fn=_run,
        )

    # #35 destructive — B5: added `feishu_bitable_table_delete` (`base:table:delete` & `view.delete`)
    @conn.mcp_tool(
        name="feishu_bitable_table_delete",
        domain="bitable",
        description="Permanently delete a Bitable table or view (`delete_table`|`delete_view`, high-sensitivity destructive).",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["delete_table", "delete_view"]},
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "view_id": {"type": "string"},
            },
            "required": ["action", "app_token", "table_id"],
        },
    )
    async def tool_bitable_table_delete(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        tid = validate_feishu_id(inp.get("table_id"), "table_id")
        enc_at = urllib.parse.quote(at, safe="")
        enc_tid = urllib.parse.quote(tid, safe="")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "delete_table":
                await feishu.api("DELETE", f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}", token_override=tok)
                return {"deleted": True, "tableId": tid}
            if action == "delete_view":
                vid = validate_feishu_id(inp.get("view_id"), "view_id")
                await feishu.api(
                    "DELETE",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/views/{urllib.parse.quote(vid, safe='')}",
                    token_override=tok,
                )
                return {"deleted": True, "viewId": vid}
            raise ValueError(f"Unsupported action `{action}`; expected delete_table or delete_view")

        sc_key = "bitable.table.delete" if action == "delete_table" else "bitable.view.delete"
        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(sc_key),
            fn=_run,
        )

    # #36 write
    @conn.mcp_tool(
        name="feishu_bitable_field_write",
        domain="bitable",
        description="Create or update a field (column) in a Bitable table (`create`|`update`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "update"]},
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "field_id": {"type": "string"},
                "field_name": {"type": "string"},
                "type": {"type": "integer"},
                "property": {"type": "object"},
            },
            "required": ["action", "app_token", "table_id", "field_name", "type"],
        },
    )
    async def tool_bitable_field_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        tid = validate_feishu_id(inp.get("table_id"), "table_id")
        enc_at = urllib.parse.quote(at, safe="")
        enc_tid = urllib.parse.quote(tid, safe="")
        body: Dict[str, Any] = {"field_name": str(inp["field_name"]), "type": int(inp["type"])}
        if isinstance(inp.get("property"), dict):
            body["property"] = inp["property"]

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "create":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/fields",
                    body,
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "update":
                fid = validate_feishu_id(inp.get("field_id"), "field_id")
                res = await feishu.api(
                    "PUT",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/fields/{urllib.parse.quote(fid, safe='')}",
                    body,
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"bitable.field.{action}"),
            fn=_run,
        )

    # #37 destructive
    @conn.mcp_tool(
        name="feishu_bitable_field_delete",
        domain="bitable",
        description="Delete a field (column) from a Bitable table.",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "field_id": {"type": "string"},
            },
            "required": ["app_token", "table_id", "field_id"],
        },
    )
    async def tool_bitable_field_delete(inp: Dict[str, Any]) -> Dict[str, Any]:
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        tid = validate_feishu_id(inp.get("table_id"), "table_id")
        fid = validate_feishu_id(inp.get("field_id"), "field_id")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            res = await feishu.api(
                "DELETE",
                f"/open-apis/bitable/v1/apps/{urllib.parse.quote(at, safe='')}/tables/{urllib.parse.quote(tid, safe='')}/fields/{urllib.parse.quote(fid, safe='')}",
                token_override=tok,
            )
            return res.get("data") or {"deleted": True, "fieldId": fid}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("bitable.field.delete"),
            fn=_run,
        )

    # #38 read
    @conn.mcp_tool(
        name="feishu_bitable_record_read",
        domain="bitable",
        description="Query Bitable records with structured filter, sort, view_id, and field selection.",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "view_id": {"type": "string"},
                "field_names": {"type": "array", "items": {"type": "string"}},
                "filter": {"type": "object"},
                "sort": {"type": "array", "items": {"type": "object"}},
                "automatic_fields": {"type": "boolean"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["app_token", "table_id"],
        },
    )
    async def tool_bitable_record_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        tid = validate_feishu_id(inp.get("table_id"), "table_id")
        body: Dict[str, Any] = {}
        for k in ("view_id", "field_names", "filter", "sort", "automatic_fields"):
            if inp.get(k) is not None:
                body[k] = inp[k]

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            res = await feishu.api(
                "POST",
                f"/open-apis/bitable/v1/apps/{urllib.parse.quote(at, safe='')}/tables/{urllib.parse.quote(tid, safe='')}/records/search",
                body,
                query={
                    "user_id_type": "open_id",
                    "page_size": min(500, max(1, int(inp.get("page_size") or 50))),
                    "page_token": inp.get("page_token"),
                },
                token_override=tok,
            )
            return res.get("data") or {}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("bitable.record.list"),
            fn=_run,
        )

    # #39 write
    @conn.mcp_tool(
        name="feishu_bitable_record_write",
        domain="bitable",
        description="Create or update single/batch Bitable records (`create`|`update`|`batch_create`|`batch_update`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "update", "batch_create", "batch_update"]},
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "record_id": {"type": "string"},
                "fields": {"type": "object"},
                "records": {"type": "array", "items": {"type": "object"}},
            },
            "required": ["action", "app_token", "table_id"],
        },
    )
    async def tool_bitable_record_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        tid = validate_feishu_id(inp.get("table_id"), "table_id")
        enc_at = urllib.parse.quote(at, safe="")
        enc_tid = urllib.parse.quote(tid, safe="")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "create":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/records",
                    {"fields": inp.get("fields") or {}},
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "update":
                rid = validate_feishu_id(inp.get("record_id"), "record_id")
                res = await feishu.api(
                    "PUT",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/records/{urllib.parse.quote(rid, safe='')}",
                    {"fields": inp.get("fields") or {}},
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "batch_create":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/records/batch_create",
                    {"records": inp.get("records") or []},
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "batch_update":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/records/batch_update",
                    {"records": inp.get("records") or []},
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"bitable.record.{action}"),
            fn=_run,
        )

    # #40 destructive
    @conn.mcp_tool(
        name="feishu_bitable_record_delete",
        domain="bitable",
        description="Delete one or a batch of Bitable records (`delete`|`batch_delete`).",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["delete", "batch_delete"]},
                "app_token": {"type": "string"},
                "table_id": {"type": "string"},
                "record_id": {"type": "string"},
                "record_ids": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["action", "app_token", "table_id"],
        },
    )
    async def tool_bitable_record_delete(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        at = validate_feishu_id(inp.get("app_token"), "app_token")
        tid = validate_feishu_id(inp.get("table_id"), "table_id")
        enc_at = urllib.parse.quote(at, safe="")
        enc_tid = urllib.parse.quote(tid, safe="")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "delete":
                rid = validate_feishu_id(inp.get("record_id"), "record_id")
                res = await feishu.api(
                    "DELETE",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/records/{urllib.parse.quote(rid, safe='')}",
                    token_override=tok,
                )
                return res.get("data") or {"deleted": True, "recordId": rid}
            if action == "batch_delete":
                rids = [validate_feishu_id(x, "record_id") for x in (inp.get("record_ids") or [])]
                res = await feishu.api(
                    "POST",
                    f"/open-apis/bitable/v1/apps/{enc_at}/tables/{enc_tid}/records/batch_delete",
                    {"records": rids},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"bitable.record.{action}"),
            fn=_run,
        )

    return {}
