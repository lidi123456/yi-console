#!/usr/bin/env python3
"""Official Feishu / Lark Open Platform Bot Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`):
- 18-module architecture with persistent pbbp2 WebSocket long-connection (12h/5000 dedup, 30min expiry)
- CardKit v1 streaming cards (with 3-table fallback & IM Patch degradation) + race-safe Typing reactions
- 22 inbound message converters (merge_forward tree, post v1/v2, interactive cards, quoted replies)
- 10 WebSocket event handlers with self-echo & Typing storm suppression
- RFC 8628 UAT Device Flow (Feishu cards + desktop `--auth` / `--revoke-uat`, Win64 DPAPI / macOS security -i / Linux 0600)
- 57 risk-classified standard MCP tools + 1 compat alias (`feishu_read_doc`) = 58 entries across all 11 domains
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Awaitable, Dict, List, Optional, Set

CONNECTOR_DIR = Path(__file__).resolve().parent
if str(CONNECTOR_DIR) not in sys.path:
    sys.path.insert(0, str(CONNECTOR_DIR))

SDK_DIR = CONNECTOR_DIR.parents[1] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError, YcpConnector  # noqa: E402

from auth import UatAuthManager, run_cli_auth_flow, run_cli_revoke_uat  # noqa: E402
from client import (  # noqa: E402
    AUTH_EXPIRED_CODES,
    DEFAULT_MAX_MEDIA_BYTES,
    FEISHU_ID_RE,
    MAX_ALLOWED_MEDIA_BYTES,
    MAX_INLINE_MEDIA_BYTES,
    FeishuApiError,
    FeishuClient as _BaseFeishuClient,
    FeishuHttpError,
    NoRedirectHandler,
    _NO_REDIRECT_OPENER,
    redact_url_query,
    redact_urls_in_text,
    validate_feishu_domain,
    validate_feishu_id,
)
from frame import Frame  # noqa: E402
from media import upload_and_send_media  # noqa: E402
from messaging import (  # noqa: E402
    FeishuEventProcessor,
    build_confirm_card,
    build_resolved_card,
    parse_feishu_message,
)
from streaming import (  # noqa: E402
    RATE_LIMIT_CODE,
    UNAVAILABLE_MSG_CODES,
    StreamingManager,
    TypingReactionManager,
)
from tools_bitable import register_bitable_tools  # noqa: E402
from tools_calendar import register_calendar_tools  # noqa: E402
from tools_common import register_common_tools  # noqa: E402
from tools_docs import register_docs_tools  # noqa: E402
from tools_drive_wiki import register_drive_wiki_tools  # noqa: E402
from tools_im import register_im_tools  # noqa: E402
from tools_sheets import register_sheets_tools  # noqa: E402
from tools_task import register_task_tools  # noqa: E402
from ws_client import (  # noqa: E402
    WS_MAX_FRAME_BYTES,
    BinaryWsClient,
    EventDeduplicator,
    FrameAssembler,
    is_message_expired,
)

PROMPT_HINT = """Feishu / Lark Open Platform Bot connector.
- Inbound `dm` / `group` messages have `isThreadScoped: false` unless inside a Feishu topic thread (`omt_...`); quoted replies pass `replyToId`.
- Supports CardKit streaming replies (Owner DM auto turns), Typing reactions, interactive confirmation cards, and form cards (`feishu_ask_user_question`).
- Exposes standard MCP server `feishu` with 58 tools across IM, Docs, Search, Wiki, Drive/Perm, Bitable, Sheets, Calendar, Tasks v2, Contacts, and OAuth (discover progressively via `yi_mcp` `mcp_guide("feishu", query="...")`).
"""

conn = YcpConnector(
    name="feishu-bot",
    version="2.0.0",
    capabilities=[
        "inbox",
        "outbox",
        "outbox.interactive",
        "outbox.update",
        "outbox.stream",
        "outbox.react",
        "interactions",
        "mcp",
        "resources.context",
        "resources.media",
    ],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="feishu",
    mcp_description="Feishu/Lark Open Platform MCP server (IM, Docs, Wiki, Drive, Bitable, Sheets, Calendar, Tasks, Contacts, OAuth)",
)

# Optional external standard MCP servers configured by user
for _extra in conn.config.get("extraMcpServers") or []:
    if isinstance(_extra, dict) and _extra.get("name"):
        conn.expose_mcp_server(_extra)

class FeishuClient(_BaseFeishuClient):
    """Module-bound FeishuClient whose default config/KV callbacks stay isolated to this module's `conn`."""

    def __init__(self, config_getter: Any = None, kv_getter: Any = None, kv_setter: Any = None) -> None:
        if config_getter is None:
            config_getter = lambda: conn.config if isinstance(conn.config, dict) else {}
        if kv_getter is None:
            kv_getter = conn.kv_get
        if kv_setter is None:
            kv_setter = conn.kv_set
        super().__init__(config_getter=config_getter, kv_getter=kv_getter, kv_setter=kv_setter)


