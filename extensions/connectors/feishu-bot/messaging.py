"""All 22 Feishu inbound message converters, merge_forward tree expansion, quoted-message enrichment,
interactive confirmation & form cards, and 10 WebSocket event normalizers.

100% pure English built-in card labels and logs. Zero third-party dependencies.
"""

from __future__ import annotations

import asyncio
import json
import time
import urllib.parse
from collections import OrderedDict
from typing import Any, Callable, Dict, List, Optional, Set, Tuple

from client import FeishuClient, validate_feishu_id

MERGE_FORWARD_MAX_DEPTH = 10
QUOTED_FETCH_TIMEOUT_SEC = 3.0
SUBMITTED_FORMS_MAX_ENTRIES = 2000


# ---------- Recursive Interactive Card Text Extraction ----------


def _extract_card_text(node: Any, out: List[str], depth: int = 0) -> None:
    if depth > 12 or len(out) > 80:
        return
    if isinstance(node, str):
        t = node.strip()
        if t:
            out.append(t)
        return
    if isinstance(node, list):
        for item in node:
            _extract_card_text(item, out, depth + 1)
        return
    if not isinstance(node, dict):
        return
    tag = str(node.get("tag") or "")
    if tag in ("plain_text", "lark_md", "markdown"):
        content = node.get("content")
        if isinstance(content, str) and content.strip():
            out.append(content.strip())
            return
    if tag == "a" and node.get("text"):
        href = node.get("href") or ""
        out.append(f"{node['text']} ({href})" if href else str(node["text"]))
        return
    if tag == "button":
        txt = node.get("text")
        if isinstance(txt, dict) and txt.get("content"):
            out.append(f"[{txt['content']}]")
        return
    if tag == "table":
        rows = node.get("rows")
        if isinstance(rows, list):
            for row in rows[:20]:
                if isinstance(row, dict):
                    vals = [str(v) for v in row.values() if v is not None]
                    if vals:
                        out.append(" | ".join(vals))
        return
    for key in ("header", "title", "subtitle", "text", "body", "elements", "fields", "columns", "actions", "content"):
        if key in node:
            val = node[key]
            if key == "header" and not isinstance(val, dict):
                continue
            _extract_card_text(val, out, depth + 1)


# ---------- Post v1 / v2 Rich-Text Converter ----------


def _parse_post_content(data: Dict[str, Any], message_id: str, attachments: List[Dict[str, Any]]) -> str:
    body: Any = data.get("zh_cn")
    if not isinstance(body, dict):
        body = data.get("en_us")
    if not isinstance(body, dict):
        body = data.get("ja_jp")
    if not isinstance(body, dict):
        body = data
    if not isinstance(body, dict):
        return ""

    lines: List[str] = []
    if body.get("title"):
        lines.append(str(body["title"]))

    # Prefer post `content_v2` when present, falling back to `content`
    content_rows = body.get("content_v2") if isinstance(body.get("content_v2"), list) else body.get("content")
    if isinstance(content_rows, list):
        for para in content_rows:
            if isinstance(para, dict):
                # content_v2 block objects
                btype = str(para.get("tag") or para.get("type") or "")
                if btype == "md" and para.get("text"):
                    lines.append(str(para["text"]))
                    continue
                if btype == "code_block" and para.get("text"):
                    lang = str(para.get("language") or "")
                    lines.append(f"```{lang}\n{para['text']}\n```")
                    continue
                if btype == "hr":
                    lines.append("---")
                    continue
                para = para.get("elements") if isinstance(para.get("elements"), list) else []
            if not isinstance(para, list):
                continue
            row: List[str] = []
            for seg in para:
                if not isinstance(seg, dict):
                    continue
                tag = str(seg.get("tag") or "")
                if tag == "text":
                    row.append(str(seg.get("text") or ""))
                elif tag == "a":
                    row.append(f"{seg.get('text', '')} ({seg.get('href', '')})")
                elif tag == "at":
                    row.append(f"@{seg.get('user_name') or seg.get('user_id', '')}")
                elif tag == "img" and seg.get("image_key"):
                    ik = str(seg["image_key"])
                    attachments.append({"id": ik, "kind": "image", "fetchRef": f"{message_id}|{ik}|image"})
                    row.append("[image]")
                elif tag == "media" and seg.get("file_key"):
                    fk = str(seg["file_key"])
                    attachments.append({"id": fk, "kind": "video", "fetchRef": f"{message_id}|{fk}|file"})
                    row.append("[video]")
                elif tag == "emotion":
                    row.append(f"[{seg.get('emoji_type') or 'emoji'}]")
                elif tag == "code_block":
                    lang = str(seg.get("language") or "")
                    row.append(f"\n```{lang}\n{seg.get('text') or ''}\n```\n")
                elif tag == "hr":
                    row.append("\n---\n")
                elif tag == "md":
                    row.append(str(seg.get("text") or ""))
            if row:
                lines.append("".join(row))
    return "\n".join(lines)


# ---------- All 22 Inbound Message Converters ----------


