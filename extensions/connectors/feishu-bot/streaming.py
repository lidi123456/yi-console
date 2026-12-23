"""CardKit v1 streaming card engine, 3-table fallback, error-code degradation,
and race-safe `(message_id, emoji)` Typing reaction state machine.

100% pure English built-in card labels and logs. Zero third-party dependencies.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import re
import sys
import time
import urllib.parse
from collections import OrderedDict
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Tuple

from yi_connector import OutboxError

from client import FeishuApiError, FeishuClient, validate_feishu_id

CARDKIT_THROTTLE_SEC = 0.10
IM_PATCH_THROTTLE_SEC = 1.50
TOOL_PANEL_THROTTLE_SEC = 1.50
LAZY_CREATE_DELAY_SEC = 0.35
ORPHAN_STREAM_TTL_SEC = 600.0
WATCHDOG_INTERVAL_SEC = 60.0
CLOSED_STREAM_TOMBSTONE_MAX = 500

UNAVAILABLE_MSG_CODES = frozenset({230011, 231003})
RATE_LIMIT_CODE = 230020
CARD_TABLE_LIMIT_CODE = 230099
CARD_TABLE_LIMIT_SUBCODE = "11310"

_TABLE_SEP_RE = re.compile(r"^\s*\|?(?:\s*:?-{3,}:?\s*\|)+\s*:?-{3,}:?\s*\|?\s*$")


def sanitize_tables_for_card(markdown: str, limit: int = 3) -> str:
    """Convert the (limit+1)-th and subsequent Markdown tables into fenced code blocks
    to satisfy Feishu CardKit's 3-table limit (error 230099 / subcode 11310)."""
    lines = markdown.splitlines()
    out: List[str] = []
    i = 0
    n = len(lines)
    table_count = 0
    in_code_fence = False

    while i < n:
        line = lines[i]
        stripped = line.strip()
        if stripped.startswith("```"):
            in_code_fence = not in_code_fence
            out.append(line)
            i += 1
            continue
        if (
            not in_code_fence
            and "|" in line
            and i + 1 < n
            and _TABLE_SEP_RE.match(lines[i + 1])
        ):
            table_lines = [line, lines[i + 1]]
            j = i + 2
            while j < n and "|" in lines[j] and lines[j].strip():
                table_lines.append(lines[j])
                j += 1
            table_count += 1
            if table_count <= limit:
                out.extend(table_lines)
            else:
                out.append("```text")
                out.extend(table_lines)
                out.append("```")
            i = j
            continue
        out.append(line)
        i += 1
    return "\n".join(out)


def _is_table_limit_error(exc: FeishuApiError) -> bool:
    if exc.code != CARD_TABLE_LIMIT_CODE:
        return False
    raw_str = json.dumps(exc.raw, ensure_ascii=False)
    return CARD_TABLE_LIMIT_SUBCODE in exc.msg or CARD_TABLE_LIMIT_SUBCODE in raw_str