feishu = FeishuClient()
auth_mgr = UatAuthManager(feishu, conn)
stream_mgr = StreamingManager(feishu)
react_mgr = TypingReactionManager(feishu)
event_dedup = EventDeduplicator()

ASYNC_EVENT_ACK_BUDGET_SEC = 2.0
_PERMANENT_OUTBOX_API_CODES = frozenset({230001, 230002, 230006, 230013, 99991672, 99991679})
_event_tasks: Set[asyncio.Task[Any]] = set()
_ws_loop_task: Optional[asyncio.Task[None]] = None
_active_feishu_ws: Optional[BinaryWsClient] = None


def cfg_str(key: str, env_key: str, default: str = "") -> str:
    return feishu.cfg_str(key, env_key, default)


def _spawn_supervised(coro: Awaitable[Any], label: str) -> asyncio.Task[Any]:
    task: asyncio.Task[Any] = asyncio.create_task(coro)  # type: ignore[arg-type]
    _event_tasks.add(task)

    def _done(t: asyncio.Task[Any]) -> None:
        _event_tasks.discard(t)
        if t.cancelled():
            return
        exc = t.exception()
        if exc is not None:
            sys.stderr.write(f"[feishu-bot] {label} error: {redact_urls_in_text(str(exc))}\n")
            sys.stderr.flush()

    task.add_done_callback(_done)
    return task


event_processor = FeishuEventProcessor(feishu, conn, auth_mgr, stream_mgr, _spawn_supervised)


# ---------- Register All 57 Standard MCP Tools + 1 Compat Alias = 58 Entries ----------

_im_refs = register_im_tools(conn, feishu, auth_mgr)
_doc_refs = register_docs_tools(conn, feishu, auth_mgr)
register_drive_wiki_tools(conn, feishu, auth_mgr)
register_bitable_tools(conn, feishu, auth_mgr)
register_sheets_tools(conn, feishu, auth_mgr)
register_calendar_tools(conn, feishu, auth_mgr)
register_task_tools(conn, feishu, auth_mgr)
_common_refs = register_common_tools(conn, feishu, auth_mgr)

# Re-export legacy tool callables for `extensions/tests/test_connectors.py`
tool_list_chats = _im_refs["tool_list_chats"]
tool_send_message = _im_refs["tool_send_message"]
tool_read_doc = _doc_refs["tool_read_doc"]
tool_get_user = _common_refs["tool_get_user"]


# ---------- YCP Outbox, Stream, React, AuthUpdated, Context & Media Handlers ----------


@conn.on_stream
async def handle_stream(params: Dict[str, Any]) -> None:
    await stream_mgr.handle_stream_notification(params)


@conn.on_react
async def handle_react(params: Dict[str, Any]) -> None:
    await react_mgr.handle_react_notification(params)