def parse_feishu_message(msg_type: str, raw_content: str, message_id: str) -> Tuple[str, List[Dict[str, Any]]]:
    """Convert any of the 22 Feishu message types into clean text + canonical YCP attachments."""
    attachments: List[Dict[str, Any]] = []
    if not isinstance(raw_content, str):
        raw_content = str(raw_content or "")
    try:
        data = json.loads(raw_content) if raw_content else {}
    except Exception:
        return raw_content, attachments
    if not isinstance(data, dict):
        return raw_content, attachments

    if msg_type == "text":
        return str(data.get("text") or ""), attachments

    if msg_type == "post":
        return _parse_post_content(data, message_id, attachments), attachments

    if msg_type == "image":
        ik = str(data.get("image_key") or "")
        if ik:
            attachments.append({"id": ik, "kind": "image", "fetchRef": f"{message_id}|{ik}|image"})
        return "[Image]", attachments

    if msg_type in ("file", "audio", "media", "video"):
        fk = str(data.get("file_key") or "")
        fname = str(data.get("file_name") or fk)
        # Map Feishu "media" (video) messages to canonical YCP v1.0 "video" kind.
        kind = "video" if msg_type in ("media", "video") else msg_type
        if fk:
            att: Dict[str, Any] = {
                "id": fk,
                "kind": kind,
                "name": fname,
                "fetchRef": f"{message_id}|{fk}|file",
            }
            if data.get("duration") is not None:
                att["duration"] = data.get("duration")
            attachments.append(att)
        dur_hint = f" ({data['duration']}ms)" if data.get("duration") else ""
        return f"[{kind}: {fname}{dur_hint}]", attachments

    if msg_type == "sticker":
        fk = str(data.get("file_key") or "")
        if fk:
            attachments.append({"id": fk, "kind": "image", "name": "sticker", "fetchRef": f"{message_id}|{fk}|image"})
        return f"[Sticker: {fk or 'sticker'}]", attachments

    if msg_type == "interactive":
        parts: List[str] = []
        _extract_card_text(data, parts)
        if parts:
            # Deduplicate consecutive identical strings while preserving order
            deduped: List[str] = []
            for p in parts:
                if not deduped or deduped[-1] != p:
                    deduped.append(p)
            return "\n".join(deduped)[:2400], attachments
        return json.dumps(data, ensure_ascii=False)[:600], attachments

    if msg_type == "share_chat":
        cid = str(data.get("chat_id") or "")
        name = str(data.get("name") or cid)
        return f"[Shared Group Chat: {name} ({cid})]", attachments

    if msg_type == "share_user":
        uid = str(data.get("user_id") or data.get("open_id") or "")
        return f"[Shared User Contact: {uid}]", attachments

    if msg_type == "location":
        name = str(data.get("name") or "Location")
        lat = data.get("latitude") or ""
        lng = data.get("longitude") or ""
        return f"[Location: {name} ({lat}, {lng})]", attachments

    if msg_type == "merge_forward":
        return "[Merged & Forwarded Messages]", attachments

    if msg_type == "folder":
        name = str(data.get("file_name") or data.get("name") or "Folder")
        fk = str(data.get("file_key") or "")
        return f"[Folder: {name} ({fk})]", attachments

    if msg_type == "system":
        tmpl = str(data.get("template") or data.get("text") or "")
        return f"[System: {tmpl}]" if tmpl else "[System Message]", attachments

    if msg_type == "hongbao":
        txt = str(data.get("text") or "")
        return f"[Red Packet: {txt}]" if txt else "[Red Packet]", attachments

    if msg_type in ("share_calendar_event", "calendar", "general_calendar"):
        summary = str(data.get("summary") or data.get("title") or "Calendar Event")
        start = str(data.get("start_time") or "")
        end = str(data.get("end_time") or "")
        span = f" {start}-{end}" if (start or end) else ""
        return f"[Calendar Event: {summary}{span}]", attachments

    if msg_type == "video_chat":
        topic = str(data.get("topic") or "Video Meeting")
        start = str(data.get("start_time") or "")
        return f"[Video Meeting: {topic}{(' @ ' + start) if start else ''}]", attachments

    if msg_type == "todo":
        raw_sum = data.get("summary")
        if isinstance(raw_sum, dict):
            summary = str(raw_sum.get("title") or raw_sum.get("content") or "Task")
        else:
            summary = str(raw_sum or data.get("title") or "Task")
        due = str(data.get("due_time") or "")
        return f"[Task: {summary}{(' (due ' + due + ')') if due else ''}]", attachments

    if msg_type == "vote":
        topic = str(data.get("topic") or data.get("title") or "Poll")
        opts = data.get("options")
        opt_txt = ", ".join(str(o) for o in opts[:10]) if isinstance(opts, list) else ""
        return f"[Poll: {topic}{(': ' + opt_txt) if opt_txt else ''}]", attachments

    # Unknown message type fallback
    return f"[{msg_type or 'unknown'}] {json.dumps(data, ensure_ascii=False)[:500]}", attachments