def build_streaming_card_v2(
    *,
    stream_id: str,
    bot_id: str,
    bot_name: str,
    body_md: str,
    thinking_md: str = "",
    tool_steps: Optional[List[Dict[str, Any]]] = None,
    streaming: bool = True,
    elapsed_ms: Optional[int] = None,
    status_badge: Optional[str] = None,
    show_tool_use: bool = True,
) -> Dict[str, Any]:
    """Build Feishu CardKit Schema 2.0 JSON card (100% English labels)."""
    safe_body = sanitize_tables_for_card(body_md or ("Thinking..." if streaming else ""), limit=3)
    elements: List[Dict[str, Any]] = []

    if streaming or thinking_md.strip():
        th_preview = thinking_md.strip()
        if len(th_preview) > 4000:
            th_preview = "..." + th_preview[-4000:]
        elements.append(
            {
                "tag": "collapsible_panel",
                "expanded": False,
                "header": {
                    "title": {
                        "tag": "plain_text",
                        "content": "Reasoning (in progress)" if streaming else "Reasoning",
                    }
                },
                "elements": [
                    {
                        "tag": "markdown",
                        "element_id": "reasoning_content",
                        "content": th_preview or "...",
                    }
                ],
            }
        )

    if show_tool_use and tool_steps:
        step_lines: List[str] = []
        for s in tool_steps[-20:]:
            st = str(s.get("status") or "running")
            icon = "[...]" if st == "running" else ("[ok]" if st == "done" else "[err]")
            title = str(s.get("title") or s.get("name") or "Tool")
            ms = s.get("elapsedMs")
            dur = f" ({ms}ms)" if isinstance(ms, (int, float)) and ms >= 0 else ""
            step_lines.append(f"- {icon} {title}{dur}")
        elements.append(
            {
                "tag": "collapsible_panel",
                "expanded": streaming,
                "header": {
                    "title": {
                        "tag": "plain_text",
                        "content": f"Tools ({len(tool_steps)})",
                    }
                },
                "elements": [{"tag": "markdown", "content": "\n".join(step_lines)}],
            }
        )

    elements.append({"tag": "markdown", "element_id": "main_content", "content": safe_body})

    if streaming:
        elements.append(
            {
                "tag": "action",
                "actions": [
                    {
                        "tag": "button",
                        "text": {"tag": "plain_text", "content": "Stop"},
                        "type": "danger",
                        "value": {
                            "yiCardKind": "stream_abort",
                            "streamId": stream_id,
                            "botId": bot_id,
                        },
                    }
                ],
            }
        )

    footer_parts: List[str] = [bot_name or "Yi Bot"]
    if status_badge:
        footer_parts.append(status_badge)
    if isinstance(elapsed_ms, (int, float)) and elapsed_ms > 0:
        footer_parts.append(f"{elapsed_ms / 1000.0:.1f}s")
    elements.append(
        {
            "tag": "note",
            "elements": [{"tag": "plain_text", "content": " · ".join(footer_parts)}],
        }
    )

    return {
        "schema": "2.0",
        "config": {
            "wide_screen_mode": True,
            "streaming_mode": streaming,
            "summary": {"content": (safe_body[:80] or "Yi Bot response").replace("\n", " ")},
        },
        "body": {"elements": elements},
    }


@dataclass
class _StreamState:
    stream_id: str
    bot_id: str
    bot_name: str
    target: Dict[str, Any]
    started_at: float
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    state: str = "idle"  # idle | creating | streaming | completed | aborted | terminated | creation_failed
    mode: str = "cardkit"  # cardkit | im_patch | static
    card_id: str = ""
    original_card_id: str = ""
    message_id: str = ""
    sequence: int = 0
    thinking: str = ""
    tool_steps: List[Dict[str, Any]] = field(default_factory=list)
    body_text: str = ""
    tool_panel_dirty: bool = False
    last_flush_at: float = 0.0
    last_full_put_at: float = 0.0
    last_activity_at: float = field(default_factory=time.monotonic)
    deferred_flush_task: Optional[asyncio.Task[Any]] = None


