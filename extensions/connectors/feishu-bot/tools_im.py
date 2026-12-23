"""Domain 1 MCP tools: IM, Chat, Message Search, Reactions, Pins, Media Upload/Download (11 tools: 6 read, 3 write, 2 destructive)."""

from __future__ import annotations

import json
import urllib.parse
from typing import Any, Dict, List, Optional

from auth import UatAuthManager
from client import FeishuClient, validate_feishu_id
from media import save_sandbox_download, upload_and_send_media
from messaging import parse_feishu_message
from scopes import scopes_for_action
from tools_common import resolve_relative_time_range


def register_im_tools(conn: Any, feishu: FeishuClient, auth_mgr: UatAuthManager) -> Dict[str, Any]:
    """Register all 11 IM/Chat tools (6 read, 3 write, 2 destructive)."""

    # #1 [compat] read
    @conn.mcp_tool(
        name="feishu_list_chats",
        domain="im",
        description="List Feishu group chats the bot has joined.",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "pageSize": {"type": "integer"},
                "pageToken": {"type": "string"},
            },
        },
    )
    async def tool_list_chats(inp: Dict[str, Any]) -> Dict[str, Any]:
        ps = min(50, max(1, int(inp.get("pageSize") or 20)))
        res = await feishu.api(
            "GET",
            "/open-apis/im/v1/chats",
            query={"page_size": ps, "page_token": inp.get("pageToken")},
        )
        data = res.get("data") or {}
        items = [
            {"chatId": c.get("chat_id"), "name": c.get("name"), "description": c.get("description")}
            for c in (data.get("items") or [])
        ]
        return {"chats": items, "hasMore": bool(data.get("has_more")), "pageToken": data.get("page_token")}

    # #2 read
    @conn.mcp_tool(
        name="feishu_chat_read",
        domain="im",
        description="Search chats, get chat details, or list chat members (`search`|`get`|`members`).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["search", "get", "members"]},
                "chat_id": {"type": "string"},
                "query": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["action"],
        },
    )
    async def tool_chat_read(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        ps = min(50, max(1, int(inp.get("page_size") or 20)))
        if action == "search":
            async def _search(tok: Optional[str]) -> Dict[str, Any]:
                res = await feishu.api(
                    "GET",
                    "/open-apis/im/v1/chats/search",
                    query={"query": inp.get("query") or "", "page_size": ps, "page_token": inp.get("page_token")},
                    token_override=tok,
                )
                return res.get("data") or {}

            return await auth_mgr.invoke_with_auth(
                auth_mode="uat_or_tat",
                required_scopes=scopes_for_action("im.chat.search"),
                fn=_search,
            )

        cid = validate_feishu_id(inp.get("chat_id"), "chat_id")
        if action == "get":
            async def _get(tok: Optional[str]) -> Dict[str, Any]:
                res = await feishu.api(
                    "GET",
                    f"/open-apis/im/v1/chats/{urllib.parse.quote(cid, safe='')}",
                    token_override=tok,
                )
                return res.get("data") or {}

            return await auth_mgr.invoke_with_auth(
                auth_mode="uat_or_tat",
                required_scopes=scopes_for_action("im.chat.get"),
                fn=_get,
            )

        if action == "members":
            async def _members(tok: Optional[str]) -> Dict[str, Any]:
                res = await feishu.api(
                    "GET",
                    f"/open-apis/im/v1/chats/{urllib.parse.quote(cid, safe='')}/members",
                    query={"member_id_type": "open_id", "page_size": ps, "page_token": inp.get("page_token")},
                    token_override=tok,
                )
                return res.get("data") or {}

            return await auth_mgr.invoke_with_auth(
                auth_mode="uat_or_tat",
                required_scopes=scopes_for_action("im.chat.members"),
                fn=_members,
            )

        raise ValueError(f"Unsupported action `{action}`; expected search, get, or members")

    # #3 read
    @conn.mcp_tool(
        name="feishu_im_get_messages",
        domain="im",
        description="Read chat, DM (by open_id), topic thread, or single message history.",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "chat_id": {"type": "string"},
                "open_id": {"type": "string", "description": "Resolve P2P DM chat_id via UAT"},
                "thread_id": {"type": "string", "description": "Feishu topic thread_id (omt_...)"},
                "message_id": {"type": "string", "description": "Fetch a single message by om_..."},
                "start_time": {"type": "string"},
                "end_time": {"type": "string"},
                "relative_time": {"type": "string", "enum": ["today", "yesterday", "last_7_days", "last_30_days", "this_week"]},
                "sort_rule": {"type": "string", "enum": ["ByCreateTimeAsc", "ByCreateTimeDesc"]},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
        },
    )
    async def tool_im_get_messages(inp: Dict[str, Any]) -> Dict[str, Any]:
        if inp.get("message_id"):
            mid = validate_feishu_id(inp["message_id"], "message_id")

            async def _get_one(tok: Optional[str]) -> Dict[str, Any]:
                res = await feishu.api(
                    "GET",
                    f"/open-apis/im/v1/messages/{urllib.parse.quote(mid, safe='')}?user_id_type=open_id",
                    token_override=tok,
                )
                return res.get("data") or {}

            return await auth_mgr.invoke_with_auth(
                auth_mode="uat_or_tat",
                required_scopes=scopes_for_action("im.message.list_user"),
                fn=_get_one,
            )

        ps = min(50, max(1, int(inp.get("page_size") or 20)))
        start_time = inp.get("start_time")
        end_time = inp.get("end_time")
        if inp.get("relative_time") and not start_time and not end_time:
            start_time, end_time = resolve_relative_time_range(str(inp["relative_time"]))
        sort_type = str(inp.get("sort_rule") or "ByCreateTimeDesc")

        async def _list(tok: Optional[str]) -> Dict[str, Any]:
            if inp.get("thread_id"):
                container_type = "thread"
                container_id = validate_feishu_id(inp["thread_id"], "thread_id")
            elif inp.get("chat_id"):
                container_type = "chat"
                container_id = validate_feishu_id(inp["chat_id"], "chat_id")
            elif inp.get("open_id"):
                oid = validate_feishu_id(inp["open_id"], "open_id")
                p2p = await feishu.api(
                    "POST",
                    "/open-apis/im/v1/chat_p2p/batch_query",
                    {"chatter_ids": [oid]},
                    query={"user_id_type": "open_id"},
                    token_override=tok,
                )
                chats = (p2p.get("data") or {}).get("p2p_chats") or []
                if not chats or not chats[0].get("chat_id"):
                    return {"messages": [], "note": f"No P2P chat found for {oid}"}
                container_type = "chat"
                container_id = validate_feishu_id(chats[0]["chat_id"], "chat_id")
            else:
                raise ValueError("Provide one of chat_id, open_id, thread_id, or message_id")

            res = await feishu.api(
                "GET",
                "/open-apis/im/v1/messages",
                query={
                    "container_id_type": container_type,
                    "container_id": container_id,
                    "start_time": start_time,
                    "end_time": end_time,
                    "sort_type": sort_type,
                    "page_size": ps,
                    "page_token": inp.get("page_token"),
                },
                token_override=tok,
            )
            data = res.get("data") or {}
            formatted: List[Dict[str, Any]] = []
            for item in data.get("items") or []:
                if not isinstance(item, dict):
                    continue
                mid = str(item.get("message_id") or "")
                mtype = str(item.get("msg_type") or "text")
                raw = str((item.get("body") or {}).get("content") or "")
                txt, atts = parse_feishu_message(mtype, raw, mid)
                formatted.append(
                    {
                        "messageId": mid,
                        "msgType": mtype,
                        "sender": item.get("sender"),
                        "createTime": item.get("create_time"),
                        "text": txt,
                        "attachments": atts,
                    }
                )
            return {
                "messages": formatted,
                "hasMore": bool(data.get("has_more")),
                "pageToken": data.get("page_token"),
            }

        auth_mode = "uat" if inp.get("open_id") else "uat_or_tat"
        return await auth_mgr.invoke_with_auth(
            auth_mode=auth_mode,
            required_scopes=scopes_for_action("im.message.list_user"),
            fn=_list,
        )

    # #4 read
    @conn.mcp_tool(
        name="feishu_im_search_messages",
        domain="im",
        description="Search Feishu messages across chats with keyword and filters (UAT).",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "sender_ids": {"type": "array", "items": {"type": "string"}},
                "chat_id": {"type": "string"},
                "message_type": {"type": "string"},
                "start_time": {"type": "string"},
                "end_time": {"type": "string"},
                "relative_time": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["query"],
        },
    )
    async def tool_im_search_messages(inp: Dict[str, Any]) -> Dict[str, Any]:
        q = str(inp.get("query") or "").strip()
        if not q:
            raise ValueError("query is required")
        ps = min(50, max(1, int(inp.get("page_size") or 20)))
        start_time = inp.get("start_time")
        end_time = inp.get("end_time")
        if inp.get("relative_time") and not start_time and not end_time:
            start_time, end_time = resolve_relative_time_range(str(inp["relative_time"]))

        async def _search(tok: Optional[str]) -> Dict[str, Any]:
            body: Dict[str, Any] = {"query": q}
            if isinstance(inp.get("sender_ids"), list) and inp["sender_ids"]:
                body["from_ids"] = [validate_feishu_id(x, "sender_id") for x in inp["sender_ids"]]
            if inp.get("chat_id"):
                body["chat_ids"] = [validate_feishu_id(inp["chat_id"], "chat_id")]
            if inp.get("message_type"):
                body["message_type"] = str(inp["message_type"])
            if start_time:
                body["start_time"] = str(start_time)
            if end_time:
                body["end_time"] = str(end_time)

            res = await feishu.api(
                "POST",
                "/open-apis/search/v2/message",
                body,
                query={"user_id_type": "open_id", "page_size": ps, "page_token": inp.get("page_token")},
                token_override=tok,
            )
            data = res.get("data") or {}
            msg_ids = [str(x) for x in (data.get("items") or []) if isinstance(x, str)]
            messages: List[Dict[str, Any]] = []
            if msg_ids:
                mget = await feishu.api(
                    "GET",
                    "/open-apis/im/v1/messages/mget",
                    query={"message_ids": msg_ids[:50], "user_id_type": "open_id"},
                    token_override=tok,
                )
                for item in (mget.get("data") or {}).get("items") or []:
                    if not isinstance(item, dict):
                        continue
                    mid = str(item.get("message_id") or "")
                    mtype = str(item.get("msg_type") or "text")
                    raw = str((item.get("body") or {}).get("content") or "")
                    txt, _ = parse_feishu_message(mtype, raw, mid)
                    messages.append(
                        {
                            "messageId": mid,
                            "chatId": item.get("chat_id"),
                            "msgType": mtype,
                            "sender": item.get("sender"),
                            "createTime": item.get("create_time"),
                            "text": txt,
                        }
                    )
            return {
                "messages": messages,
                "hasMore": bool(data.get("has_more")),
                "pageToken": data.get("page_token"),
            }

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("im.message.search"),
            fn=_search,
        )

    # #5 read — B2: ZERO arbitrary output_path; writes strictly into connector sandbox download dir!
    @conn.mcp_tool(
        name="feishu_im_fetch_resource",
        domain="im",
        description="Download an IM message image or file into the managed sandbox download directory.",
        read_only=True,
        destructive=False,
        annotations={"yiSandboxDownload": True},
        input_schema={
            "type": "object",
            "properties": {
                "message_id": {"type": "string"},
                "file_key": {"type": "string"},
                "type": {"type": "string", "enum": ["image", "file"], "default": "file"},
                "auth_mode": {"type": "string", "enum": ["bot", "user"], "default": "bot"},
                "file_name": {"type": "string"},
            },
            "required": ["message_id", "file_key"],
        },
    )
    async def tool_im_fetch_resource(inp: Dict[str, Any]) -> Dict[str, Any]:
        mid = validate_feishu_id(inp.get("message_id"), "message_id")
        fkey = validate_feishu_id(inp.get("file_key"), "file_key")
        rtype = str(inp.get("type") or "file")
        if rtype not in ("image", "file"):
            raise ValueError("type must be 'image' or 'file'")
        mode = "uat" if str(inp.get("auth_mode") or "bot").lower() == "user" else "tat"
        scopes = scopes_for_action("im.resource.fetch_user" if mode == "uat" else "im.resource.fetch_bot")

        async def _dl(tok: Optional[str]) -> Dict[str, Any]:
            raw, mime = await feishu.download_resource(mid, fkey, rtype, max_bytes=30 * 1024 * 1024, token_override=tok)
            saved = save_sandbox_download(
                auth_mgr.connector_id(),
                raw,
                suggested_name=inp.get("file_name"),
                mime_type=mime,
            )
            saved["messageId"] = mid
            saved["fileKey"] = fkey
            return saved

        return await auth_mgr.invoke_with_auth(auth_mode=mode, required_scopes=scopes, fn=_dl)

    # #6 read
    @conn.mcp_tool(
        name="feishu_im_reactions_list",
        domain="im",
        description="List emoji reactions on a Feishu message.",
        read_only=True,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "message_id": {"type": "string"},
                "emoji_type": {"type": "string"},
                "page_size": {"type": "integer"},
                "page_token": {"type": "string"},
            },
            "required": ["message_id"],
        },
    )
    async def tool_im_reactions_list(inp: Dict[str, Any]) -> Dict[str, Any]:
        mid = validate_feishu_id(inp.get("message_id"), "message_id")
        res = await feishu.api(
            "GET",
            f"/open-apis/im/v1/messages/{urllib.parse.quote(mid, safe='')}/reactions",
            query={
                "reaction_type": inp.get("emoji_type"),
                "page_size": min(50, max(1, int(inp.get("page_size") or 20))),
                "page_token": inp.get("page_token"),
            },
        )
        return res.get("data") or {}

    # #7 [compat] write
    @conn.mcp_tool(
        name="feishu_send_message",
        domain="im",
        description="Send or reply with a text, markdown, or interactive card message as the bot.",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "receiveId": {"type": "string", "description": "Target chat_id or open_id (optional when replyToMessageId is set)"},
                "receiveIdType": {"type": "string", "enum": ["chat_id", "open_id"]},
                "text": {"type": "string"},
                "format": {"type": "string", "enum": ["plain", "markdown", "card"]},
                "replyToMessageId": {"type": "string"},
                "replyInThread": {"type": "boolean"},
                "card": {"type": "object"},
            },
        },
    )
    async def tool_send_message(inp: Dict[str, Any]) -> Dict[str, Any]:
        fmt = str(inp.get("format") or "plain").lower()
        text = str(inp.get("text") or "")
        if fmt == "card" and isinstance(inp.get("card"), dict):
            msg_type = "interactive"
            content: Any = inp["card"]
        elif fmt == "markdown":
            msg_type = "interactive"
            content = {
                "config": {"wide_screen_mode": True},
                "elements": [{"tag": "div", "text": {"tag": "lark_md", "content": text}}],
            }
        else:
            msg_type = "text"
            content = {"text": text}

        reply_to = inp.get("replyToMessageId") or inp.get("reply_to_message_id")
        if reply_to:
            mid = await feishu.reply_message(
                validate_feishu_id(reply_to, "replyToMessageId"),
                msg_type,
                content,
                reply_in_thread=bool(inp.get("replyInThread") if "replyInThread" in inp else inp.get("reply_in_thread")),
            )
        else:
            raw_rid = inp.get("receiveId") if "receiveId" in inp else inp.get("receive_id")
            rid = validate_feishu_id(raw_rid, "receiveId")
            raw_rtype = inp.get("receiveIdType") if "receiveIdType" in inp else inp.get("receive_id_type")
            rtype = validate_feishu_id(
                raw_rtype if raw_rtype is not None else ("open_id" if rid.startswith("ou_") else "chat_id"),
                "receiveIdType",
            )
            mid = await feishu.send_message(rtype, rid, msg_type, content)
        return {"sent": True, "messageId": mid}

    # #8 write — B3: local file path validated by engine media_guard + Python media.py
    @conn.mcp_tool(
        name="feishu_send_media",
        domain="im",
        description="Upload and send an image, file, audio, or video message to a Feishu chat/user.",
        read_only=False,
        destructive=False,
        annotations={"yiLocalFileParams": ["file_path"]},
        input_schema={
            "type": "object",
            "properties": {
                "receive_id": {"type": "string"},
                "receive_id_type": {"type": "string", "enum": ["chat_id", "open_id"]},
                "file_path": {"type": "string"},
                "url": {"type": "string"},
                "file_name": {"type": "string"},
                "media_type": {"type": "string", "enum": ["auto", "image", "file", "audio", "video"]},
                "reply_to_message_id": {"type": "string"},
                "reply_in_thread": {"type": "boolean"},
            },
        },
    )
    async def tool_send_media(inp: Dict[str, Any]) -> Dict[str, Any]:
        return await upload_and_send_media(
            feishu,
            conn,
            receive_id=inp.get("receive_id"),
            receive_id_type=inp.get("receive_id_type"),
            reply_to_message_id=inp.get("reply_to_message_id"),
            reply_in_thread=bool(inp.get("reply_in_thread")),
            file_path=inp.get("file_path"),
            url=inp.get("url"),
            file_name=inp.get("file_name"),
            media_type=inp.get("media_type"),
        )

    # #9 write
    @conn.mcp_tool(
        name="feishu_im_message_edit",
        domain="im",
        description="Update a message, toggle emoji reactions, or pin/unpin a message (`update`|`react`|`unreact`|`pin`|`unpin`).",
        read_only=False,
        destructive=False,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["update", "react", "unreact", "pin", "unpin"]},
                "message_id": {"type": "string"},
                "content": {"type": ["string", "object"]},
                "msg_type": {"type": "string", "default": "text"},
                "emoji_type": {"type": "string"},
                "reaction_id": {"type": "string"},
            },
            "required": ["action", "message_id"],
        },
    )
    async def tool_im_message_edit(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        mid = validate_feishu_id(inp.get("message_id"), "message_id")
        enc_mid = urllib.parse.quote(mid, safe="")

        if action == "update":
            raw_content = inp.get("content")
            mtype = str(inp.get("msg_type") or "text")
            if isinstance(raw_content, str):
                if mtype == "text":
                    is_json_obj = False
                    if raw_content.lstrip().startswith("{"):
                        try:
                            is_json_obj = isinstance(json.loads(raw_content), dict)
                        except Exception:
                            is_json_obj = False
                    content_str = raw_content if is_json_obj else json.dumps({"text": raw_content}, ensure_ascii=False)
                else:
                    content_str = raw_content
            else:
                content_str = json.dumps(raw_content or {}, ensure_ascii=False)
            if mtype == "interactive":
                await feishu.api("PATCH", f"/open-apis/im/v1/messages/{enc_mid}", {"content": content_str})
            else:
                await feishu.api(
                    "PUT",
                    f"/open-apis/im/v1/messages/{enc_mid}",
                    {"msg_type": mtype, "content": content_str},
                )
            return {"updated": True, "messageId": mid}

        if action == "react":
            emoji = str(inp.get("emoji_type") or "").strip()
            if not emoji:
                raise ValueError("emoji_type is required for react")
            res = await feishu.api(
                "POST",
                f"/open-apis/im/v1/messages/{enc_mid}/reactions",
                {"reaction_type": {"emoji_type": emoji}},
            )
            return {"reacted": True, "reactionId": (res.get("data") or {}).get("reaction_id")}

        if action == "unreact":
            rid = validate_feishu_id(inp.get("reaction_id"), "reaction_id")
            await feishu.api(
                "DELETE",
                f"/open-apis/im/v1/messages/{enc_mid}/reactions/{urllib.parse.quote(rid, safe='')}",
            )
            return {"removed": True, "reactionId": rid}

        if action == "pin":
            res = await feishu.api("POST", "/open-apis/im/v1/pins", {"message_id": mid})
            return {"pinned": True, "pin": (res.get("data") or {}).get("pin")}

        if action == "unpin":
            await feishu.api("DELETE", f"/open-apis/im/v1/pins/{enc_mid}")
            return {"unpinned": True, "messageId": mid}

        raise ValueError(f"Unsupported action `{action}`")

    # #10 destructive — B5: elevated to destructive (`im:message.send_as_user`)
    @conn.mcp_tool(
        name="feishu_im_user_message",
        domain="im",
        description="Send or reply to a message AS THE USER (high-sensitivity UAT `im:message.send_as_user`).",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["send", "reply"]},
                "receive_id": {"type": "string"},
                "receive_id_type": {"type": "string", "enum": ["chat_id", "open_id"]},
                "message_id": {"type": "string"},
                "msg_type": {"type": "string", "default": "text"},
                "content": {"type": ["string", "object"]},
                "reply_in_thread": {"type": "boolean"},
            },
            "required": ["action", "content"],
        },
    )
    async def tool_im_user_message(inp: Dict[str, Any]) -> Dict[str, Any]:
        action = str(inp.get("action") or "").strip().lower()
        mtype = str(inp.get("msg_type") or "text")
        raw_content = inp.get("content")
        if isinstance(raw_content, str):
            content_str = raw_content if raw_content.lstrip().startswith("{") else json.dumps({"text": raw_content}, ensure_ascii=False)
        else:
            content_str = json.dumps(raw_content or {}, ensure_ascii=False)

        async def _send_as_user(tok: Optional[str]) -> Dict[str, Any]:
            if action == "reply":
                mid = validate_feishu_id(inp.get("message_id"), "message_id")
                payload: Dict[str, Any] = {"msg_type": mtype, "content": content_str}
                if inp.get("reply_in_thread"):
                    payload["reply_in_thread"] = True
                res = await feishu.api(
                    "POST",
                    f"/open-apis/im/v1/messages/{urllib.parse.quote(mid, safe='')}/reply",
                    payload,
                    token_override=tok,
                )
                return {"sent": True, "messageId": (res.get("data") or {}).get("message_id")}
            if action == "send":
                rid = validate_feishu_id(inp.get("receive_id"), "receive_id")
                rtype = str(inp.get("receive_id_type") or ("open_id" if rid.startswith("ou_") else "chat_id"))
                res = await feishu.api(
                    "POST",
                    "/open-apis/im/v1/messages",
                    {"receive_id": rid, "msg_type": mtype, "content": content_str},
                    query={"receive_id_type": rtype},
                    token_override=tok,
                )
                return {"sent": True, "messageId": (res.get("data") or {}).get("message_id")}
            raise ValueError(f"Unsupported action `{action}`; expected send or reply")

        return await auth_mgr.invoke_with_auth(
            auth_mode="uat",
            required_scopes=scopes_for_action("im.message.send_user"),
            fn=_send_as_user,
        )

    # #11 destructive
    @conn.mcp_tool(
        name="feishu_im_recall_message",
        domain="im",
        description="Recall (delete) a message previously sent by the bot.",
        read_only=False,
        destructive=True,
        input_schema={
            "type": "object",
            "properties": {"message_id": {"type": "string"}},
            "required": ["message_id"],
        },
    )
    async def tool_im_recall_message(inp: Dict[str, Any]) -> Dict[str, Any]:
        mid = validate_feishu_id(inp.get("message_id"), "message_id")
        await feishu.api("DELETE", f"/open-apis/im/v1/messages/{urllib.parse.quote(mid, safe='')}")
        return {"recalled": True, "messageId": mid}

    return {"tool_list_chats": tool_list_chats, "tool_send_message": tool_send_message}