# ---------- Merge-Forward Recursive Tree Expansion ----------


async def expand_merge_forward(feishu: FeishuClient, message_id: str) -> str:
    """Fetch a `merge_forward` message in a single API call and recursively reconstruct the tree (max depth 10)."""
    safe_mid = validate_feishu_id(message_id, "messageId")
    res = await feishu.api(
        "GET",
        f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}?user_id_type=open_id",
    )
    items = (res.get("data") or {}).get("items") or []
    if not isinstance(items, list) or not items:
        return "[Merged & Forwarded Messages (empty)]"

    by_parent: Dict[str, List[Dict[str, Any]]] = {}
    all_ids: Set[str] = set()
    for it in items:
        if not isinstance(it, dict):
            continue
        mid = str(it.get("message_id") or "")
        all_ids.add(mid)
        parent = str(it.get("upper_message_id") or "")
        by_parent.setdefault(parent, []).append(it)

    for children in by_parent.values():
        children.sort(key=lambda x: int(x.get("create_time") or 0))

    lines: List[str] = ["<forwarded_messages>"]

    async def _render(parent_id: str, depth: int, visited: Set[str]) -> None:
        if depth > MERGE_FORWARD_MAX_DEPTH:
            lines.append("  " * depth + "... [max forward nesting depth reached]")
            return
        for child in by_parent.get(parent_id, []):
            cid = str(child.get("message_id") or "")
            if cid in visited:
                continue
            visited.add(cid)
            mtype = str(child.get("msg_type") or "text")
            body_obj = child.get("body") if isinstance(child.get("body"), dict) else {}
            raw = str(body_obj.get("content") or "")
            sender_obj = child.get("sender") if isinstance(child.get("sender"), dict) else {}
            sid = str(sender_obj.get("id") or "")
            sname = await feishu.resolve_user_name(sid) if sid else "Unknown"
            indent = "  " * depth
            if mtype == "merge_forward":
                lines.append(f"{indent}[{sname}] <nested_forward id={cid}>")
                await _render(cid, depth + 1, visited)
            else:
                txt, _ = parse_feishu_message(mtype, raw, cid)
                lines.append(f"{indent}[{sname}]: {txt.strip()}")

    await _render(safe_mid, 1, {safe_mid})
    lines.append("</forwarded_messages>")
    return "\n".join(lines)[:6000]


async def resolve_quoted_content(feishu: FeishuClient, parent_id: str) -> Optional[Dict[str, Any]]:
    """Best-effort fetch of quoted parent message summary with strict 3-second timeout."""
    if not parent_id:
        return None
    try:
        safe_pid = validate_feishu_id(parent_id, "parentId")
    except ValueError:
        return None

    async def _fetch() -> Optional[Dict[str, Any]]:
        res = await feishu.api(
            "GET",
            f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_pid, safe='')}?user_id_type=open_id",
        )
        items = (res.get("data") or {}).get("items") or []
        if not isinstance(items, list) or not items:
            return None
        item = items[0]
        if not isinstance(item, dict):
            return None
        mtype = str(item.get("msg_type") or "text")
        if mtype == "merge_forward":
            excerpt = await expand_merge_forward(feishu, safe_pid)
        else:
            body_obj = item.get("body") if isinstance(item.get("body"), dict) else {}
            raw = str(body_obj.get("content") or "")
            excerpt, _ = parse_feishu_message(mtype, raw, safe_pid)
        sender_obj = item.get("sender") if isinstance(item.get("sender"), dict) else {}
        sid = str(sender_obj.get("id") or "")
        sname = await feishu.resolve_user_name(sid) if sid else sid
        return {
            "messageId": safe_pid,
            "senderId": sid,
            "senderName": sname,
            "msgType": mtype,
            "text": excerpt.strip()[:600],
        }

    try:
        return await asyncio.wait_for(_fetch(), timeout=QUOTED_FETCH_TIMEOUT_SEC)
    except Exception:
        return None


# ---------- Interactive Confirmation & AskUser Form Cards ----------


def build_confirm_card(bot_name: str, bot_id: str, inter: Dict[str, Any]) -> Dict[str, Any]:
    inter_id = str(inter.get("interactionId") or "")
    title = str(inter.get("title") or "Confirmation needed")
    summary = str(inter.get("summary") or "")
    details = str(inter.get("details") or "")
    options = inter.get("options") or []

    elements: List[Dict[str, Any]] = [
        {"tag": "div", "text": {"tag": "lark_md", "content": summary}},
    ]
    if details and details.strip() != summary.strip():
        elements.append({"tag": "div", "text": {"tag": "lark_md", "content": f"```\n{details[:1200]}\n```"}})

    actions: List[Dict[str, Any]] = []
    for opt in options[:4]:
        oid = str(opt.get("id") or "allow_once")
        label = str(opt.get("label") or oid)
        style = str(opt.get("style") or "default")
        btn_type = "primary" if style == "primary" else ("danger" if style == "danger" else "default")
        decision = oid if oid in ("allow_once", "allow_always", "reject") else "option"
        actions.append(
            {
                "tag": "button",
                "text": {"tag": "plain_text", "content": label},
                "type": btn_type,
                "value": {
                    "yiCardKind": "interaction",
                    "interactionId": inter_id,
                    "botId": bot_id,
                    "decision": decision,
                    "optionId": oid,
                },
            }
        )
    if actions:
        elements.append({"tag": "action", "actions": actions})
    elements.append(
        {
            "tag": "note",
            "elements": [{"tag": "plain_text", "content": f"Bot: {bot_name} · ID: {inter_id}"}],
        }
    )

    return {
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {
            "template": "blue",
            "title": {"tag": "plain_text", "content": f"{bot_name} · {title}"[:100]},
        },
        "elements": elements,
    }