class StreamingManager:
    """Manages active CardKit v1 streaming sessions with per-streamId asyncio.Lock serialization,
    bounded closed-stream tombstone LRU, and 10-minute orphan TTL cleanup."""

    def __init__(self, feishu: FeishuClient) -> None:
        self.feishu = feishu
        self._sessions: Dict[str, _StreamState] = {}
        self._closed_streams: OrderedDict[str, float] = OrderedDict()
        self._watchdog_task: Optional[asyncio.Task[None]] = None

    def _mark_closed(self, stream_id: str) -> None:
        if not stream_id:
            return
        self._closed_streams[stream_id] = time.monotonic()
        self._closed_streams.move_to_end(stream_id)
        while len(self._closed_streams) > CLOSED_STREAM_TOMBSTONE_MAX:
            self._closed_streams.popitem(last=False)

    def ensure_watchdog(self) -> None:
        if self._watchdog_task is not None and not self._watchdog_task.done():
            return
        try:
            loop = asyncio.get_running_loop()
            self._watchdog_task = loop.create_task(self._watchdog_loop())
        except RuntimeError:
            pass

    @staticmethod
    def _cancel_deferred_flush(s: _StreamState) -> None:
        task = s.deferred_flush_task
        s.deferred_flush_task = None
        if task is not None and not task.done():
            try:
                cur = asyncio.current_task()
            except RuntimeError:
                cur = None
            if task is not cur:
                task.cancel()

    def _schedule_deferred_flush(self, s: _StreamState, delay_sec: float) -> None:
        if s.deferred_flush_task is not None and not s.deferred_flush_task.done():
            return
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return

        async def _deferred() -> None:
            try:
                await asyncio.sleep(max(0.01, delay_sec))
                async with s.lock:
                    if s.deferred_flush_task is asyncio.current_task():
                        s.deferred_flush_task = None
                    if s.stream_id in self._closed_streams or s.state != "streaming":
                        return
                    if not s.tool_panel_dirty:
                        return
                    await self._flush_progress_locked(s, trigger="tool")
            except asyncio.CancelledError:
                raise
            except Exception:
                pass

        s.deferred_flush_task = loop.create_task(_deferred())

    async def shutdown(self) -> None:
        tasks: List[asyncio.Task[Any]] = []
        if self._watchdog_task is not None:
            if not self._watchdog_task.done():
                self._watchdog_task.cancel()
                tasks.append(self._watchdog_task)
            self._watchdog_task = None
        for s in list(self._sessions.values()):
            task = s.deferred_flush_task
            s.deferred_flush_task = None
            if task is not None and not task.done():
                task.cancel()
                tasks.append(task)
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _watchdog_loop(self) -> None:
        while True:
            await asyncio.sleep(WATCHDOG_INTERVAL_SEC)
            now = time.monotonic()
            stale_ids = [
                sid
                for sid, s in list(self._sessions.items())
                if (now - s.last_activity_at) > ORPHAN_STREAM_TTL_SEC
            ]
            for sid in stale_ids:
                s = self._sessions.get(sid)
                if s is None:
                    continue
                async with s.lock:
                    self._cancel_deferred_flush(s)
                    if s.state in ("streaming", "creating") and s.card_id:
                        try:
                            await self._close_cardkit_streaming(s, status_badge="Timed out")
                        except Exception:
                            pass
                    s.state = "aborted"
                    self._mark_closed(sid)
                    self._sessions.pop(sid, None)

    def active_stream_for_chat(self, chat_id: str, bot_id: Optional[str] = None) -> Optional[Tuple[str, str]]:
        """Return `(stream_id, bot_id)` if an active streaming session exists on `chat_id`."""
        for sid, s in self._sessions.items():
            if s.state in ("idle", "creating", "streaming"):
                t_chat = str(s.target.get("channelId") or s.target.get("threadId") or "")
                if t_chat == chat_id and (not bot_id or s.bot_id == bot_id):
                    return sid, s.bot_id
        return None

    def _next_seq(self, s: _StreamState) -> int:
        s.sequence += 1
        return s.sequence

    async def _cardkit_create(self, card_json: Dict[str, Any]) -> str:
        res = await self.feishu.api(
            "POST",
            "/open-apis/cardkit/v1/cards",
            {"type": "card_json", "data": json.dumps(card_json, ensure_ascii=False)},
        )
        cid = str((res.get("data") or {}).get("card_id") or "")
        if not cid:
            raise RuntimeError("CardKit card.create returned no card_id")
        return cid

    async def _cardkit_update_element(self, s: _StreamState, element_id: str, content: str) -> None:
        safe_cid = validate_feishu_id(s.card_id, "cardId")
        await self.feishu.api(
            "PUT",
            f"/open-apis/cardkit/v1/cards/{urllib.parse.quote(safe_cid, safe='')}/elements/{urllib.parse.quote(element_id, safe='')}/content",
            {"content": content, "sequence": self._next_seq(s)},
        )

    async def _cardkit_settings(self, s: _StreamState, streaming_mode: bool) -> None:
        safe_cid = validate_feishu_id(s.card_id, "cardId")
        await self.feishu.api(
            "PATCH",
            f"/open-apis/cardkit/v1/cards/{urllib.parse.quote(safe_cid, safe='')}/settings",
            {
                "settings": json.dumps({"streaming_mode": streaming_mode}, ensure_ascii=False),
                "sequence": self._next_seq(s),
            },
        )

    async def _cardkit_update_full(self, s: _StreamState, card_json: Dict[str, Any]) -> None:
        target_cid = s.original_card_id or s.card_id
        safe_cid = validate_feishu_id(target_cid, "cardId")
        await self.feishu.api(
            "PUT",
            f"/open-apis/cardkit/v1/cards/{urllib.parse.quote(safe_cid, safe='')}",
            {
                "card": {"type": "card_json", "data": json.dumps(card_json, ensure_ascii=False)},
                "sequence": self._next_seq(s),
            },
        )

    async def _send_card_to_target(self, target: Dict[str, Any], card_payload: Any) -> str:
        reply_to = str(target.get("replyToId") or "").strip()
        thread_id = str(target.get("threadId") or "").strip()
        channel_id = str(target.get("channelId") or "").strip()
        if reply_to.startswith("om_"):
            return await self.feishu.reply_message(reply_to, "interactive", card_payload)
        if channel_id.startswith("ou_"):
            return await self.feishu.send_message("open_id", channel_id, "interactive", card_payload)
        dest = channel_id or (thread_id if not thread_id.startswith("omt_") else "")
        if dest:
            return await self.feishu.send_message("chat_id", dest, "interactive", card_payload)
        raise RuntimeError("No target for streaming card")

    async def _ensure_card_created_locked(self, s: _StreamState) -> bool:
        if s.state == "streaming":
            return True
        if s.state in ("completed", "aborted", "terminated", "creation_failed"):
            return False
        s.state = "creating"
        show_tools = self.feishu.cfg_bool("showToolUse", True)
        card = build_streaming_card_v2(
            stream_id=s.stream_id,
            bot_id=s.bot_id,
            bot_name=s.bot_name,
            body_md=s.body_text or "Thinking...",
            thinking_md=s.thinking,
            tool_steps=s.tool_steps,
            streaming=True,
            show_tool_use=show_tools,
        )
        try:
            card_id = await self._cardkit_create(card)
            msg_id = await self._send_card_to_target(
                s.target, {"type": "card", "data": {"card_id": card_id}}
            )
            s.card_id = card_id
            s.original_card_id = card_id
            s.message_id = msg_id
            s.mode = "cardkit"
            s.state = "streaming"
            s.tool_panel_dirty = False
            now_created = time.monotonic()
            s.last_flush_at = now_created
            s.last_full_put_at = now_created
            return True
        except FeishuApiError as exc:
            if exc.code in UNAVAILABLE_MSG_CODES:
                s.state = "terminated"
                return False
            # Smoothly degrade from CardKit to standard IM interactive card + PATCH
            try:
                msg_id = await self._send_card_to_target(s.target, card)
                s.message_id = msg_id
                s.mode = "im_patch"
                s.state = "streaming"
                s.last_flush_at = time.monotonic()
                return True
            except FeishuApiError as exc2:
                if exc2.code in UNAVAILABLE_MSG_CODES:
                    s.state = "terminated"
                    return False
                s.mode = "static"
                s.state = "creation_failed"
                return False
            except Exception:
                s.mode = "static"
                s.state = "creation_failed"
                return False
        except Exception:
            s.mode = "static"
            s.state = "creation_failed"
            return False

    async def _flush_progress_locked(self, s: _StreamState, *, trigger: str = "thinking") -> None:
        if s.state != "streaming":
            return
        now = time.monotonic()
        show_tools = self.feishu.cfg_bool("showToolUse", True)
        try:
            if s.mode == "cardkit" and s.card_id:
                if s.tool_panel_dirty and show_tools:
                    # Full-card PUT is strictly throttled by TOOL_PANEL_THROTTLE_SEC (1.5s)
                    elapsed_put = now - s.last_full_put_at
                    if elapsed_put >= TOOL_PANEL_THROTTLE_SEC:
                        self._cancel_deferred_flush(s)
                        card = build_streaming_card_v2(
                            stream_id=s.stream_id,
                            bot_id=s.bot_id,
                            bot_name=s.bot_name,
                            body_md=s.body_text or "Thinking...",
                            thinking_md=s.thinking,
                            tool_steps=s.tool_steps,
                            streaming=True,
                            elapsed_ms=int((now - s.started_at) * 1000),
                            show_tool_use=show_tools,
                        )
                        await self._cardkit_update_full(s, card)
                        s.tool_panel_dirty = False
                        s.last_full_put_at = now
                        s.last_flush_at = now
                        return
                    self._schedule_deferred_flush(s, TOOL_PANEL_THROTTLE_SEC - elapsed_put)
                if (now - s.last_flush_at) < CARDKIT_THROTTLE_SEC:
                    return
                if trigger == "thinking" and s.thinking.strip():
                    th_preview = s.thinking.strip()
                    if len(th_preview) > 4000:
                        th_preview = "..." + th_preview[-4000:]
                    await self._cardkit_update_element(s, "reasoning_content", th_preview)
                    s.last_flush_at = now
                elif trigger != "tool":
                    await self._cardkit_update_element(
                        s,
                        "main_content",
                        sanitize_tables_for_card(s.body_text or "Thinking..."),
                    )
                    s.last_flush_at = now
            elif s.mode == "im_patch" and s.message_id:
                elapsed_patch = now - s.last_flush_at
                if elapsed_patch < IM_PATCH_THROTTLE_SEC:
                    if s.tool_panel_dirty and show_tools:
                        self._schedule_deferred_flush(s, IM_PATCH_THROTTLE_SEC - elapsed_patch)
                    return
                self._cancel_deferred_flush(s)
                card = build_streaming_card_v2(
                    stream_id=s.stream_id,
                    bot_id=s.bot_id,
                    bot_name=s.bot_name,
                    body_md=s.body_text or "Thinking...",
                    thinking_md=s.thinking,
                    tool_steps=s.tool_steps,
                    streaming=True,
                    elapsed_ms=int((now - s.started_at) * 1000),
                    show_tool_use=show_tools,
                )
                await self.feishu.update_card(s.message_id, card)
                s.tool_panel_dirty = False
                s.last_flush_at = now
        except FeishuApiError as exc:
            if exc.code == RATE_LIMIT_CODE:
                return  # Skip frame, preserve stream channel
            if exc.code in UNAVAILABLE_MSG_CODES:
                self._cancel_deferred_flush(s)
                s.state = "terminated"
                return
            if _is_table_limit_error(exc) and s.mode == "cardkit":
                try:
                    sanitized = build_streaming_card_v2(
                        stream_id=s.stream_id,
                        bot_id=s.bot_id,
                        bot_name=s.bot_name,
                        body_md=sanitize_tables_for_card(s.body_text or "Thinking...", limit=2),
                        thinking_md=s.thinking,
                        tool_steps=s.tool_steps,
                        streaming=True,
                        elapsed_ms=int((now - s.started_at) * 1000),
                        show_tool_use=show_tools,
                    )
                    await self._cardkit_update_full(s, sanitized)
                    s.tool_panel_dirty = False
                    s.last_full_put_at = now
                    s.last_flush_at = now
                except Exception:
                    pass
        except Exception:
            pass

    async def _close_cardkit_streaming(
        self,
        s: _StreamState,
        *,
        final_text: Optional[str] = None,
        status_badge: Optional[str] = None,
        elapsed_ms: Optional[int] = None,
    ) -> None:
        show_tools = self.feishu.cfg_bool("showToolUse", True)
        body = final_text if final_text is not None else (s.body_text or (status_badge or "Completed"))
        card = build_streaming_card_v2(
            stream_id=s.stream_id,
            bot_id=s.bot_id,
            bot_name=s.bot_name,
            body_md=body,
            thinking_md=s.thinking,
            tool_steps=s.tool_steps,
            streaming=False,
            elapsed_ms=elapsed_ms if elapsed_ms is not None else int((time.monotonic() - s.started_at) * 1000),
            status_badge=status_badge,
            show_tool_use=show_tools,
        )
        if s.mode == "cardkit" and s.card_id:
            try:
                await self._cardkit_settings(s, False)
            except FeishuApiError as exc:
                if exc.code in UNAVAILABLE_MSG_CODES:
                    s.state = "terminated"
                    raise
            except Exception:
                pass
            try:
                await self._cardkit_update_full(s, card)
            except FeishuApiError as exc:
                if _is_table_limit_error(exc):
                    card2 = build_streaming_card_v2(
                        stream_id=s.stream_id,
                        bot_id=s.bot_id,
                        bot_name=s.bot_name,
                        body_md=sanitize_tables_for_card(body, limit=2),
                        thinking_md=s.thinking,
                        tool_steps=s.tool_steps,
                        streaming=False,
                        elapsed_ms=elapsed_ms,
                        status_badge=status_badge,
                        show_tool_use=show_tools,
                    )
                    await self._cardkit_update_full(s, card2)
                else:
                    if exc.code in UNAVAILABLE_MSG_CODES:
                        s.state = "terminated"
                    raise
        elif s.mode == "im_patch" and s.message_id:
            try:
                await self.feishu.update_card(s.message_id, card)
            except FeishuApiError as exc:
                if exc.code in UNAVAILABLE_MSG_CODES:
                    s.state = "terminated"
                raise

    async def handle_stream_notification(self, params: Dict[str, Any]) -> None:
        if not self.feishu.cfg_bool("streamingCard", True):
            return
        self.ensure_watchdog()
        stream_id = str(params.get("streamId") or "").strip()
        phase = str(params.get("phase") or "").strip()
        if not stream_id or not phase:
            return
        if stream_id in self._closed_streams:
            return
        bot_ref = params.get("bot") if isinstance(params.get("bot"), dict) else {}
        target = params.get("target") if isinstance(params.get("target"), dict) else {}

        s = self._sessions.get(stream_id)
        if s is None:
            if phase in ("abort", "error", "complete"):
                self._mark_closed(stream_id)
                return
            s = _StreamState(
                stream_id=stream_id,
                bot_id=str(bot_ref.get("id") or ""),
                bot_name=str(bot_ref.get("name") or "Yi Bot"),
                target=dict(target),
                started_at=time.monotonic(),
            )
            self._sessions[stream_id] = s

        async with s.lock:
            s.last_activity_at = time.monotonic()
            if stream_id in self._closed_streams or s.state in ("completed", "aborted", "terminated"):
                return

            if phase == "start":
                return  # Lazy creation: wait for first thinking/tool >= 350ms

            if phase == "thinking":
                th = params.get("thinking")
                if isinstance(th, str):
                    s.thinking = th
                if s.state == "idle" and (time.monotonic() - s.started_at) >= LAZY_CREATE_DELAY_SEC:
                    await self._ensure_card_created_locked(s)
                elif s.state == "streaming":
                    await self._flush_progress_locked(s, trigger="thinking")
                return

            if phase == "tool":
                step = params.get("toolStep")
                if isinstance(step, dict):
                    step_id = str(step.get("id") or "")
                    replaced = False
                    for idx, existing in enumerate(s.tool_steps):
                        if step_id and existing.get("id") == step_id:
                            s.tool_steps[idx] = step
                            replaced = True
                            break
                    if not replaced:
                        s.tool_steps.append(step)
                        if len(s.tool_steps) > 20:
                            s.tool_steps = s.tool_steps[-20:]
                    s.tool_panel_dirty = True
                if s.state == "idle" and (time.monotonic() - s.started_at) >= LAZY_CREATE_DELAY_SEC:
                    await self._ensure_card_created_locked(s)
                elif s.state == "streaming":
                    await self._flush_progress_locked(s, trigger="tool")
                return

            if phase in ("abort", "error"):
                reason = str(params.get("reason") or ("Error occurred" if phase == "error" else "Stopped"))
                self._mark_closed(stream_id)
                self._cancel_deferred_flush(s)
                if s.state == "streaming":
                    if not s.body_text and phase == "abort" and reason == "Ignored" and s.message_id:
                        try:
                            safe_mid = validate_feishu_id(s.message_id, "messageId")
                            await self.feishu.api("DELETE", f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}")
                        except Exception:
                            with contextlib.suppress(Exception):
                                await self._close_cardkit_streaming(s, final_text="No reply needed.", status_badge="Closed")
                    else:
                        badge = "Error" if phase == "error" else "Stopped"
                        with contextlib.suppress(Exception):
                            await self._close_cardkit_streaming(s, final_text=reason, status_badge=badge)
                s.state = "aborted"
                self._sessions.pop(stream_id, None)
                return

    async def finalize_outbox_reply(self, env: Dict[str, Any]) -> Optional[str]:
        """If `env.payload.meta.streamId` matches an active streaming session, finalize that exact card
        in place and return its `message_id`. Returns `None` if no streaming card was created (caller
        then sends a normal single message with zero duplicate)."""
        payload = env.get("payload") if isinstance(env.get("payload"), dict) else {}
        meta = payload.get("meta") if isinstance(payload.get("meta"), dict) else {}
        stream_id = str(meta.get("streamId") or "").strip()
        if not stream_id:
            return None
        self._mark_closed(stream_id)
        s = self._sessions.get(stream_id)
        if s is None:
            return None

        async with s.lock:
            self._sessions.pop(stream_id, None)
            self._cancel_deferred_flush(s)
            if s.state == "terminated":
                raise OutboxError(
                    f"Feishu streaming card/message for stream {stream_id} is unavailable or deleted",
                    disposition="gone",
                )
            if s.state in ("completed", "creation_failed"):
                return None
            if s.state == "idle":
                # Lazy card was never created -> mark completed and let caller send a single normal message!
                s.state = "completed"
                return None
            # Card is active (`streaming`) -> finalize in place with authoritative reply text!
            if isinstance(meta.get("streamThinking"), str) and meta["streamThinking"].strip():
                s.thinking = meta["streamThinking"]
            if isinstance(meta.get("streamToolSteps"), list) and meta["streamToolSteps"]:
                s.tool_steps = meta["streamToolSteps"]
            elapsed = meta.get("elapsedMs")
            final_text = str(payload.get("text") or "")
            try:
                await self._close_cardkit_streaming(
                    s,
                    final_text=final_text,
                    elapsed_ms=int(elapsed) if isinstance(elapsed, (int, float)) else None,
                )
                s.state = "completed"
                return s.message_id or None
            except FeishuApiError as exc:
                if exc.code in UNAVAILABLE_MSG_CODES:
                    s.state = "terminated"
                    raise OutboxError(
                        f"Feishu streaming card/message unavailable (code {exc.code}): {exc.msg}",
                        disposition="gone",
                    ) from exc
                sys.stderr.write(f"[feishu-bot] failed to finalize streaming card {stream_id}: {exc}\n")
                s.state = "completed"
                return None
            except Exception as exc:
                sys.stderr.write(f"[feishu-bot] failed to finalize streaming card {stream_id}: {exc}\n")
                s.state = "completed"
                return None


