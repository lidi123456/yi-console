"""Domain 2 MCP tools: Feishu Cloud Docs via official Hosted MCP (`mcp.feishu.cn/mcp`) with pure OAPI fallback,
Comments, and Document Media (8 standard tools + 1 compat alias `feishu_read_doc` = 9 entries: 3+1 read, 4 write, 1 destructive)."""

from __future__ import annotations

import asyncio
import time
import urllib.parse
from typing import Any, Dict, List, Optional

from auth import UatAuthManager
from client import FeishuApiError, FeishuClient, derive_hosted_mcp_url, validate_feishu_id
from media import load_outbound_media_bytes, save_sandbox_download
from scopes import scopes_for_action
from tools_common import ASYNC_TOOL_BUDGET_SEC, parse_doc_or_url_token, resolve_wiki_token_if_needed

_SAFE_UPDATE_MODES = frozenset({"append", "insert_before", "insert_after", "replace_range", "replace_all"})
_DESTRUCTIVE_UPDATE_MODES = frozenset({"overwrite", "delete_range"})


def _markdown_to_simple_blocks(markdown: str) -> List[Dict[str, Any]]:
    blocks: List[Dict[str, Any]] = []
    for line in (markdown or "").splitlines():
        txt = line.rstrip()
        if not txt:
            continue
        blocks.append(
            {
                "block_type": 2,
                "text": {"elements": [{"text_run": {"content": txt[:2000]}}]},
            }
        )
        if len(blocks) >= 50:
            break
    return blocks