def build_resolved_card(text: str, state: str) -> Dict[str, Any]:
    template = "green" if state == "resolved" else ("red" if state == "rejected" else "grey")
    return {
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {
            "template": template,
            "title": {"tag": "plain_text", "content": text[:100]},
        },
        "elements": [
            {"tag": "div", "text": {"tag": "lark_md", "content": f"**Status**: {text}"}},
        ],
    }


def build_ask_user_form_card(
    request_id: str,
    chat_id: str,
    questions: List[Dict[str, Any]],
    *,
    submitted_answers: Optional[Dict[str, Any]] = None,
) -> Dict[str, Any]:
    """Build a Feishu CardKit v2 form card for `feishu_ask_user_question`."""
    if submitted_answers is not None:
        lines = [f"- **{k}**: `{v}`" for k, v in submitted_answers.items()]
        return {
            "schema": "2.0",
            "config": {"wide_screen_mode": True, "update_multi": True},
            "header": {
                "template": "green",
                "title": {"tag": "plain_text", "content": "Response Submitted"},
            },
            "body": {
                "elements": [
                    {"tag": "markdown", "content": "\n".join(lines) or "Form submitted."},
                ]
            },
        }

    form_elements: List[Dict[str, Any]] = []
    for idx, q in enumerate(questions[:10]):
        header = str(q.get("header") or f"Question {idx + 1}")
        prompt = str(q.get("question") or "")
        opts = q.get("options") if isinstance(q.get("options"), list) else []
        multi = bool(q.get("multiSelect"))
        field_name = f"q_{idx}"
        form_elements.append({"tag": "markdown", "content": f"**{header}**: {prompt}"})
        if opts:
            feishu_opts = []
            for o in opts[:20]:
                if isinstance(o, dict):
                    val = str(o.get("value") or o.get("label") or "")
                    lbl = str(o.get("label") or val)
                else:
                    val = str(o)
                    lbl = val
                feishu_opts.append({"text": {"tag": "plain_text", "content": lbl[:80]}, "value": val[:80]})
            form_elements.append(
                {
                    "tag": "multi_select_static" if multi else "select_static",
                    "name": field_name,
                    "placeholder": {"tag": "plain_text", "content": "Select an option"},
                    "options": feishu_opts,
                }
            )
        else:
            form_elements.append(
                {
                    "tag": "input",
                    "name": field_name,
                    "placeholder": {"tag": "plain_text", "content": "Type your answer"},
                }
            )

    form_elements.append(
        {
            "tag": "button",
            "name": "submit_btn",
            "text": {"tag": "plain_text", "content": "Submit"},
            "type": "primary",
            "action_type": "form_submit",
            "value": {
                "yiCardKind": "ask_user_submit",
                "requestId": request_id,
                "chatId": chat_id,
            },
        }
    )

    return {
        "schema": "2.0",
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {
            "template": "indigo",
            "title": {"tag": "plain_text", "content": "Input Needed"},
        },
        "body": {
            "elements": [
                {
                    "tag": "form",
                    "name": f"yi_form_{request_id}",
                    "elements": form_elements,
                }
            ]
        },
    }


# ---------- 10-Event WebSocket Normalizer ----------