@conn.on_auth_updated
async def handle_auth_updated(params: Dict[str, Any]) -> None:
    await auth_mgr.handle_auth_updated_notification(params)


def _map_outbox_error(exc: Exception) -> OutboxError:
    if isinstance(exc, OutboxError):
        return exc
    safe_msg = redact_urls_in_text(str(exc))
    if isinstance(exc, FeishuApiError):
        if exc.code in UNAVAILABLE_MSG_CODES:
            return OutboxError(safe_msg, disposition="gone")
        if exc.code == RATE_LIMIT_CODE or exc.http_status == 429:
            return OutboxError(safe_msg, disposition="retryable", retry_after_sec=exc.retry_after_sec or 5)
        if exc.code in AUTH_EXPIRED_CODES:
            return OutboxError(safe_msg, disposition="retryable")
        if exc.code in _PERMANENT_OUTBOX_API_CODES or (
            exc.http_status is not None and 400 <= exc.http_status < 500 and exc.http_status not in (408, 429)
        ):
            return OutboxError(safe_msg, disposition="permanent")
        return OutboxError(safe_msg, disposition="retryable", retry_after_sec=exc.retry_after_sec)
    if isinstance(exc, FeishuHttpError):
        if exc.api_code in UNAVAILABLE_MSG_CODES:
            return OutboxError(safe_msg, disposition="gone")
        if exc.status_code == 429 or exc.api_code == RATE_LIMIT_CODE:
            return OutboxError(safe_msg, disposition="retryable", retry_after_sec=exc.retry_after_sec or 5)
        if 400 <= exc.status_code < 500 and exc.status_code not in (408, 429):
            return OutboxError(safe_msg, disposition="permanent")
        return OutboxError(safe_msg, disposition="retryable", retry_after_sec=exc.retry_after_sec)
    if isinstance(exc, (ValueError, PermissionError)):
        return OutboxError(safe_msg, disposition="permanent")
    return OutboxError(safe_msg, disposition="retryable")


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> Optional[str]:
    try:
        return await _handle_outbox_impl(env)
    except OutboxError:
        raise
    except Exception as exc:
        raise _map_outbox_error(exc) from exc


