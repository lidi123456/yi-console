"""Domains 3, 4 & 5 MCP tools: Doc/Wiki Search, Wiki Spaces/Nodes, Drive Files & Permissions (11 tools: 5 read, 3 write, 3 destructive)."""

from __future__ import annotations

import base64
import binascii
import time
import urllib.parse
import zlib
from typing import Any, Dict, List, Optional

from auth import UatAuthManager
from client import FeishuClient, validate_feishu_id, validate_path_segment
from media import load_outbound_media_bytes, save_sandbox_download
from scopes import scopes_for_action
from tools_common import ASYNC_TOOL_BUDGET_SEC

UPLOAD_ALL_LIMIT_BYTES = 20 * 1024 * 1024
CHUNK_SIZE_BYTES = 4 * 1024 * 1024
MAX_BASE64_UPLOAD_RAW_BYTES = 30 * 1024 * 1024
MAX_BASE64_UPLOAD_ENCODED_BYTES = 40 * 1024 * 1024


def register_drive_wiki_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register Search (1), Wiki (4), Drive (3), and Drive Perm (3) tools = 11 tools."""

    # #20 read
    @conn.mcp_tool(
        name="feishu_search_doc_wiki",
        domain="wiki",
        description="Search Feishu Docs and Wiki pages by keyword and filters (UAT).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "doc_types": {"type": "array", "items": {"type": "string"}},
                "creator_ids": {"type": "array", "items": {"type": "string"}},
                "only_title": {"type": "boolean"},
                "sort_type": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["query"],
        },
    )
    async def tool_search_doc_wiki(inp: Dict[str, Any]) -> Dict[str, Any]:
        q = str(inp.get("query") or "").strip()
        if not q:
            raise ValueError("query is required")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            body: Dict[str, Any] = {
                "search_key": q,
                "count": min(50, max(1, int(inp.get("page_size") or 20))),
            }
            if inp.get("doc_types"):
                body["docs_types"] = inp["doc_types"]
            if inp.get("creator_ids"):
                body["owner_ids"] = inp["creator_ids"]
            if inp.get("only_title") is not None:
                body["only_title"] = bool(inp["only_title"])
            if inp.get("page_token"):
                body["offset"] = int(inp["page_token"]) if str(inp["page_token"]).isdigit() else 0
            res = await feishu.api("POST", "/open-apis/suite/docs-api/search/object", body, token_override=tok)
            return res.get("data") or {}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("search.doc_wiki"),
            fn=_run,
        )

    # #21 read
    @conn.mcp_tool(
        name="feishu_wiki_space_read",
        domain="wiki",
        description="List Wiki spaces or get one Wiki space (`list`|`get`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "get"]},
                "space_id": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_wiki_space_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "get":
                sid = validate_feishu_id(inp.get("space_id"), "space_id")
                res = await feishu.api("GET", f"/open-apis/wiki/v2/spaces/{urllib.parse.quote(sid, safe='')}", token_override=tok)
                return res.get("data") or {}
            if action == "list":
                res = await feishu.api(
                    "GET",
                    "/open-apis/wiki/v2/spaces",
                    query={"page_size": inp.get("page_size") or 20, "page_token": inp.get("page_token")},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("wiki.space.get" if action == "get" else "wiki.space.list"),
            fn=_run,
        )

    # #22 write
    @conn.mcp_tool(
        name="feishu_wiki_space_create",
        domain="wiki",
        description="Create a new Feishu Wiki knowledge space.",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "description": {"type": "string"},
            },
            "required": ["name"],
        },
    )
    async def tool_wiki_space_create(inp: Dict[str, Any]) -> Dict[str, Any]:
        name = str(inp.get("name") or "").strip()
        if not name:
            raise ValueError("name is required")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            body: Dict[str, Any] = {"name": name}
            if inp.get("description"):
                body["description"] = str(inp["description"])
            res = await feishu.api("POST", "/open-apis/wiki/v2/spaces", body, token_override=tok)
            return res.get("data") or {}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("wiki.space.create"),
            fn=_run,
        )

    # #23 read
    @conn.mcp_tool(
        name="feishu_wiki_node_read",
        domain="wiki",
        description="List child nodes in a Wiki space or get one Wiki node (`list`|`get`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "get"]},
                "space_id": {"type": "string"},
                "parent_node_token": {"type": "string"},
                "token": {"type": "string"},
                "obj_type": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_wiki_node_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "get":
                ntok = validate_feishu_id(inp.get("token"), "token")
                res = await feishu.api(
                    "GET",
                    "/open-apis/wiki/v2/spaces/get_node",
                    query={"token": ntok, "obj_type": inp.get("obj_type")},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "list":
                sid = validate_feishu_id(inp.get("space_id"), "space_id")
                res = await feishu.api(
                    "GET",
                    f"/open-apis/wiki/v2/spaces/{urllib.parse.quote(sid, safe='')}/nodes",
                    query={
                        "parent_node_token": inp.get("parent_node_token"),
                        "page_size": inp.get("page_size") or 20,
                        "page_token": inp.get("page_token"),
                    },
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("wiki.node.get" if action == "get" else "wiki.node.list"),
            fn=_run,
        )

    # #24 write
    @conn.mcp_tool(
        name="feishu_wiki_node_write",
        domain="wiki",
        description="Create, move, or copy a Wiki space node (`create`|`move`|`copy`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "move", "copy"]},
                "space_id": {"type": "string"},
                "node_token": {"type": "string"},
                "parent_node_token": {"type": "string"},
                "target_space_id": {"type": "string"},
                "target_parent_token": {"type": "string"},
                "obj_type": {"type": "string", "default": "docx"},
                "node_type": {"type": "string", "default": "origin"},
                "title": {"type": "string"},
            },
            "required": ["action", "space_id"],
        },
    )
    async def tool_wiki_node_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        sid = validate_feishu_id(inp.get("space_id"), "space_id")
        enc_sid = urllib.parse.quote(sid, safe="")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "create":
                body: Dict[str, Any] = {
                    "obj_type": str(inp.get("obj_type") or "docx"),
                    "node_type": str(inp.get("node_type") or "origin"),
                }
                if inp.get("parent_node_token"):
                    body["parent_node_token"] = validate_feishu_id(inp["parent_node_token"], "parent_node_token")
                if inp.get("title"):
                    body["title"] = str(inp["title"])
                res = await feishu.api("POST", f"/open-apis/wiki/v2/spaces/{enc_sid}/nodes", body, token_override=tok)
                return res.get("data") or {}
            ntok = validate_feishu_id(inp.get("node_token"), "node_token")
            enc_ntok = urllib.parse.quote(ntok, safe="")
            if action == "move":
                body = {}
                if inp.get("target_parent_token"):
                    body["target_parent_token"] = validate_feishu_id(inp["target_parent_token"], "target_parent_token")
                if inp.get("target_space_id"):
                    body["target_space_id"] = validate_feishu_id(inp["target_space_id"], "target_space_id")
                res = await feishu.api(
                    "POST",
                    f"/open-apis/wiki/v2/spaces/{enc_sid}/nodes/{enc_ntok}/move",
                    body,
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "copy":
                body = {}
                if inp.get("target_space_id"):
                    body["target_space_id"] = validate_feishu_id(inp["target_space_id"], "target_space_id")
                if inp.get("target_parent_token"):
                    body["target_parent_token"] = validate_feishu_id(inp["target_parent_token"], "target_parent_token")
                if inp.get("title"):
                    body["title"] = str(inp["title"])
                res = await feishu.api(
                    "POST",
                    f"/open-apis/wiki/v2/spaces/{enc_sid}/nodes/{enc_ntok}/copy",
                    body,
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"wiki.node.{action}"),
            fn=_run,
        )

    # #25 read — B2: ZERO arbitrary output_path; download writes strictly to sandbox dir!
    @conn.mcp_tool(
        name="feishu_drive_file_read",
        domain="drive",
        description="List Drive folder files, get metadata, or download a file to the sandbox download directory (`list`|`get_meta`|`download`).",
        read_only=True,
        destructive=False,
        annotations={"yiSandboxDownloadActions": ["download"]},
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "get_meta", "download"]},
                "folder_token": {"type": "string"},
                "request_docs": {"type": "array", "items": {"type": "object"}},
                "file_token": {"type": "string"},
                "file_name": {"type": "string"},
                "order_by": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_drive_file_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "list":
                res = await feishu.api(
                    "GET",
                    "/open-apis/drive/v1/files",
                    query={
                        "folder_token": inp.get("folder_token"),
                        "order_by": inp.get("order_by"),
                        "page_size": inp.get("page_size") or 50,
                        "page_token": inp.get("page_token"),
                    },
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "get_meta":
                req_docs = inp.get("request_docs")
                if not isinstance(req_docs, list) or not req_docs:
                    if inp.get("file_token"):
                        req_docs = [{"doc_token": validate_feishu_id(inp["file_token"], "file_token"), "doc_type": "file"}]
                    else:
                        raise ValueError("request_docs or file_token is required for get_meta")
                res = await feishu.api(
                    "POST",
                    "/open-apis/drive/v1/metas/batch_query",
                    {"request_docs": req_docs},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "download":
                ftok = validate_feishu_id(inp.get("file_token"), "file_token")
                raw, mime = await feishu.download_raw_path(
                    f"/open-apis/drive/v1/files/{urllib.parse.quote(ftok, safe='')}/download",
                    token_override=tok,
                    max_bytes=30 * 1024 * 1024,
                )
                saved = save_sandbox_download(
                    auth_mgr.connector_id(),
                    raw,
                    suggested_name=inp.get("file_name"),
                    mime_type=mime,
                )
                saved["fileToken"] = ftok
                return saved
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"drive.file.{action}"),
            fn=_run,
        )

    # #26 write — B3: local file path validated by engine media_guard + Python media.py; <=40s chunked upload budget
    @conn.mcp_tool(
        name="feishu_drive_file_write",
        domain="drive",
        description="Upload (<=20MB single / >20MB chunked <=40s), copy, move, or create folder in Feishu Drive (`upload`|`copy`|`move`|`mkdir`).",
        read_only=False,
        destructive=False,
        annotations={"yiLocalFileParams": ["file_path"]},
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["upload", "copy", "move", "mkdir"]},
                "folder_token": {"type": "string"},
                "file_path": {"type": "string"},
                "file_content_base64": {"type": "string"},
                "file_token": {"type": "string"},
                "name": {"type": "string"},
                "type": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_drive_file_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        deadline = time.monotonic() + ASYNC_TOOL_BUDGET_SEC

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "mkdir":
                name = str(inp.get("name") or "").strip()
                if not name:
                    raise ValueError("name is required for mkdir")
                res = await feishu.api(
                    "POST",
                    "/open-apis/drive/v1/files/create_folder",
                    {"name": name, "folder_token": str(inp.get("folder_token") or "")},
                    token_override=tok,
                )
                return res.get("data") or {}

            if action == "copy":
                ftok = validate_feishu_id(inp.get("file_token"), "file_token")
                res = await feishu.api(
                    "POST",
                    f"/open-apis/drive/v1/files/{urllib.parse.quote(ftok, safe='')}/copy",
                    {
                        "name": str(inp.get("name") or "Copy"),
                        "type": str(inp.get("type") or "file"),
                        "folder_token": str(inp.get("folder_token") or ""),
                    },
                    token_override=tok,
                )
                return res.get("data") or {}

            if action == "move":
                ftok = validate_feishu_id(inp.get("file_token"), "file_token")
                res = await feishu.api(
                    "POST",
                    f"/open-apis/drive/v1/files/{urllib.parse.quote(ftok, safe='')}/move",
                    {
                        "type": str(inp.get("type") or "file"),
                        "folder_token": str(inp.get("folder_token") or ""),
                    },
                    token_override=tok,
                )
                return res.get("data") or {}

            if action == "upload":
                folder = str(inp.get("folder_token") or "")
                if inp.get("file_path"):
                    raw, name, _kind, mime = await load_outbound_media_bytes(
                        conn, file_path=str(inp["file_path"]), file_name=inp.get("name")
                    )
                elif inp.get("file_content_base64") is not None:
                    b64_raw = inp["file_content_base64"]
                    if not isinstance(b64_raw, str) or not b64_raw.strip():
                        raise ValueError("file_content_base64 must be a non-empty base64 string")
                    if len(b64_raw) > MAX_BASE64_UPLOAD_ENCODED_BYTES:
                        raise ValueError(
                            f"file_content_base64 size ({len(b64_raw)} bytes) exceeds maximum allowed ({MAX_BASE64_UPLOAD_ENCODED_BYTES} bytes)"
                        )
                    b64_clean = "".join(b64_raw.split())
                    try:
                        raw = base64.b64decode(b64_clean, validate=True)
                    except (binascii.Error, ValueError) as exc:
                        raise ValueError(f"Invalid base64 in file_content_base64: {exc}") from exc
                    if len(raw) > MAX_BASE64_UPLOAD_RAW_BYTES:
                        raise ValueError(
                            f"Decoded file_content_base64 size ({len(raw)} bytes) exceeds maximum allowed ({MAX_BASE64_UPLOAD_RAW_BYTES} bytes)"
                        )
                    name = str(inp.get("name") or "upload.bin")
                    mime = "application/octet-stream"
                else:
                    raise ValueError("upload requires file_path or file_content_base64")

                if len(raw) <= UPLOAD_ALL_LIMIT_BYTES:
                    up = await feishu.upload_multipart(
                        "/open-apis/drive/v1/files/upload_all",
                        {
                            "file_name": name,
                            "parent_type": "explorer",
                            "parent_node": folder,
                            "size": str(len(raw)),
                        },
                        "file",
                        name,
                        raw,
                        content_type=mime,
                        token_override=tok,
                    )
                    return up.get("data") or {}

                # >20 MiB 3-step chunked upload with <=40s deadline guard
                prep = await feishu.api(
                    "POST",
                    "/open-apis/drive/v1/files/upload_prepare",
                    {
                        "file_name": name,
                        "parent_type": "explorer",
                        "parent_node": folder,
                        "size": len(raw),
                    },
                    token_override=tok,
                )
                pdata = prep.get("data") or {}
                upload_id = str(pdata.get("upload_id") or "").strip()
                if not upload_id:
                    raise RuntimeError("Feishu Drive upload_prepare returned an empty upload_id")
                block_size = int(pdata.get("block_size") or CHUNK_SIZE_BYTES)
                block_num = int(pdata.get("block_num") or ((len(raw) + block_size - 1) // block_size))
                for seq in range(block_num):
                    if time.monotonic() > deadline - 3.0:
                        return {
                            "status": "in_progress",
                            "task_id": upload_id,
                            "uploadedParts": seq,
                            "totalParts": block_num,
                            "message": "Chunked upload exceeded 40s budget; retry with smaller file or resume",
                        }
                    chunk = raw[seq * block_size : (seq + 1) * block_size]
                    checksum = str(zlib.adler32(chunk) & 0xFFFFFFFF)
                    await feishu.upload_multipart(
                        "/open-apis/drive/v1/files/upload_part",
                        {
                            "upload_id": upload_id,
                            "seq": str(seq),
                            "size": str(len(chunk)),
                            "checksum": checksum,
                        },
                        "file",
                        name,
                        chunk,
                        token_override=tok,
                    )
                fin = await feishu.api(
                    "POST",
                    "/open-apis/drive/v1/files/upload_finish",
                    {"upload_id": upload_id, "block_num": block_num},
                    token_override=tok,
                )
                return fin.get("data") or {}

            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"drive.file.{action}"),
            fn=_run,
        )

    # #27 destructive (`space:document:delete`)
    @conn.mcp_tool(
        name="feishu_drive_file_delete",
        domain="drive",
        description="Permanently delete a file or folder in Feishu Drive (high-sensitivity destructive).",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "file_token": {"type": "string"},
                "type": {"type": "string", "enum": ["file", "docx", "doc", "sheet", "bitable", "folder", "mindnote", "slides"]},
            },
            "required": ["file_token", "type"],
        },
    )
    async def tool_drive_file_delete(inp: Dict[str, Any]) -> Dict[str, Any]:
        ftok = validate_feishu_id(inp.get("file_token"), "file_token")
        ftype = str(inp.get("type") or "file")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            res = await feishu.api(
                "DELETE",
                f"/open-apis/drive/v1/files/{urllib.parse.quote(ftok, safe='')}",
                query={"type": ftype},
                token_override=tok,
            )
            return res.get("data") or {"deleted": True, "fileToken": ftok}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("drive.file.delete"),
            fn=_run,
        )

    # #28 read
    @conn.mcp_tool(
        name="feishu_drive_perm_list",
        domain="drive",
        description="List collaborator permissions on a Feishu Drive file/doc/sheet/bitable/wiki.",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "token": {"type": "string"},
                "type": {"type": "string", "enum": ["doc", "docx", "sheet", "bitable", "file", "wiki", "folder"]},
            },
            "required": ["token", "type"],
        },
    )
    async def tool_drive_perm_list(inp: Dict[str, Any]) -> Dict[str, Any]:
        ftok = validate_feishu_id(inp.get("token"), "token")
        ftype = str(inp.get("type") or "docx")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            res = await feishu.api(
                "GET",
                f"/open-apis/drive/v1/permissions/{urllib.parse.quote(ftok, safe='')}/members",
                query={"type": ftype},
                token_override=tok,
            )
            return res.get("data") or {}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("drive.perm.list"),
            fn=_run,
        )

    # #29 destructive — B5: elevated to destructive to prevent unauthorized document sharing
    @conn.mcp_tool(
        name="feishu_drive_perm_write",
        domain="drive",
        description="Grant or update collaborator permissions on a Feishu Drive resource (destructive: sharing change).",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "update"]},
                "token": {"type": "string"},
                "type": {"type": "string"},
                "member_type": {"type": "string", "enum": ["email", "openid", "unionid", "openchat", "opendepartmentid", "userid"]},
                "member_id": {"type": "string"},
                "perm": {"type": "string", "enum": ["view", "edit", "full_access"]},
            },
            "required": ["action", "token", "type", "member_type", "member_id", "perm"],
        },
    )
    async def tool_drive_perm_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        ftok = validate_feishu_id(inp.get("token"), "token")
        enc_tok = urllib.parse.quote(ftok, safe="")
        ftype = str(inp.get("type") or "docx")
        mtype = str(inp.get("member_type") or "openid")
        mid = validate_path_segment(inp.get("member_id"), "member_id", allow_email_chars=True)
        perm = str(inp.get("perm") or "view")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "create":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/drive/v1/permissions/{enc_tok}/members",
                    {"member_type": mtype, "member_id": mid, "perm": perm},
                    query={"type": ftype},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "update":
                res = await feishu.api(
                    "PUT",
                    f"/open-apis/drive/v1/permissions/{enc_tok}/members/{urllib.parse.quote(mid, safe='')}",
                    {"member_type": mtype, "perm": perm},
                    query={"type": ftype},
                    token_override=tok,
                )
                return res.get("data") or {}
            raise ValueError(f"Unsupported action `{action}`")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(f"drive.perm.{action}"),
            fn=_run,
        )

    # #30 destructive
    @conn.mcp_tool(
        name="feishu_drive_perm_delete",
        domain="drive",
        description="Remove a collaborator's permission from a Feishu Drive resource.",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "token": {"type": "string"},
                "type": {"type": "string"},
                "member_type": {"type": "string"},
                "member_id": {"type": "string"},
            },
            "required": ["token", "type", "member_type", "member_id"],
        },
    )
    async def tool_drive_perm_delete(inp: Dict[str, Any]) -> Dict[str, Any]:
        ftok = validate_feishu_id(inp.get("token"), "token")
        mid = validate_path_segment(inp.get("member_id"), "member_id", allow_email_chars=True)

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            res = await feishu.api(
                "DELETE",
                f"/open-apis/drive/v1/permissions/{urllib.parse.quote(ftok, safe='')}/members/{urllib.parse.quote(mid, safe='')}",
                query={"type": str(inp.get("type") or "docx"), "member_type": str(inp.get("member_type") or "openid")},
                token_override=tok,
            )
            return res.get("data") or {"deleted": True}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("drive.perm.delete"),
            fn=_run,
        )

    return {}