def register_docs_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register all 8 standard Docs tools + 1 legacy compat alias `feishu_read_doc`."""

    async def _fetch_doc_impl(raw_doc_id: Any, offset: Optional[int] = None, limit: Optional[int] = None) -> Dict[str, Any]:
        token, kind_hint = parse_doc_or_url_token(raw_doc_id, "documentId")
        hosted_url = derive_hosted_mcp_url(feishu.domain)

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if tok and hosted_url:
                args: Dict[str, Any] = {"doc_id": str(raw_doc_id)}
                if offset is not None:
                    args["offset"] = int(offset)
                if limit is not None:
                    args["limit"] = int(limit)
                try:
                    mcp_res = await feishu.call_hosted_mcp("fetch-doc", args, tok, timeout=30.0)
                    mcp_res.setdefault("documentId", token)
                    mcp_res.setdefault("source", "mcp")
                    return mcp_res
                except FeishuApiError:
                    raise
                except Exception:
                    pass  # Fall back to OAPI below

            obj_token, _ = await resolve_wiki_token_if_needed(feishu, tok, token, kind_hint)
            safe_id = validate_feishu_id(obj_token, "documentId")
            res = await feishu.api(
                "GET",
                f"/open-apis/docx/v1/documents/{urllib.parse.quote(safe_id, safe='')}/raw_content",
                token_override=tok,
            )
            content = str((res.get("data") or {}).get("content") or "")
            start = max(0, int(offset or 0))
            lim = int(limit) if limit is not None else 20000
            sliced = content[start : start + lim]
            return {
                "documentId": safe_id,
                "content": sliced,
                "totalLength": len(content),
                "hasMore": (start + lim) < len(content),
                "source": "oapi",
            }

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat_or_tat",
            required_scopes=scopes_for_action("doc.fetch"),
            fn=_run,
        )

    # #12 read
    @conn.mcp_tool(
        name="feishu_fetch_doc",
        domain="doc",
        description="Read a Feishu Docx/Wiki document as Markdown (Hosted MCP with OAPI fallback).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "doc_id": {"type": "string", "description": "Document token or full Feishu Docx/Wiki URL"},
                "offset": {"type": "integer"},
                "limit": {"type": "integer"},
            },
            "required": ["doc_id"],
        },
    )
    async def tool_fetch_doc(inp: Dict[str, Any]) -> Dict[str, Any]:
        return await _fetch_doc_impl(inp.get("doc_id"), inp.get("offset"), inp.get("limit"))

    # #12b [compat alias] read
    @conn.mcp_tool(
        name="feishu_read_doc",
        domain="doc",
        description="Read a Feishu Docx document (backward-compatible alias for feishu_fetch_doc).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "documentId": {"type": "string"},
                "doc_id": {"type": "string"},
                "offset": {"type": "integer"},
                "limit": {"type": "integer"},
            },
        },
    )
    async def tool_read_doc(inp: Dict[str, Any]) -> Dict[str, Any]:
        raw = inp.get("documentId") if "documentId" in inp else inp.get("doc_id")
        return await _fetch_doc_impl(raw, inp.get("offset"), inp.get("limit"))

    # #13 write (<=40s async budget)
    @conn.mcp_tool(
        name="feishu_create_doc",
        domain="doc",
        description="Create a Feishu Docx from Markdown (Hosted MCP with OAPI fallback, <=40s async budget).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "title": {"type": "string"},
                "markdown": {"type": "string"},
                "folder_token": {"type": "string"},
                "wiki_node": {"type": "string"},
                "wiki_space": {"type": "string"},
                "task_id": {"type": "string", "description": "Check an in-progress create-doc task"},
            },
        },
    )
    async def tool_create_doc(inp: Dict[str, Any]) -> Dict[str, Any]:
        hosted_url = derive_hosted_mcp_url(feishu.domain)
        deadline = time.monotonic() + ASYNC_TOOL_BUDGET_SEC

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if tok and hosted_url:
                args: Dict[str, Any] = {}
                for k in ("title", "markdown", "folder_token", "wiki_node", "wiki_space", "task_id"):
                    if inp.get(k) is not None:
                        args[k] = inp[k]
                try:
                    remaining = max(5.0, deadline - time.monotonic())
                    res = await feishu.call_hosted_mcp("create-doc", args, tok, timeout=min(35.0, remaining))
                    if res.get("task_id") and not res.get("doc_id") and not res.get("document_id"):
                        while time.monotonic() < deadline - 2.0:
                            await asyncio.sleep(1.5)
                            poll_timeout = min(15.0, max(2.0, deadline - time.monotonic()))
                            poll = await feishu.call_hosted_mcp("create-doc", {"task_id": res["task_id"]}, tok, timeout=poll_timeout)
                            if poll.get("doc_id") or poll.get("document_id") or poll.get("status") == "done":
                                poll["source"] = "mcp"
                                return poll
                        return {
                            "status": "in_progress",
                            "task_id": res["task_id"],
                            "message": "Call feishu_create_doc again with task_id to check completion",
                        }
                    res["source"] = "mcp"
                    return res
                except FeishuApiError:
                    raise
                except Exception:
                    pass

            # Pure OAPI fallback
            title = str(inp.get("title") or "Untitled")
            body: Dict[str, Any] = {"title": title}
            if inp.get("folder_token"):
                body["folder_token"] = validate_feishu_id(inp["folder_token"], "folder_token")
            created = await feishu.api("POST", "/open-apis/docx/v1/documents", body, token_override=tok)
            doc = (created.get("data") or {}).get("document") or {}
            doc_id = str(doc.get("document_id") or "")
            md = str(inp.get("markdown") or "")
            if doc_id and md.strip():
                safe_doc_id = validate_feishu_id(doc_id, "documentId")
                blocks = _markdown_to_simple_blocks(md)
                if blocks:
                    await feishu.api(
                        "POST",
                        f"/open-apis/docx/v1/documents/{urllib.parse.quote(safe_doc_id, safe='')}/blocks/{urllib.parse.quote(safe_doc_id, safe='')}/children",
                        {"children": blocks},
                        token_override=tok,
                    )
            return {"documentId": doc_id, "title": doc.get("title") or title, "source": "oapi"}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("doc.create"),
            fn=_run,
        )

    async def _update_doc_common(inp: Dict[str, Any], mode: str) -> Dict[str, Any]:
        raw_doc = inp.get("doc_id")
        token, kind_hint = parse_doc_or_url_token(raw_doc, "doc_id")
        hosted_url = derive_hosted_mcp_url(feishu.domain)
        deadline = time.monotonic() + ASYNC_TOOL_BUDGET_SEC
        scope_key = "doc.overwrite" if mode == "overwrite" else ("doc.delete_range" if mode == "delete_range" else "doc.update")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if tok and hosted_url:
                args: Dict[str, Any] = {"doc_id": str(raw_doc), "mode": mode}
                for k in ("markdown", "selection_with_ellipsis", "selection_by_title", "task_id"):
                    if inp.get(k) is not None:
                        args[k] = inp[k]
                try:
                    remaining = max(5.0, deadline - time.monotonic())
                    res = await feishu.call_hosted_mcp("update-doc", args, tok, timeout=min(35.0, remaining))
                    if res.get("task_id") and res.get("status") in ("pending", "in_progress", "processing"):
                        while time.monotonic() < deadline - 2.0:
                            await asyncio.sleep(1.5)
                            poll_timeout = min(15.0, max(2.0, deadline - time.monotonic()))
                            poll = await feishu.call_hosted_mcp("update-doc", {"doc_id": str(raw_doc), "task_id": res["task_id"]}, tok, timeout=poll_timeout)
                            if poll.get("status") not in ("pending", "in_progress", "processing"):
                                poll["source"] = "mcp"
                                return poll
                        return {
                            "status": "in_progress",
                            "task_id": res["task_id"],
                            "message": "Call again with task_id to check completion",
                        }
                    res["source"] = "mcp"
                    return res
                except FeishuApiError:
                    raise
                except Exception:
                    pass

            if mode != "append":
                raise RuntimeError(
                    f"Document update mode `{mode}` requires Feishu Hosted Docs MCP "
                    "(OAPI fallback only supports `append`)."
                )
            obj_token, _ = await resolve_wiki_token_if_needed(feishu, tok, token, kind_hint)
            safe_id = validate_feishu_id(obj_token, "doc_id")
            blocks = _markdown_to_simple_blocks(str(inp.get("markdown") or ""))
            if blocks:
                await feishu.api(
                    "POST",
                    f"/open-apis/docx/v1/documents/{urllib.parse.quote(safe_id, safe='')}/blocks/{urllib.parse.quote(safe_id, safe='')}/children",
                    {"children": blocks},
                    token_override=tok,
                )
            return {"updated": True, "documentId": safe_id, "mode": mode, "source": "oapi"}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action(scope_key),
            fn=_run,
        )

    # #14 write — B5: strictly non-destructive modes only!
    @conn.mcp_tool(
        name="feishu_update_doc",
        domain="doc",
        description="Non-destructively update a Feishu Docx (`append`|`insert_before`|`insert_after`|`replace_range`|`replace_all`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "doc_id": {"type": "string"},
                "mode": {
                    "type": "string",
                    "enum": ["append", "insert_before", "insert_after", "replace_range", "replace_all"],
                },
                "markdown": {"type": "string"},
                "selection_with_ellipsis": {"type": "string"},
                "selection_by_title": {"type": "string"},
                "task_id": {"type": "string"},
            },
            "required": ["doc_id", "mode"],
        },
    )
    async def tool_update_doc(inp: Dict[str, Any]) -> Dict[str, Any]:
        mode = str(inp.get("mode") or "").strip().lower()
        if mode in _DESTRUCTIVE_UPDATE_MODES:
            raise ValueError(
                f"Mode `{mode}` is destructive; use `feishu_doc_overwrite_or_delete` instead."
            )
        if mode not in _SAFE_UPDATE_MODES:
            raise ValueError(f"Unsupported mode `{mode}`; expected one of {sorted(_SAFE_UPDATE_MODES)}")
        return await _update_doc_common(inp, mode)

    # #15 destructive — B5: split out overwrite & delete_range
    @conn.mcp_tool(
        name="feishu_doc_overwrite_or_delete",
        domain="doc",
        description="Destructively overwrite an entire Feishu Docx or delete a selected range (`overwrite`|`delete_range`).",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "doc_id": {"type": "string"},
                "mode": {"type": "string", "enum": ["overwrite", "delete_range"]},
                "markdown": {"type": "string"},
                "selection_with_ellipsis": {"type": "string"},
                "selection_by_title": {"type": "string"},
                "task_id": {"type": "string"},
            },
            "required": ["doc_id", "mode"],
        },
    )
    async def tool_doc_overwrite_or_delete(inp: Dict[str, Any]) -> Dict[str, Any]:
        mode = str(inp.get("mode") or "").strip().lower()
        if mode not in _DESTRUCTIVE_UPDATE_MODES:
            raise ValueError("mode must be 'overwrite' or 'delete_range'")
        return await _update_doc_common(inp, mode)

    # #16 read
    @conn.mcp_tool(
        name="feishu_doc_comments_read",
        domain="doc",
        description="List comments or comment replies on a Feishu document (`list`|`list_replies`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "list_replies"], "default": "list"},
                "file_token": {"type": "string"},
                "file_type": {"type": "string", "enum": ["doc", "docx", "sheet", "file", "slides", "wiki"]},
                "comment_id": {"type": "string"},
                "is_whole": {"type": "boolean"},
                "is_solved": {"type": "boolean"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["file_token", "file_type"],
        },
    )
    async def tool_doc_comments_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "list").strip().lower()
        ftok = validate_feishu_id(inp.get("file_token"), "file_token")
        ftype = str(inp.get("file_type") or "docx")

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "list_replies":
                cid = validate_feishu_id(inp.get("comment_id"), "comment_id")
                res = await feishu.api(
                    "GET",
                    f"/open-apis/drive/v1/files/{urllib.parse.quote(ftok, safe='')}/comments/{urllib.parse.quote(cid, safe='')}/replies",
                    query={"file_type": ftype, "page_size": inp.get("page_size") or 20, "page_token": inp.get("page_token")},
                    token_override=tok,
                )
                return res.get("data") or {}
            res = await feishu.api(
                "GET",
                f"/open-apis/drive/v1/files/{urllib.parse.quote(ftok, safe='')}/comments",
                query={
                    "file_type": ftype,
                    "is_whole": inp.get("is_whole"),
                    "is_solved": inp.get("is_solved"),
                    "page_size": inp.get("page_size") or 20,
                    "page_token": inp.get("page_token"),
                },
                token_override=tok,
            )
            return res.get("data") or {}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat_or_tat",
            required_scopes=scopes_for_action("doc.comments.list"),
            fn=_run,
        )

    # #17 write
    @conn.mcp_tool(
        name="feishu_doc_comments_write",
        domain="doc",
        description="Create, reply to, or resolve/reopen comments on a Feishu document (`create`|`reply`|`patch`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "reply", "patch"]},
                "file_token": {"type": "string"},
                "file_type": {"type": "string"},
                "comment_id": {"type": "string"},
                "elements": {"type": "array"},
                "text": {"type": "string"},
                "is_solved_value": {"type": "boolean"},
            },
            "required": ["action", "file_token", "file_type"],
        },
    )
    async def tool_doc_comments_write(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        ftok = validate_feishu_id(inp.get("file_token"), "file_token")
        ftype = str(inp.get("file_type") or "docx")
        enc_tok = urllib.parse.quote(ftok, safe="")
        elements = inp.get("elements")
        if not elements and inp.get("text"):
            elements = [{"type": "text_run", "text_run": {"text": str(inp["text"])}}]

        async def _run(tok: Optional[str]) -> Dict[str, Any]:
            if action == "create":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/drive/v1/files/{enc_tok}/comments",
                    {"reply_list": {"replies": [{"content": {"elements": elements or []}}]}},
                    query={"file_type": ftype},
                    token_override=tok,
                )
                return res.get("data") or {}
            cid = validate_feishu_id(inp.get("comment_id"), "comment_id")
            enc_cid = urllib.parse.quote(cid, safe="")
            if action == "reply":
                res = await feishu.api(
                    "POST",
                    f"/open-apis/drive/v1/files/{enc_tok}/comments/{enc_cid}/replies",
                    {"content": {"elements": elements or []}},
                    query={"file_type": ftype},
                    token_override=tok,
                )
                return res.get("data") or {}
            if action == "patch":
                res = await feishu.api(
                    "PATCH",
                    f"/open-apis/drive/v1/files/{enc_tok}/comments/{enc_cid}",
                    {"is_solved": bool(inp.get("is_solved_value", True))},
                    query={"file_type": ftype},
                    token_override=tok,
                )
                return res.get("data") or {"patched": True}
            raise ValueError(f"Unsupported action `{action}`")

        sc_key = "doc.comments.patch" if action == "patch" else "doc.comments.create"
        return await auth_mgr.invoke_with_auth(
            auth_mode="uat_or_tat",
            required_scopes=scopes_for_action(sc_key),
            fn=_run,
        )

    # #18 read — B2: ZERO arbitrary output_path; sandbox download only!
    @conn.mcp_tool(
        name="feishu_doc_media_download",
        domain="doc",
        description="Download a Feishu document image, file, or whiteboard snapshot into the sandbox download directory.",
        read_only=True,
        destructive=False,
        annotations={"yiSandboxDownload": True},
        input_schema={
            "type": "object",
            "properties": {
                "resource_token": {"type": "string"},
                "type": {"type": "string", "enum": ["image", "file", "whiteboard"], "default": "image"},
                "file_name": {"type": "string"},
            },
            "required": ["resource_token"],
        },
    )
    async def tool_doc_media_download(inp: Dict[str, Any]) -> Dict[str, Any]:
        rtok = validate_feishu_id(inp.get("resource_token"), "resource_token")
        mtype = str(inp.get("type") or "image").lower()

        async def _dl(tok: Optional[str]) -> Dict[str, Any]:
            if mtype == "whiteboard":
                path = f"/open-apis/board/v1/whiteboards/{urllib.parse.quote(rtok, safe='')}/download_as_image"
            else:
                path = f"/open-apis/drive/v1/medias/{urllib.parse.quote(rtok, safe='')}/download"
            raw, mime = await feishu.download_raw_path(path, token_override=tok, max_bytes=30 * 1024 * 1024)
            saved = save_sandbox_download(
                auth_mgr.connector_id(),
                raw,
                suggested_name=inp.get("file_name") or (f"{rtok}.png" if mtype == "whiteboard" else None),
                mime_type=mime,
            )
            saved["resourceToken"] = rtok
            return saved

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("doc.media.download"),
            fn=_dl,
        )

    # #19 write — B3: local file path validated by engine media_guard + Python media.py
    @conn.mcp_tool(
        name="feishu_doc_media_insert",
        domain="doc",
        description="Upload a local image/file and insert it into a Feishu Docx document.",
        read_only=False,
        destructive=False,
        annotations={"yiLocalFileParams": ["file_path"]},
        input_schema={
            "type": "object",
            "properties": {
                "doc_id": {"type": "string"},
                "file_path": {"type": "string"},
                "type": {"type": "string", "enum": ["image", "file"], "default": "image"},
                "align": {"type": "integer", "enum": [1, 2, 3]},
                "caption": {"type": "string"},
            },
            "required": ["doc_id", "file_path"],
        },
    )
    async def tool_doc_media_insert(inp: Dict[str, Any]) -> Dict[str, Any]:
        token, kind_hint = parse_doc_or_url_token(inp.get("doc_id"), "doc_id")
        mtype = str(inp.get("type") or "image").lower()
        raw, name, _kind, mime = await load_outbound_media_bytes(
            conn,
            file_path=str(inp.get("file_path") or ""),
            media_type="image" if mtype == "image" else "file",
        )

        async def _insert(tok: Optional[str]) -> Dict[str, Any]:
            obj_token, _ = await resolve_wiki_token_if_needed(feishu, tok, token, kind_hint)
            safe_id = validate_feishu_id(obj_token, "doc_id")
            enc_id = urllib.parse.quote(safe_id, safe="")
            block_type = 27 if mtype == "image" else 23
            blk = await feishu.api(
                "POST",
                f"/open-apis/docx/v1/documents/{enc_id}/blocks/{enc_id}/children",
                {"children": [{"block_type": block_type, ("image" if mtype == "image" else "file"): {}}]},
                token_override=tok,
            )
            children = (blk.get("data") or {}).get("children") or []
            block_id = str(children[0].get("block_id") or "") if children else ""
            if not block_id:
                raise RuntimeError("Failed to create placeholder media block in Docx")
            parent_type = "docx_image" if mtype == "image" else "docx_file"
            up = await feishu.upload_multipart(
                "/open-apis/drive/v1/medias/upload_all",
                {
                    "file_name": name,
                    "parent_type": parent_type,
                    "parent_node": block_id,
                    "size": str(len(raw)),
                },
                "file",
                name,
                raw,
                content_type=mime,
                token_override=tok,
            )
            file_token = str((up.get("data") or {}).get("file_token") or "")
            patch_body: Dict[str, Any]
            if mtype == "image":
                img_patch: Dict[str, Any] = {"token": file_token}
                if inp.get("align") in (1, 2, 3):
                    img_patch["align"] = int(inp["align"])
                if inp.get("caption"):
                    img_patch["caption"] = {"content": str(inp["caption"])}
                patch_body = {"replace_image": img_patch}
            else:
                patch_body = {"replace_file": {"token": file_token}}
            safe_block_id = validate_feishu_id(block_id, "blockId")
            await feishu.api(
                "PATCH",
                f"/open-apis/docx/v1/documents/{enc_id}/blocks/{urllib.parse.quote(safe_block_id, safe='')}",
                patch_body,
                token_override=tok,
            )
            return {"inserted": True, "documentId": safe_id, "blockId": block_id, "fileToken": file_token}

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("doc.media.insert"),
            fn=_insert,
        )

    return {"tool_read_doc": tool_read_doc, "tool_fetch_doc": tool_fetch_doc}