# ---------- Race-Safe `(message_id, emoji)` Typing Reaction State Machine ----------


@dataclass
class _ReactionEntry:
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    state: str = "removed"  # adding | added | removed
    reaction_id: str = ""
    pending_remove: bool = False


class TypingReactionManager:
    """Eliminates the fast-reply / ignore race where `remove` arrives before `POST /reactions` returns."""

    def __init__(self, feishu: FeishuClient) -> None:
        self.feishu = feishu
        self._entries: Dict[Tuple[str, str], _ReactionEntry] = {}

    def _entry(self, message_id: str, emoji: str) -> _ReactionEntry:
        key = (message_id, emoji)
        ent = self._entries.get(key)
        if ent is None:
            ent = _ReactionEntry()
            self._entries[key] = ent
            if len(self._entries) > 1000:
                stale = [k for k, v in list(self._entries.items()) if v.state == "removed" and not v.pending_remove]
                for k in stale[:500]:
                    self._entries.pop(k, None)
        return ent

    async def handle_react_notification(self, params: Dict[str, Any]) -> None:
        if not self.feishu.cfg_bool("typingReaction", True):
            return
        target = params.get("target") if isinstance(params.get("target"), dict) else {}
        message_id = str(target.get("externalMessageId") or "").strip()
        emoji = str(params.get("emoji") or "Typing").strip()
        op = str(params.get("op") or "").strip().lower()
        if not message_id or op not in ("add", "remove"):
            return
        if op == "add":
            await self.add_reaction(message_id, emoji)
        else:
            await self.remove_reaction(message_id, emoji)

    async def add_reaction(self, message_id: str, emoji: str = "Typing") -> None:
        try:
            safe_mid = validate_feishu_id(message_id, "messageId")
        except ValueError:
            return
        ent = self._entry(safe_mid, emoji)
        async with ent.lock:
            if ent.state in ("adding", "added"):
                return
            ent.state = "adding"
            ent.pending_remove = False
            ent.reaction_id = ""
        # Perform HTTP POST outside lock so an arriving `remove` can immediately set `pending_remove=True`!
        rid = ""
        try:
            res = await self.feishu.api(
                "POST",
                f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}/reactions",
                {"reaction_type": {"emoji_type": emoji}},
            )
            rid = str((res.get("data") or {}).get("reaction_id") or "")
        except Exception:
            async with ent.lock:
                ent.state = "removed"
                ent.pending_remove = False
            return

        need_delete = False
        async with ent.lock:
            if ent.pending_remove:
                ent.state = "removed"
                ent.pending_remove = False
                need_delete = bool(rid)
            else:
                ent.reaction_id = rid
                ent.state = "added" if rid else "removed"

        if need_delete:
            await self._delete_reaction_http(safe_mid, rid)

    async def remove_reaction(self, message_id: str, emoji: str = "Typing") -> None:
        try:
            safe_mid = validate_feishu_id(message_id, "messageId")
        except ValueError:
            return
        ent = self._entries.get((safe_mid, emoji))
        if ent is None:
            return
        rid_to_delete = ""
        async with ent.lock:
            if ent.state == "adding":
                ent.pending_remove = True
                return
            if ent.state == "added":
                rid_to_delete = ent.reaction_id
                ent.reaction_id = ""
                ent.state = "removed"
                ent.pending_remove = False
        if rid_to_delete:
            await self._delete_reaction_http(safe_mid, rid_to_delete)

    async def _delete_reaction_http(self, safe_mid: str, reaction_id: str) -> None:
        try:
            safe_rid = validate_feishu_id(reaction_id, "reactionId")
            await self.feishu.api(
                "DELETE",
                f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}/reactions/{urllib.parse.quote(safe_rid, safe='')}",
            )
        except Exception:
            pass
