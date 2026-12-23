"""Domain 9 MCP tools: Feishu Tasks v2 (4 tools: 1 read, 3 write)."""

from __future__ import annotations

import urllib.parse
from typing import Any, Dict, Optional

from auth import UatAuthManager
from client import FeishuClient, validate_feishu_id
from media import load_outbound_media_bytes
from scopes import scopes_for_action


def register_task_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register all 4 Tasks v2 tools (1 read, 3 write)."""

    def _auth_mode(inp: Dict[str, Any]) -> str:
        raw = str(inp.get("auth_type") or "").strip().lower()
        if raw == "tenant":
            return "tat"
        if raw == "user":
            return "uat"
        return "uat_or_tat"

    # #48 read
    @conn.mcp_tool(
        name="feishu_task_read",
        domain="task",
        description="Read Tasks v2 tasks, tasklists, subtasks, sections, or comments (`task`|`tasklist`|`subtask`|`section`|`comment`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "resource": {"type": "string", "enum": ["task", "tasklist", "subtask", "section", "comment"], "default": "task"},
                "action": {"type": "string", "enum": ["get", "list", "tasks"], "default": "list"},
                "task_guid": {"type": "string"},
                "tasklist_guid": {"type": "string"},
                "section_guid": {"type": "string"},
                "comment_id": {"type": "string"},
                "completed": {"type": "boolean"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
                "auth_type": {"type": "string", "enum": ["user", "tenant"]},
            },
        },
    )
    async def tool_task_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        resource = str(inp.get("resource") or "task").strip().lower()
        action = str(inp.get("action") or "list").strip().lower()
        q = {
            "user_id_type": "open_id",
            "page_size": inp.get("page_size") or 50,
            "page_token": inp.get("page_token"),
            "completed": inp.get("completed"),
        }

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if resource == "task":
                if action == "get":
                    guid = validate_feishu_id(inp.get("task_guid"), "task_guid")
                    res = await feishu.api(
                        "GET",
                        f"/open-apis/task/v2/tasks/{urllib.parse.quote(guid, safe='')}",
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                res = await feishu.api("GET", "/open-apis/task/v2/tasks", query=q, token_override=tok)
                return res.get("data") or {}

            if resource == "tasklist":
                if action == "get":
                    guid = validate_feishu_id(inp.get("tasklist_guid"), "tasklist_guid")
                    res = await feishu.api(
                        "GET",
                        f"/open-apis/task/v2/tasklists/{urllib.parse.quote(guid, safe='')}",
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "tasks":
                    guid = validate_feishu_id(inp.get("tasklist_guid"), "tasklist_guid")
                    res = await feishu.api(
                        "GET",
                        f"/open-apis/task/v2/tasklists/{urllib.parse.quote(guid, safe='')}/tasks",
                        query=q,
                        token_override=tok,
                    )
                    return res.get("data") or {}
                res = await feishu.api("GET", "/open-apis/task/v2/tasklists", query=q, token_override=tok)
                return res.get("data") or {}

            if resource == "subtask":
                guid = validate_feishu_id(inp.get("task_guid"), "task_guid")
                res = await feishu.api(
                    "GET",
                    f"/open-apis/task/v2/tasks/{urllib.parse.quote(guid, safe='')}/subtasks",
                    query=q,
                    token_override=tok,
                )
                return res.get("data") or {}

            if resource == "section":
                if action == "get":
                    sguid = validate_feishu_id(inp.get("section_guid"), "section_guid")
                    res = await feishu.api(
                        "GET",
                        f"/open-apis/task/v2/sections/{urllib.parse.quote(sguid, safe='')}",
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "tasks":
                    sguid = validate_feishu_id(inp.get("section_guid"), "section_guid")
                    res = await feishu.api(
                        "GET",
                        f"/open-apis/task/v2/sections/{urllib.parse.quote(sguid, safe='')}/tasks",
                        query=q,
                        token_override=tok,
                    )
                    return res.get("data") or {}
                tl_guid = validate_feishu_id(inp.get("tasklist_guid"), "tasklist_guid")
                res = await feishu.api(
                    "GET",
                    "/open-apis/task/v2/sections",
                    query={
                        **q,
                        "resource_type": "tasklist",
                        "resource_id": tl_guid,
                    },
                    token_override=tok,
                )
                return res.get("data") or {}

            if resource == "comment":
                if action == "get":
                    cid = validate_feishu_id(inp.get("comment_id"), "comment_id")
                    res = await feishu.api(
                        "GET",
                        f"/open-apis/task/v2/comments/{urllib.parse.quote(cid, safe='')}",
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                guid = validate_feishu_id(inp.get("task_guid"), "task_guid")
                res = await feishu.api(
                    "GET",
                    "/open-apis/task/v2/comments",
                    query={**q, "resource_type": "task", "resource_id": guid},
                    token_override=tok,
                )
                return res.get("data") or {}

            raise ValueError(f"Unsupported resource `{resource}`")

        sc_key = f"task.{resource}.{action}" if resource != "task" else f"task.{action}"
        return await auth_mgr.invoke_with_auth(
            auth_mode=_auth_mode(inp),
            required_scopes=scopes_for_action(sc_key) or scopes_for_action("task.list"),
            fn=_run,
        )

    # #49 write
    @conn.mcp_tool(
        name="feishu_task_write",
        domain="task",
        description="Create/update Tasks v2 tasks, subtasks, comments, members, or append steps (`task`|`subtask`|`comment`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "resource": {"type": "string", "enum": ["task", "subtask", "comment"], "default": "task"},
                "action": {"type": "string", "enum": ["create", "patch", "add_members", "append_steps"]},
                "task_guid": {"type": "string"},
                "subtask_guid": {"type": "string"},
                "comment_id": {"type": "string"},
                "summary": {"type": "string"},
                "description": {"type": "string"},
                "due": {"type": "object"},
                "start": {"type": "object"},
                "completed_at": {"type": "string"},
                "members": {"type": "array", "items": {"type": "object"}},
                "repeat_rule": {"type": "string"},
                "tasklists": {"type": "array", "items": {"type": "object"}},
                "task_steps": {"type": "array", "items": {"type": "object"}},
                "content": {"type": "string"},
                "reply_to_comment_id": {"type": "string"},
                "auth_type": {"type": "string", "enum": ["user", "tenant"]},
            },
            "required": ["action"],
        },
    )
    async def tool_task_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        resource = str(inp.get("resource") or "task").strip().lower()
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if resource == "comment":
                if action == "create":
                    guid = validate_feishu_id(inp.get("task_guid"), "task_guid")
                    body: Dict[str, Any] = {
                        "content": str(inp.get("content") or ""),
                        "resource_type": "task",
                        "resource_id": guid,
                    }
                    if inp.get("reply_to_comment_id"):
                        body["reply_to_comment_id"] = str(inp["reply_to_comment_id"])
                    res = await feishu.api(
                        "POST",
                        "/open-apis/task/v2/comments",
                        body,
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "patch":
                    cid = validate_feishu_id(inp.get("comment_id"), "comment_id")
                    res = await feishu.api(
                        "PATCH",
                        f"/open-apis/task/v2/comments/{urllib.parse.quote(cid, safe='')}",
                        {
                            "comment": {"content": str(inp.get("content") or "")},
                            "update_fields": ["content"],
                        },
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                raise ValueError(f"Unsupported action `{action}` for resource `comment`; expected create or patch")

            if resource == "subtask":
                if action == "create":
                    guid = validate_feishu_id(inp.get("task_guid"), "task_guid")
                    body = {"summary": str(inp.get("summary") or "Subtask")}
                    for k in ("description", "due", "start", "members"):
                        if inp.get(k) is not None:
                            body[k] = inp[k]
                    res = await feishu.api(
                        "POST",
                        f"/open-apis/task/v2/tasks/{urllib.parse.quote(guid, safe='')}/subtasks",
                        body,
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "patch":
                    if not inp.get("subtask_guid"):
                        raise ValueError(
                            "Updating a subtask requires `subtask_guid` (or use resource='task', action='patch' with the subtask's task_guid)"
                        )
                    sub_guid = validate_feishu_id(inp.get("subtask_guid"), "subtask_guid")
                    sub_patch: Dict[str, Any] = {}
                    update_fields = []
                    for k in ("summary", "description", "due", "start", "completed_at", "repeat_rule"):
                        if inp.get(k) is not None:
                            sub_patch[k] = inp[k]
                            update_fields.append(k)
                    res = await feishu.api(
                        "PATCH",
                        f"/open-apis/task/v2/tasks/{urllib.parse.quote(sub_guid, safe='')}",
                        {"task": sub_patch, "update_fields": update_fields},
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                raise ValueError(f"Unsupported action `{action}` for resource `subtask`; expected create or patch")

            # resource == "task"
            if action == "create":
                body = {"summary": str(inp.get("summary") or "Task")}
                for k in ("description", "due", "start", "completed_at", "members", "repeat_rule", "tasklists"):
                    if inp.get(k) is not None:
                        body[k] = inp[k]
                res = await feishu.api(
                    "POST",
                    "/open-apis/task/v2/tasks",
                    body,
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}

            guid = validate_feishu_id(inp.get("task_guid"), "task_guid")
            enc_guid = urllib.parse.quote(guid, safe="")
            if action == "patch":
                task_patch: Dict[str, Any] = {}
                update_fields = []
                for k in ("summary", "description", "due", "start", "completed_at", "repeat_rule"):
                    if inp.get(k) is not None:
                        task_patch[k] = inp[k]
                        update_fields.append(k)
                res = await feishu.api(
                    "PATCH",
                    f"/open-apis/task/v2/tasks/{enc_guid}",
                    {"task": task_patch, "update_fields": update_fields},
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "add_members":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/task/v2/tasks/{enc_guid}/add_members",
                    {"members": inp.get("members") or []},
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "append_steps":
                steps = inp.get("task_steps") or []
                created_subtasks = []
                for st in steps:
                    if isinstance(st, dict):
                        s_body = {"summary": str(st.get("summary") or st.get("title") or "Step")}
                        if st.get("description"):
                            s_body["description"] = str(st["description"])
                    else:
                        s_body = {"summary": str(st)}
                    r = await feishu.api(
                        "POST",
                        f"/open-apis/task/v2/tasks/{enc_guid}/subtasks",
                        s_body,
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    created_subtasks.append((r.get("data") or {}).get("subtask") or r.get("data"))
                return {"taskGuid": guid, "steps": created_subtasks}
            raise ValueError(f"Unsupported action `{action}`")

        sc_key = "task.comment.create" if resource == "comment" else "task.create"
        return await auth_mgr.invoke_with_auth(
            auth_mode=_auth_mode(inp),
            required_scopes=scopes_for_action(sc_key),
            fn=_run,
        )

    # #50 write
    @conn.mcp_tool(
        name="feishu_tasklist_section_write",
        domain="task",
        description="Create/update Tasks v2 tasklists or sections (`tasklist`|`section`: `create`|`patch`|`add_members`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "resource": {"type": "string", "enum": ["tasklist", "section"]},
                "action": {"type": "string", "enum": ["create", "patch", "add_members"]},
                "tasklist_guid": {"type": "string"},
                "section_guid": {"type": "string"},
                "resource_id": {"type": "string"},
                "name": {"type": "string"},
                "members": {"type": "array", "items": {"type": "object"}},
                "insert_before": {"type": "string"},
                "insert_after": {"type": "string"},
                "auth_type": {"type": "string", "enum": ["user", "tenant"]},
            },
            "required": ["resource", "action"],
        },
    )
    async def tool_tasklist_section_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        resource = str(inp.get("resource") or "").strip().lower()
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if resource == "tasklist":
                if action == "create":
                    body: Dict[str, Any] = {"name": str(inp.get("name") or "Tasklist")}
                    if inp.get("members"):
                        body["members"] = inp["members"]
                    res = await feishu.api(
                        "POST",
                        "/open-apis/task/v2/tasklists",
                        body,
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                guid = validate_feishu_id(inp.get("tasklist_guid"), "tasklist_guid")
                enc_guid = urllib.parse.quote(guid, safe="")
                if action == "patch":
                    res = await feishu.api(
                        "PATCH",
                        f"/open-apis/task/v2/tasklists/{enc_guid}",
                        {"tasklist": {"name": str(inp.get("name") or "")}, "update_fields": ["name"]},
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "add_members":
                    res = await feishu.api(
                        "POST",
                        f"/open-apis/task/v2/tasklists/{enc_guid}/add_members",
                        {"members": inp.get("members") or []},
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
            elif resource == "section":
                if action == "create":
                    body = {
                        "name": str(inp.get("name") or "Section"),
                        "resource_type": "tasklist",
                        "resource_id": str(inp.get("resource_id") or inp.get("tasklist_guid") or ""),
                    }
                    if inp.get("insert_before"):
                        body["insert_before"] = str(inp["insert_before"])
                    if inp.get("insert_after"):
                        body["insert_after"] = str(inp["insert_after"])
                    res = await feishu.api(
                        "POST",
                        "/open-apis/task/v2/sections",
                        body,
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
                if action == "patch":
                    sguid = validate_feishu_id(inp.get("section_guid"), "section_guid")
                    res = await feishu.api(
                        "PATCH",
                        f"/open-apis/task/v2/sections/{urllib.parse.quote(sguid, safe='')}",
                        {"section": {"name": str(inp.get("name") or "")}, "update_fields": ["name"]},
                        query={"user_id_type": "open_id"},
                        token_override=tok,
                    )
                    return res.get("data") or {}
            raise ValueError(f"Unsupported {resource}/{action}")

        return await auth_mgr.invoke_with_auth(
            auth_mode=_auth_mode(inp),
            required_scopes=scopes_for_action("task.tasklist.create"),
            fn=_run,
        )

    # #51 write — B3: local file upload validated by engine media_guard + Python media.py
    @conn.mcp_tool(
        name="feishu_task_attachment_agent",
        domain="task",
        description="Upload a local file attachment to a Task or register/update a Task Agent profile.",
        read_only=False,
        destructive=False,
        annotations={"yiLocalFileParams": ["file_path"]},
        input_schema={
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["upload_attachment", "register_agent", "update_agent_profile"],
                },
                "resource_id": {"type": "string"},
                "resource_type": {"type": "string", "default": "task"},
                "file_path": {"type": "string"},
                "name": {"type": "string"},
                "profile_content": {"type": "string"},
                "auth_type": {"type": "string", "enum": ["user", "tenant"]},
            },
            "required": ["action"],
        },
    )
    async def tool_task_attachment_agent(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "upload_attachment":
                rid = validate_feishu_id(inp.get("resource_id"), "resource_id")
                raw, name, _kind, mime = await load_outbound_media_bytes(
                    conn, file_path=str(inp.get("file_path") or ""), file_name=inp.get("name")
                )
                up = await feishu.upload_multipart(
                    "/open-apis/task/v2/attachments/upload",
                    {"resource_type": str(inp.get("resource_type") or "task"), "resource_id": rid},
                    "file",
                    name,
                    raw,
                    content_type=mime,
                    token_override=tok,
                )
                return up.get("data") or {}
            if action == "register_agent":
                res = await feishu.api(
                    "POST",
                    "/open-apis/task/v2/agents",
                    {"name": str(inp.get("name") or "Yi Task Agent")},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "update_agent_profile":
                res = await feishu.api(
                    "PATCH",
                    "/open-apis/task/v2/agents/profile",
                    {"content": str(inp.get("profile_content") or "")},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        sc_key = "task.attachment.upload" if action == "upload_attachment" else "task.agent.register"
        return await auth_mgr.invoke_with_auth(
            auth_mode=_auth_mode(inp),
            required_scopes=scopes_for_action(sc_key),
            fn=_run,
        )

    return {}