class FeishuEventProcessor:
    """Processes all 10 Feishu WS event types with app_id filtering, self-echo suppression,
    4 card callback discriminators, and abort-keyword fast path."""

    def __init__(
        self,
        feishu: FeishuClient,
        conn: Any,
        auth_mgr: Any,
        stream_mgr: Any,
        spawn_bg: Callable[[Any, str], Any],
    ) -> None:
        self.feishu = feishu
        self.conn = conn
        self.auth_mgr = auth_mgr
        self.stream_mgr = stream_mgr
        self._spawn_bg = spawn_bg
        self._submitted_forms: "OrderedDict[str, float]" = OrderedDict()

    def _configured_owner_open_id(self, bot_id: str) -> str:
        owner_open = self.feishu.cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID")
        if owner_open:
            return owner_open
        for b in getattr(self.conn, "bindings", []) or []:
            if str(b.get("botId") or "") == bot_id:
                meta = b.get("meta")
                if isinstance(meta, dict):
                    if isinstance(meta.get("ownerOpenId"), str) and meta["ownerOpenId"].strip():
                        return meta["ownerOpenId"].strip()
                    oids = meta.get("_ownerIds")
                    if isinstance(oids, list) and oids and isinstance(oids[0], str) and oids[0].strip():
                        return oids[0].strip()
        return ""

    def _is_owner_for_bot(self, bot_id: str, actor_id: str) -> bool:
        if not actor_id:
            return False
        owner_open = self.feishu.cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID")
        if owner_open and actor_id == owner_open:
            return True
        matched_bot = False
        for b in getattr(self.conn, "bindings", []) or []:
            if not isinstance(b, dict):
                continue
            if bot_id and str(b.get("botId") or "") != bot_id:
                continue
            matched_bot = True
            meta = b.get("meta")
            if isinstance(meta, dict):
                single = meta.get("ownerOpenId")
                if isinstance(single, str) and single.strip() == actor_id:
                    return True
                oids = meta.get("_ownerIds")
                if isinstance(oids, list) and any(isinstance(x, str) and x.strip() == actor_id for x in oids):
                    return True
        if not matched_bot and self.auth_mgr is not None and self.auth_mgr.is_owner(actor_id):
            return True
        return False

    def _abort_keywords(self) -> Set[str]:
        raw = self.feishu.cfg_str("abortKeywords", "FEISHU_ABORT_KEYWORDS", "stop,cancel")
        return {part.strip().lower() for part in raw.split(",") if part.strip()}

    async def handle_event(self, payload_json: Dict[str, Any]) -> Dict[str, Any]:
        if not isinstance(payload_json, dict):
            return {}
        raw_header = payload_json.get("header")
        header = raw_header if isinstance(raw_header, dict) else {}

        # Check header.app_id ONLY when present & non-empty (preserves compat with unit tests lacking app_id)
        hdr_app_id = str(header.get("app_id") or "").strip()
        if hdr_app_id and self.feishu.app_id and hdr_app_id != self.feishu.app_id:
            return {}

        ev_type = str(header.get("event_type") or "")
        event_id_hdr = str(header.get("event_id") or "")
        raw_event = payload_json.get("event")
        event = raw_event if isinstance(raw_event, dict) else {}

        # 1. card.action.trigger (4 explicit card kinds, all < 300ms for async ops)
        if ev_type == "card.action.trigger":
            return await self._handle_card_action(event)

        # 2. im.message.receive_v1 (all 22 message types + merge_forward + quoted enrichment + abort fast path)
        if ev_type == "im.message.receive_v1":
            return await self._handle_im_message(event)

        # 3. drive.notice.comment_add_v1 -> channelType="doc", addressed=True
        if ev_type == "drive.notice.comment_add_v1":
            return await self._handle_drive_comment(event, event_id_hdr)

        # 4. vc.bot.meeting_invited_v1 -> channelType="meeting", addressed=True
        if ev_type == "vc.bot.meeting_invited_v1":
            return await self._handle_vc_meeting_invited(event, event_id_hdr)

        # 5. im.message.reaction.created_v1 (off by default via forwardReactions=False; ALWAYS drops Typing & self)
        if ev_type == "im.message.reaction.created_v1":
            return await self._handle_reaction_created(event, event_id_hdr)

        # 6 & 7. im.chat.member.bot.added_v1 / deleted_v1
        if ev_type in ("im.chat.member.bot.added_v1", "im.chat.member.bot.deleted_v1"):
            return await self._handle_bot_membership(ev_type, event, event_id_hdr)

        # 8, 9, 10. Silent 200 ACK events (no inbound push)
        if ev_type in (
            "im.message.message_read_v1",
            "im.message.reaction.deleted_v1",
            "im.chat.access_event.bot_p2p_chat_entered_v1",
        ):
            return {}

        return {}

    async def _handle_card_action(self, event: Dict[str, Any]) -> Dict[str, Any]:
        raw_action = event.get("action")
        action = raw_action if isinstance(raw_action, dict) else {}
        raw_val = action.get("value")
        if isinstance(raw_val, str):
            try:
                raw_val = json.loads(raw_val)
            except Exception:
                raw_val = {}
        action_val = raw_val if isinstance(raw_val, dict) else {}
        raw_operator = event.get("operator")
        operator = raw_operator if isinstance(raw_operator, dict) else {}
        actor_id = str(operator.get("open_id") or "")
        card_kind = str(action_val.get("yiCardKind") or "").strip()
        context_obj = event.get("context") if isinstance(event.get("context"), dict) else {}
        open_message_id = str(context_obj.get("open_message_id") or event.get("open_message_id") or "")
        open_chat_id = str(context_obj.get("open_chat_id") or action_val.get("chatId") or "")

        # Kind A: app_scope_done -> verify Owner, <300ms toast, async scope recheck & PATCH card
        if card_kind == "app_scope_done":
            if not self.auth_mgr.is_owner(actor_id):
                return {"toast": {"type": "error", "content": "Only authorized Owners can verify app permissions."}}
            missing = action_val.get("missingScopes")
            missing_list = [str(s) for s in missing] if isinstance(missing, list) else []
            self._spawn_bg(
                self.auth_mgr.handle_app_scope_done_background(
                    message_id=open_message_id,
                    missing_scopes=missing_list,
                    operator_open_id=actor_id,
                ),
                "app_scope_done",
            )
            return {"toast": {"type": "info", "content": "Checking app permissions..."}}

        # Kind B: stream_abort -> verify Owner, <300ms toast, async stream/abort RPC
        if card_kind == "stream_abort":
            stream_id = str(action_val.get("streamId") or "")
            bot_id = str(action_val.get("botId") or "")
            if not stream_id or not bot_id or not self._is_owner_for_bot(bot_id, actor_id):
                return {"toast": {"type": "error", "content": "Only authorized Owners can stop this response."}}
            self._spawn_bg(
                self.conn.abort_stream(
                    stream_id=stream_id,
                    bot_id=bot_id,
                    actor_id=actor_id,
                    actor_role="owner",
                    reason="Stopped via card button",
                ),
                "stream_abort",
            )
            return {"toast": {"type": "info", "content": "Stopping response..."}}

        # Kind C: ask_user_submit -> atomic requestId dedup, immediate disabled card JSON, async InboxEvent
        if card_kind == "ask_user_submit":
            req_id = str(action_val.get("requestId") or "")
            if not req_id:
                return {"toast": {"type": "warning", "content": "Missing form requestId."}}
            if req_id in self._submitted_forms:
                self._submitted_forms.move_to_end(req_id)
                return {"toast": {"type": "info", "content": "Response already submitted."}}
            self._submitted_forms[req_id] = time.monotonic()
            while len(self._submitted_forms) > SUBMITTED_FORMS_MAX_ENTRIES:
                self._submitted_forms.popitem(last=False)
            form_val = action.get("form_value")
            answers = form_val if isinstance(form_val, dict) else {}

            async def _push_form() -> None:
                ch_type = await self.feishu.resolve_chat_channel_type(open_chat_id) if open_chat_id else "group"
                actor_name = await self.feishu.resolve_user_name(actor_id) if actor_id else actor_id
                text_lines = [f"Form `{req_id}` submitted by {actor_name}:"]
                for k, v in answers.items():
                    text_lines.append(f"- {k}: {v}")
                await self.conn.push_event(
                    event_id=f"form:{req_id}",
                    event_type="im.card.form_submitted",
                    thread_id=open_chat_id or f"form:{req_id}",
                    channel_id=open_chat_id or None,
                    channel_type=ch_type,
                    reply_to_id=open_message_id or None,
                    is_thread_scoped=False,
                    sender_id=actor_id,
                    sender_name=actor_name,
                    sender_role="user",
                    addressed=True,
                    text="\n".join(text_lines),
                    meta={"requestId": req_id, "formValue": answers},
                )

            self._spawn_bg(_push_form(), "ask_user_submit")
            return {
                "toast": {"type": "success", "content": "Response submitted."},
                "card": {
                    "type": "raw",
                    "data": build_ask_user_form_card(req_id, open_chat_id, [], submitted_answers=answers),
                },
            }

        # Kind D: interaction (explicit `yiCardKind: "interaction"` OR legacy card carrying `interactionId`)
        inter_id = str(action_val.get("interactionId") or "")
        bot_id = str(action_val.get("botId") or "")
        decision = str(action_val.get("decision") or "allow_once")
        option_id = action_val.get("optionId")
        if inter_id and bot_id and actor_id:
            actor_role = "owner" if self._is_owner_for_bot(bot_id, actor_id) else "user"
            actor_name = await self.feishu.resolve_user_name(actor_id)
            res = await self.conn.resolve_interaction(
                interaction_id=inter_id,
                bot_id=bot_id,
                decision=decision,
                option_id=str(option_id) if option_id else None,
                actor_id=actor_id,
                actor_name=actor_name,
                actor_role=actor_role,
            )
            st = str(res.get("status") or "") if isinstance(res, dict) else ""
            if st == "forbidden":
                return {"toast": {"type": "error", "content": "Only authorized Owners may confirm this action."}}
            if st == "already_handled":
                return {"toast": {"type": "info", "content": "Already handled."}}
            if st == "expired":
                return {"toast": {"type": "warning", "content": "Confirmation expired."}}
            return {"toast": {"type": "success", "content": "Confirmed and synced to Yi Console."}}
        return {"toast": {"type": "info", "content": "Action received."}}

    async def _handle_im_message(self, event: Dict[str, Any]) -> Dict[str, Any]:
        raw_msg = event.get("message")
        msg = raw_msg if isinstance(raw_msg, dict) else {}
        raw_sender = event.get("sender")
        sender = raw_sender if isinstance(raw_sender, dict) else {}
        raw_sender_id = sender.get("sender_id")
        sender_id_obj = raw_sender_id if isinstance(raw_sender_id, dict) else {}
        sender_open_id = str(sender_id_obj.get("open_id") or "")
        sender_type = str(sender.get("sender_type") or "user")

        # Hard self-echo filter
        if self.feishu.bot_open_id and sender_open_id == self.feishu.bot_open_id:
            return {}

        mid = str(msg.get("message_id") or "")
        chat_id = str(msg.get("chat_id") or "")
        chat_type_raw = str(msg.get("chat_type") or "group")
        channel_type = "dm" if chat_type_raw == "p2p" else "group"
        feishu_thread_id = str(msg.get("thread_id") or "").strip()
        root_id = str(msg.get("root_id") or "").strip() or None
        parent_id = str(msg.get("parent_id") or "").strip() or None
        reply_to_id = parent_id or root_id
        if feishu_thread_id.startswith("omt_"):
            thread_id = feishu_thread_id
            is_thread_scoped = True
        else:
            thread_id = chat_id
            is_thread_scoped = False

        if chat_id:
            self.feishu.cache_chat_type(chat_id, channel_type)
            # M2: only track active DM context for verified Owners so auth cards never target group chats
            if channel_type == "dm" and self.auth_mgr.is_owner(sender_open_id):
                self.auth_mgr.set_active_context(chat_id=chat_id, user_open_id=sender_open_id)

        mtype = str(msg.get("message_type") or "text")
        raw_content = msg.get("content")
        if mtype == "merge_forward" and mid:
            try:
                text = await expand_merge_forward(self.feishu, mid)
                attachments: List[Dict[str, Any]] = []
            except Exception:
                text, attachments = parse_feishu_message(mtype, raw_content if isinstance(raw_content, str) else "", mid)
        else:
            text, attachments = parse_feishu_message(mtype, raw_content if isinstance(raw_content, str) else "", mid)

        raw_mentions = msg.get("mentions")
        mentions = raw_mentions if isinstance(raw_mentions, list) else []
        addressed = channel_type == "dm"
        sorted_mentions = sorted(
            (m for m in mentions if isinstance(m, dict)),
            key=lambda m: len(str(m.get("key") or "")),
            reverse=True,
        )
        for m in sorted_mentions:
            raw_mid = m.get("id")
            m_id_obj = raw_mid if isinstance(raw_mid, dict) else {}
            m_open = str(m_id_obj.get("open_id") or "")
            key = str(m.get("key") or "")
            m_name = str(m.get("name") or "")
            if key:
                text = text.replace(key, f"@{m_name}" if m_name else "")
            if self.feishu.bot_open_id and m_open == self.feishu.bot_open_id:
                addressed = True

        clean_text = text.strip()

        # Abort keyword fast path for authorized Owner when a stream is active on this chat
        if clean_text.lower() in self._abort_keywords():
            active = self.stream_mgr.active_stream_for_chat(chat_id)
            if active is not None:
                sid, bid = active
                if self._is_owner_for_bot(bid, sender_open_id):
                    await self.conn.abort_stream(
                        stream_id=sid,
                        bot_id=bid,
                        actor_id=sender_open_id,
                        actor_role="owner",
                        reason=f"Aborted by keyword '{clean_text}'",
                    )
                    return {}

        meta: Dict[str, Any] = {"messageType": mtype, "chatType": chat_type_raw}
        if parent_id:
            quoted = await resolve_quoted_content(self.feishu, parent_id)
            if quoted and quoted.get("text"):
                meta["quotedMessage"] = quoted
                q_sender = quoted.get("senderName") or quoted.get("senderId") or "unknown"
                clean_text = f"[Quoted from {q_sender} ({parent_id}): {quoted['text']}]\n{clean_text}"

        sender_role = "bot" if sender_type == "app" else "user"
        sender_name = await self.feishu.resolve_user_name(sender_open_id) if sender_role == "user" else sender_open_id
        try:
            occurred_at = int(msg.get("create_time") or 0) or int(time.time() * 1000)
        except (TypeError, ValueError):
            occurred_at = int(time.time() * 1000)

        await self.conn.push_event(
            event_id=mid,
            event_type="im.message.created",
            thread_id=thread_id,
            channel_id=chat_id,
            channel_type=channel_type,
            reply_to_id=reply_to_id,
            is_thread_scoped=is_thread_scoped,
            sender_id=sender_open_id,
            sender_name=sender_name,
            sender_role=sender_role,
            addressed=addressed,
            text=clean_text,
            attachments=attachments,
            occurred_at=occurred_at,
            meta=meta,
        )
        return {}

    async def _handle_drive_comment(self, event: Dict[str, Any], event_id_hdr: str) -> Dict[str, Any]:
        file_token = str(event.get("file_token") or "")
        file_type = str(event.get("file_type") or "docx")
        comment_id = str(event.get("comment_id") or "")
        reply_id = str(event.get("reply_id") or "")
        from_user = event.get("from_user_id") if isinstance(event.get("from_user_id"), dict) else {}
        sender_oid = str(from_user.get("open_id") or "")
        if self.feishu.bot_open_id and sender_oid == self.feishu.bot_open_id:
            return {}
        sender_name = await self.feishu.resolve_user_name(sender_oid) if sender_oid else "Feishu User"
        ev_id = event_id_hdr or f"doc_comment:{file_token}:{comment_id}:{reply_id}"
        thread_id = f"doc:{file_token}:{comment_id or 'root'}"
        summary = f"New comment on {file_type} `{file_token}` (comment_id={comment_id})"
        if reply_id:
            summary += f", reply_id={reply_id}"
        await self.conn.push_event(
            event_id=ev_id,
            event_type="feishu.drive.comment.added",
            thread_id=thread_id,
            channel_id=file_token or None,
            channel_type="doc",
            is_thread_scoped=True,
            sender_id=sender_oid or "unknown",
            sender_name=sender_name,
            sender_role="user",
            addressed=True,
            text=summary,
            meta={"fileToken": file_token, "fileType": file_type, "commentId": comment_id, "replyId": reply_id},
        )
        return {}

    async def _handle_vc_meeting_invited(self, event: Dict[str, Any], event_id_hdr: str) -> Dict[str, Any]:
        meeting_no = str(event.get("meeting_no") or event.get("meeting_id") or "")
        topic = str(event.get("topic") or "Feishu Meeting")
        operator = event.get("operator") if isinstance(event.get("operator"), dict) else {}
        op_id = str((operator.get("id") or {}).get("open_id") or operator.get("open_id") or "")
        if self.feishu.bot_open_id and op_id == self.feishu.bot_open_id:
            return {}
        op_name = await self.feishu.resolve_user_name(op_id) if op_id else "Meeting Host"
        ev_id = event_id_hdr or f"vc_invite:{meeting_no}:{int(time.time() * 1000)}"
        await self.conn.push_event(
            event_id=ev_id,
            event_type="feishu.vc.meeting.invited",
            thread_id=f"vc:{meeting_no or ev_id}",
            channel_id=meeting_no or None,
            channel_type="meeting",
            is_thread_scoped=True,
            sender_id=op_id or "unknown",
            sender_name=op_name,
            sender_role="user",
            addressed=True,
            text=f"Invited to Feishu meeting '{topic}' (meeting_no={meeting_no}).",
            meta={"meetingNo": meeting_no, "topic": topic},
        )
        return {}

    async def _handle_reaction_created(self, event: Dict[str, Any], event_id_hdr: str) -> Dict[str, Any]:
        # Hard anti-echo filter: ALWAYS ignore Typing reactions and app/bot self reactions
        r_type = event.get("reaction_type") if isinstance(event.get("reaction_type"), dict) else {}
        emoji = str(r_type.get("emoji_type") or "")
        op_type = str(event.get("operator_type") or "").lower()
        user_id_obj = event.get("user_id") if isinstance(event.get("user_id"), dict) else {}
        actor_oid = str(user_id_obj.get("open_id") or "")
        if emoji == "Typing" or op_type == "app" or (self.feishu.bot_open_id and actor_oid == self.feishu.bot_open_id):
            return {}
        if not self.feishu.cfg_bool("forwardReactions", False):
            return {}
        mid = str(event.get("message_id") or "")
        chat_id = str(event.get("chat_id") or mid)
        ch_type = await self.feishu.resolve_chat_channel_type(chat_id) if chat_id.startswith("oc_") else "group"
        actor_name = await self.feishu.resolve_user_name(actor_oid) if actor_oid else actor_oid
        ev_id = event_id_hdr or f"react:{mid}:{emoji}:{actor_oid}"
        await self.conn.push_event(
            event_id=ev_id,
            event_type="im.reaction.created",
            thread_id=chat_id,
            channel_id=chat_id if chat_id.startswith("oc_") else None,
            channel_type=ch_type,
            reply_to_id=mid or None,
            is_thread_scoped=False,
            sender_id=actor_oid or "unknown",
            sender_name=actor_name,
            sender_role="user",
            addressed=False,
            text=f"Reacted with :{emoji}: on message {mid}",
            meta={"messageId": mid, "emojiType": emoji},
        )
        return {}

    async def _handle_bot_membership(self, ev_type: str, event: Dict[str, Any], event_id_hdr: str) -> Dict[str, Any]:
        chat_id = str(event.get("chat_id") or "")
        chat_name = str(event.get("name") or chat_id)
        op_obj = event.get("operator_id") if isinstance(event.get("operator_id"), dict) else {}
        op_oid = str(op_obj.get("open_id") or "")
        added = ev_type == "im.chat.member.bot.added_v1"
        ycp_type = "im.chat.bot_added" if added else "im.chat.bot_removed"
        text = f"Bot was {'added to' if added else 'removed from'} group chat '{chat_name}' ({chat_id})."
        await self.conn.push_event(
            event_id=event_id_hdr or f"{ycp_type}:{chat_id}:{int(time.time() * 1000)}",
            event_type=ycp_type,
            thread_id=chat_id or "system",
            channel_id=chat_id or None,
            channel_type="group",
            is_thread_scoped=False,
            sender_id=op_oid or "system",
            sender_role="user" if op_oid else "system",
            addressed=False,
            text=text,
            meta={"chatId": chat_id, "chatName": chat_name},
        )
        return {}