async def _handle_outbox_impl(env: Dict[str, Any]) -> Optional[str]:
    action = str(env.get("action") or "send")
    target = env.get("target") or {}
    payload = env.get("payload") or {}
    bot_ref = env.get("bot") or {}
    bmeta = env.get("bindingMeta") or {}

    if action == "update":
        ext_mid = str(target.get("externalMessageId") or "")
        if not ext_mid:
            return None
        meta = payload.get("meta") or {}
        card = build_resolved_card(str(payload.get("text") or "Completed"), str(meta.get("state") or "resolved"))
        await feishu.update_card(ext_mid, card)
        return ext_mid

    if action == "confirm" and payload.get("interaction"):
        card = build_confirm_card(
            str(bot_ref.get("name") or "Yi Bot"),
            str(bot_ref.get("id") or ""),
            payload["interaction"],
        )
        owner_open = str(bmeta.get("ownerOpenId") or cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID"))
        if not owner_open:
            oids = bmeta.get("_ownerIds")
            if isinstance(oids, list) and oids and isinstance(oids[0], str):
                owner_open = oids[0].strip()
        chat_id = str(
            target.get("channelId")
            or bmeta.get("chatId")
            or cfg_str("defaultChatId", "FEISHU_DEFAULT_CHAT_ID")
        )
        if owner_open:
            return await feishu.send_message("open_id", owner_open, "interactive", card)
        if chat_id:
            return await feishu.send_message("chat_id", chat_id, "interactive", card)
        raise OutboxError(
            "Configure `ownerOpenId` or `defaultChatId` to deliver Feishu confirmation cards",
            disposition="permanent",
        )

    # 1. If this reply matches an active CardKit streaming card, finalize that exact card in-place!
    finalized_mid = await stream_mgr.finalize_outbox_reply(env)
    text = str(payload.get("text") or "")
    attachments = payload.get("attachments") if isinstance(payload.get("attachments"), list) else []

    reply_to = str(target.get("replyToId") or "").strip()
    thread_id = str(target.get("threadId") or "").strip()
    chat_id = str(
        target.get("channelId")
        or (thread_id if not thread_id.startswith("omt_") else "")
        or bmeta.get("chatId")
        or cfg_str("defaultChatId", "FEISHU_DEFAULT_CHAT_ID")
    ).strip()
    owner_open = str(bmeta.get("ownerOpenId") or cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID"))

    effective_reply_to = ""
    if (action == "reply" and reply_to) or reply_to.startswith("om_"):
        effective_reply_to = reply_to
    elif thread_id.startswith("om_"):
        effective_reply_to = thread_id
    elif chat_id.startswith("om_"):
        effective_reply_to = chat_id

    sent_mid: Optional[str] = finalized_mid
    if sent_mid is None and (text or not attachments):
        msg_type = "text"
        content: Any = {"text": text}
        if payload.get("format") == "markdown":
            msg_type = "interactive"
            content = {
                "config": {"wide_screen_mode": True},
                "elements": [{"tag": "div", "text": {"tag": "lark_md", "content": text}}],
            }

        if effective_reply_to:
            sent_mid = await feishu.reply_message(effective_reply_to, msg_type, content)
        elif chat_id.startswith("ou_"):
            sent_mid = await feishu.send_message("open_id", chat_id, msg_type, content)
        elif chat_id:
            sent_mid = await feishu.send_message("chat_id", chat_id, msg_type, content)
        elif owner_open:
            sent_mid = await feishu.send_message("open_id", owner_open, msg_type, content)
        else:
            raise OutboxError(
                "No target chatId or ownerOpenId available for Feishu outbound message",
                disposition="permanent",
            )

    # 2. Send any validated outbound attachments (verified by Rust media_guard + Python media.py)
    att_reply_to = effective_reply_to if effective_reply_to.startswith("om_") else None
    att_dest = chat_id or owner_open
    for att in attachments:
        if not isinstance(att, dict):
            continue
        local_url = str(att.get("url") or att.get("path") or "").strip()
        if not local_url:
            continue
        att_kind = str(att.get("kind") or "auto")
        att_name = str(att.get("name") or "").strip() or None
        is_remote = local_url.startswith(("http://", "https://"))
        att_res = await upload_and_send_media(
            feishu,
            conn,
            receive_id=None if att_reply_to else att_dest,
            receive_id_type="open_id" if (not att_reply_to and att_dest.startswith("ou_")) else "chat_id",
            reply_to_message_id=att_reply_to,
            file_path=None if is_remote else local_url,
            url=local_url if is_remote else None,
            file_name=att_name,
            media_type=att_kind,
        )
        if sent_mid is None:
            sent_mid = att_res.get("messageId")

    return sent_mid


@conn.on_context
async def handle_context(params: Dict[str, Any]) -> Dict[str, Any]:
    thread_id = str(params.get("threadId") or "").strip()
    channel_id = str(params.get("channelId") or "").strip()
    if thread_id.startswith("omt_"):
        container_id = thread_id
        container_id_type = "thread"
    else:
        container_id = channel_id or thread_id
        if container_id.startswith("omt_"):
            container_id_type = "thread"
        elif container_id.startswith("om_"):
            raise ValueError(
                f"Invalid Feishu context target {container_id!r}: message IDs (om_...) cannot be read as a container; provide a chatId (oc_...) or topic threadId (omt_...)"
            )
        else:
            container_id_type = "chat"
    limit = min(50, max(1, int(params.get("limit") or 20)))
    cursor = params.get("cursor")
    if not container_id:
        return {"messages": []}
    safe_container_id = validate_feishu_id(container_id, "threadId" if container_id_type == "thread" else "chatId")
    qs = (
        f"container_id_type={container_id_type}"
        f"&container_id={urllib.parse.quote(safe_container_id, safe='')}"
        f"&page_size={limit}&sort_type=ByCreateTimeDesc"
    )
    if cursor:
        qs += f"&page_token={urllib.parse.quote(str(cursor), safe='')}"
    res = await feishu.api("GET", f"/open-apis/im/v1/messages?{qs}")
    raw_data = res.get("data") if isinstance(res, dict) else None
    data = raw_data if isinstance(raw_data, dict) else {}
    raw_items = data.get("items")
    items = raw_items if isinstance(raw_items, list) else []
    out = []
    for item in reversed(items):
        if not isinstance(item, dict):
            continue
        mid = str(item.get("message_id") or "")
        mtype = str(item.get("msg_type") or "text")
        raw_body = item.get("body")
        body_obj = raw_body if isinstance(raw_body, dict) else {}
        raw = str(body_obj.get("content") or "")
        text, _ = parse_feishu_message(mtype, raw, mid)
        raw_sender = item.get("sender")
        sender = raw_sender if isinstance(raw_sender, dict) else {}
        sid = str(sender.get("id") or "")
        try:
            occurred_at = int(item.get("create_time") or 0)
        except (TypeError, ValueError):
            occurred_at = 0
        out.append(
            {
                "id": mid,
                "sender": {"id": sid, "role": "bot" if sender.get("sender_type") == "app" else "user"},
                "text": text,
                "occurredAt": occurred_at,
            }
        )
    return {"messages": out, "nextCursor": data.get("page_token")}


@conn.on_media
async def handle_media(params: Dict[str, Any]) -> Dict[str, Any]:
    ref = str(params.get("fetchRef") or "")
    parts = ref.split("|")
    if len(parts) != 3:
        raise ValueError("Invalid Feishu fetchRef format (expected messageId|fileKey|type)")
    raw_max = params.get("maxBytes")
    if raw_max is None:
        max_bytes = MAX_INLINE_MEDIA_BYTES
    else:
        max_bytes = int(raw_max)
        if max_bytes < 1:
            raise ValueError("maxBytes must be a positive integer")
        max_bytes = min(max_bytes, MAX_INLINE_MEDIA_BYTES)
    raw, mime = await feishu.download_resource(parts[0], parts[1], parts[2], max_bytes=max_bytes)
    if len(raw) > MAX_INLINE_MEDIA_BYTES:
        raise ValueError(
            f"Media payload ({len(raw)} bytes) exceeds inline Base64 limit ({MAX_INLINE_MEDIA_BYTES} bytes)"
        )
    return {"mimeType": mime, "dataBase64": base64.b64encode(raw).decode("ascii"), "sizeBytes": len(raw)}


# ---------- Feishu Event Dispatch & Persistent WebSocket Loop ----------


async def handle_feishu_event(payload_json: Dict[str, Any]) -> Dict[str, Any]:
    return await event_processor.handle_event(payload_json)


async def _send_ack(ws: BinaryWsClient, frame: Frame, code: int, resp_data: Dict[str, Any]) -> None:
    ack_payload = json.dumps(
        {"code": code, "data": base64.b64encode(json.dumps(resp_data).encode("utf-8")).decode("ascii")}
    ).encode("utf-8")
    ack = Frame(
        seq_id=frame.seq_id,
        log_id=frame.log_id,
        service=frame.service,
        method=1,
        headers=frame.headers,
        payload=ack_payload,
        log_id_new=frame.log_id_new,
    )
    try:
        await ws.send_binary(ack.encode())
    except Exception as exc:
        sys.stderr.write(f"[feishu-bot] failed to send ACK frame: {exc}\n")
        sys.stderr.flush()


async def _dispatch_data_frame(ws: BinaryWsClient, frame: Frame, raw_payload: bytes, *, live_ws: bool = False) -> None:
    try:
        payload_obj = json.loads(raw_payload.decode("utf-8"))
        if not isinstance(payload_obj, dict):
            raise ValueError("Feishu event payload must be a JSON object")
    except Exception as exc:
        sys.stderr.write(f"[feishu-bot] invalid event payload: {exc}\n")
        sys.stderr.flush()
        await _send_ack(ws, frame, 500, {})
        return

    hmap = frame.header_map()
    raw_header = payload_obj.get("header")
    header = raw_header if isinstance(raw_header, dict) else {}
    ev_type = str(header.get("event_type") or "")
    is_sync_card = ev_type == "card.action.trigger" or hmap.get("type") == "card"

    if live_ws and not is_sync_card:
        # 12h / 5000-entry deduplication & 30-min replay expiration on live WS frames
        dedup_key = str(header.get("event_id") or "")
        if not dedup_key and ev_type == "im.message.receive_v1":
            dedup_key = str(((payload_obj.get("event") or {}).get("message") or {}).get("message_id") or "")
        if dedup_key and event_dedup.is_duplicate(dedup_key):
            await _send_ack(ws, frame, 200, {})
            return
        if ev_type == "im.message.receive_v1":
            ctime = ((payload_obj.get("event") or {}).get("message") or {}).get("create_time")
            if is_message_expired(ctime):
                await _send_ack(ws, frame, 200, {})
                return

    if is_sync_card:
        try:
            resp_data = await handle_feishu_event(payload_obj)
            await _send_ack(ws, frame, 200, resp_data)
        except Exception as exc:
            sys.stderr.write(f"[feishu-bot] card action handler error: {exc}\n")
            sys.stderr.flush()
            await _send_ack(ws, frame, 500, {})
        return

    work = _spawn_supervised(handle_feishu_event(payload_obj), f"event({ev_type or 'unknown'})")
    try:
        await asyncio.wait_for(asyncio.shield(work), timeout=ASYNC_EVENT_ACK_BUDGET_SEC)
    except asyncio.TimeoutError:
        await _send_ack(ws, frame, 200, {})
        return
    except Exception as exc:
        sys.stderr.write(f"[feishu-bot] event handler error: {exc}\n")
        sys.stderr.flush()
        await _send_ack(ws, frame, 500, {})
        return
    await _send_ack(ws, frame, 200, {})


async def feishu_ws_loop() -> None:
    global _active_feishu_ws
    if not feishu.app_id or not feishu.app_secret:
        await conn.report_status(
            "degraded",
            "Configure appId & appSecret to start Feishu long-connection",
            metrics=auth_mgr.status_metrics(),
        )
        return
    try:
        _ = feishu.domain
    except ValueError as exc:
        await conn.report_status("error", str(exc), metrics=auth_mgr.status_metrics())
        return

    backoff = 2.0
    while not conn._stop.is_set():
        ws: Optional[BinaryWsClient] = None
        assembler = FrameAssembler(ttl_sec=30.0)
        try:
            if not feishu.bot_open_id:
                await feishu.load_bot_info()
            if conn._stop.is_set():
                break
            ep = await feishu.fetch_ws_endpoint()
            if conn._stop.is_set():
                break
            ws_url = str(ep.get("URL") or "")
            parsed = urllib.parse.urlparse(ws_url)
            client_cfg = ep.get("ClientConfig") or {}
            ping_sec = max(30, int(client_cfg.get("PingInterval") or 90))
            recv_timeout = max(ping_sec * 2 + 30, 120)
            qs = urllib.parse.parse_qs(parsed.query)
            service_id = int((qs.get("service_id") or ["0"])[0])
            ws = await BinaryWsClient.connect(ws_url, max_size=WS_MAX_FRAME_BYTES)
            if conn._stop.is_set():
                break
            _active_feishu_ws = ws
            backoff = 2.0
            await conn.report_status(
                "ok",
                f"Feishu WS connected (bot={feishu.bot_open_id or 'ready'})",
                metrics=auth_mgr.status_metrics(),
            )

            async def pinger() -> None:
                assert ws is not None
                while not conn._stop.is_set():
                    try:
                        await asyncio.wait_for(conn._stop.wait(), timeout=ping_sec)
                        return
                    except asyncio.TimeoutError:
                        pass
                    f = Frame(service=service_id, method=0, headers=[("type", "ping")])
                    await ws.send_binary(f.encode())

            ping_task = asyncio.create_task(pinger())
            stop_task = asyncio.create_task(conn._stop.wait())
            recv_task: Optional[asyncio.Task[Any]] = None
            try:
                while not conn._stop.is_set():
                    recv_task = asyncio.create_task(asyncio.wait_for(ws.recv_message(), timeout=recv_timeout))
                    done, _ = await asyncio.wait(
                        {recv_task, ping_task, stop_task},
                        return_when=asyncio.FIRST_COMPLETED,
                    )
                    if stop_task in done and conn._stop.is_set():
                        break
                    if ping_task in done:
                        if conn._stop.is_set():
                            break
                        exc = ping_task.exception() if not ping_task.cancelled() else None
                        raise exc or ConnectionError("Feishu WS ping task stopped unexpectedly")
                    pkt = recv_task.result()
                    recv_task = None
                    if pkt is None:
                        break
                    _op, raw = pkt
                    frame = Frame.decode(raw)
                    if frame.method == 0:
                        continue
                    if frame.method == 1:
                        try:
                            combined = assembler.combine(frame)
                        except Exception as exc:
                            sys.stderr.write(f"[feishu-bot] frame reassembly error: {exc}\n")
                            sys.stderr.flush()
                            await _send_ack(ws, frame, 500, {})
                            continue
                        if combined is None:
                            continue
                        _spawn_supervised(
                            _dispatch_data_frame(ws, frame, combined, live_ws=True),
                            "dispatch_data_frame",
                        )
            finally:
                if recv_task is not None:
                    if not recv_task.done():
                        recv_task.cancel()
                    with contextlib.suppress(asyncio.CancelledError, Exception):
                        await recv_task
                    recv_task = None
                stop_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await stop_task
                ping_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await ping_task
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            if conn._stop.is_set():
                break
            safe_err = redact_urls_in_text(str(exc))
            sys.stderr.write(f"[feishu-bot] long-connection error: {safe_err}\n")
            sys.stderr.flush()
            try:
                await conn.report_status(
                    "degraded",
                    f"Reconnecting Feishu WS: {safe_err[:120]}",
                    metrics=auth_mgr.status_metrics(),
                )
            except Exception:
                pass
        finally:
            if ws is not None:
                if _active_feishu_ws is ws:
                    _active_feishu_ws = None
                with contextlib.suppress(Exception):
                    await asyncio.wait_for(ws.close(), timeout=1.0)
        if conn._stop.is_set():
            break
        try:
            await asyncio.wait_for(conn._stop.wait(), timeout=backoff)
            break
        except asyncio.TimeoutError:
            pass
        backoff = min(backoff * 2.0, 30.0)


@conn.on_ready
async def on_ready() -> None:
    global _ws_loop_task
    await auth_mgr.push_status_metrics("ok", "Feishu connector starting")
    if _ws_loop_task is not None and not _ws_loop_task.done():
        return
    _ws_loop_task = conn._spawn_task(feishu_ws_loop())


@conn.on_shutdown
async def on_shutdown() -> None:
    global _ws_loop_task, _active_feishu_ws
    ws = _active_feishu_ws
    _active_feishu_ws = None
    if ws is not None:
        with contextlib.suppress(Exception):
            await asyncio.wait_for(ws.close(), timeout=1.0)
    ws_task = _ws_loop_task
    _ws_loop_task = None
    if ws_task is not None and not ws_task.done():
        ws_task.cancel()
        with contextlib.suppress(asyncio.CancelledError, Exception):
            await ws_task
    pending_events = list(_event_tasks)
    for t in pending_events:
        if not t.done():
            t.cancel()
    if pending_events:
        await asyncio.gather(*pending_events, return_exceptions=True)
    _event_tasks.clear()
    await stream_mgr.shutdown()
    await auth_mgr.shutdown()


def _check_config() -> int:
    cfg = conn.config if isinstance(conn.config, dict) else {}
    app_id = str(cfg.get("appId") or os.environ.get("FEISHU_APP_ID") or "").strip()
    app_secret = str(cfg.get("appSecret") or os.environ.get("FEISHU_APP_SECRET") or "").strip()
    raw_domain = str(cfg.get("domain") or os.environ.get("FEISHU_DOMAIN") or "https://open.feishu.cn")
    if not app_id or not app_secret:
        print(json.dumps({"ok": False, "error": "App ID and App Secret are required"}))
        return 1
    try:
        domain = validate_feishu_domain(raw_domain)
    except ValueError as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        return 1
    try:
        req = urllib.request.Request(
            f"{domain}/open-apis/auth/v3/tenant_access_token/internal",
            data=json.dumps({"app_id": app_id, "app_secret": app_secret}).encode("utf-8"),
            headers={"Content-Type": "application/json; charset=utf-8"},
            method="POST",
        )
        with _NO_REDIRECT_OPENER.open(req, timeout=8) as resp:
            body = json.loads(resp.read(1024 * 1024).decode("utf-8"))
        if isinstance(body, dict) and body.get("code") == 0 and body.get("tenant_access_token"):
            print(json.dumps({"ok": True, "detail": "Feishu credentials verified"}))
            return 0
        if isinstance(body, dict):
            msg = body.get("msg") or f"Feishu error code {body.get('code')}"
        else:
            msg = "Unexpected non-object response from Feishu API"
        print(json.dumps({"ok": False, "error": f"Feishu rejected credentials: {msg}"}))
        return 1
    except urllib.error.HTTPError as exc:
        try:
            err_text = ""
            try:
                if exc.fp is not None:
                    err_text = exc.read(4096).decode("utf-8", errors="replace")
            except Exception:
                err_text = ""
            err_obj: Any = None
            if err_text.strip():
                try:
                    err_obj = json.loads(err_text)
                except Exception:
                    err_obj = None
            if isinstance(err_obj, dict) and (err_obj.get("code") is not None or err_obj.get("msg")):
                code = err_obj.get("code")
                msg = str(err_obj.get("msg") or "").strip()
                detail = f"{msg} (code {code})" if (msg and code is not None) else (msg or f"code {code}")
                prefix = "Feishu rejected credentials" if 400 <= exc.code < 500 else f"Feishu API error (HTTP {exc.code})"
                print(json.dumps({"ok": False, "error": f"{prefix}: {detail}"}))
            else:
                snippet = redact_urls_in_text(err_text.strip()[:300]) or str(exc.reason or "")
                print(json.dumps({"ok": False, "error": f"Feishu API returned HTTP {exc.code}: {snippet}"}))
            return 1
        finally:
            with contextlib.suppress(Exception):
                exc.close()
    except Exception as exc:
        print(json.dumps({"ok": False, "error": f"Unable to reach Feishu API: {redact_urls_in_text(str(exc))}"}))
        return 1


if __name__ == "__main__":
    if "--check-config" in sys.argv:
        raise SystemExit(_check_config())
    if "--auth" in sys.argv:
        raise SystemExit(asyncio.run(run_cli_auth_flow(feishu, conn)))
    if "--revoke-uat" in sys.argv:
        raise SystemExit(run_cli_revoke_uat(feishu, conn))
    asyncio.run(conn.run())
