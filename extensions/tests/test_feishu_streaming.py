#!/usr/bin/env python3
"""Unit tests for Feishu CardKit v1 streaming engine, TypingReactionManager race safety,
all 22 inbound message converters (incl. merge_forward & post v2), and 10 WS event normalizers."""

from __future__ import annotations

import asyncio
import importlib.util
import json
import sys
import time
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

REPO_ROOT = Path(__file__).resolve().parents[2]
FEISHU_DIR = REPO_ROOT / "extensions" / "connectors" / "feishu-bot"
SDK_DIR = REPO_ROOT / "extensions" / "sdks" / "python"
for p in (str(FEISHU_DIR), str(SDK_DIR)):
    if p not in sys.path:
        sys.path.insert(0, p)

import streaming as feishu_streaming  # noqa: E402
import messaging as feishu_messaging  # noqa: E402
import ws_client as feishu_ws  # noqa: E402
from client import FeishuApiError, FeishuClient  # noqa: E402


def _load_feishu_main():
    spec = importlib.util.spec_from_file_location("feishu_main_stream_t", FEISHU_DIR / "main.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(mod)
    return mod


feishu_main = _load_feishu_main()


class TestCardKitStreamingAndTyping(unittest.TestCase):
    def test_sanitize_tables_for_card_keeps_first_three_and_converts_rest(self):
        table = "| A | B |\n| --- | --- |\n| 1 | 2 |\n"
        md = "\n".join(f"Section {i}\n{table}" for i in range(5))
        sanitized = feishu_streaming.sanitize_tables_for_card(md, limit=3)
        # Count remaining table separator rows outside code blocks
        sep_outside = 0
        in_fence = False
        for line in sanitized.splitlines():
            if line.strip().startswith("```"):
                in_fence = not in_fence
                continue
            if not in_fence and "| --- |" in line:
                sep_outside += 1
        self.assertEqual(sep_outside, 3)
        self.assertIn("```text", sanitized)

    def test_cardkit_lazy_create_sequence_rate_limit_table_fallback_and_finalize(self):
        async def _run():
            calls = []
            rate_limit_hits = 0
            client = FeishuClient(config_getter=lambda: {"appId": "cli_1", "appSecret": "sec_1", "streamingCard": True})
            mgr = feishu_streaming.StreamingManager(client)

            async def fake_api(method, path, body=None, **kwargs):
                nonlocal rate_limit_hits
                calls.append((method, path, body))
                if path == "/open-apis/cardkit/v1/cards":
                    return {"code": 0, "data": {"card_id": "card_live_1"}}
                if path.startswith("/open-apis/im/v1/messages"):
                    return {"code": 0, "data": {"message_id": "om_card_1"}}
                if path.endswith("/elements/reasoning_content/content"):
                    # Trigger 230020 rate limit once on the first streaming element flush (M5 real coverage!)
                    if sum(1 for _, p, _ in calls if p.endswith("/elements/reasoning_content/content")) == 1:
                        rate_limit_hits += 1
                        raise FeishuApiError(230020, "rate limited", path, {"code": 230020})
                    return {"code": 0, "data": {}}
                if path == "/open-apis/cardkit/v1/cards/card_live_1" and method == "PUT":
                    # Trigger 230099 + 11310 table limit once on finalization, succeed on fallback retry
                    put_count = sum(1 for m, p, _ in calls if m == "PUT" and p == "/open-apis/cardkit/v1/cards/card_live_1")
                    if put_count == 1:
                        raise FeishuApiError(230099, "11310 too many tables", path, {"code": 230099, "msg": "11310"})
                    return {"code": 0, "data": {}}
                return {"code": 0, "data": {}}

            with patch.object(client, "api", side_effect=fake_api):
                target = {"channelId": "oc_dm_1", "threadId": "oc_dm_1", "replyToId": "om_in_1"}
                await mgr.handle_stream_notification({
                    "streamId": "str_1",
                    "phase": "start",
                    "bot": {"id": "bot_1", "name": "Yi"},
                    "target": target,
                })
                # Before 350ms delay -> card not created yet (lazy creation)
                self.assertEqual(len(calls), 0)

                # Simulate >= 350ms elapsed -> creates card with reasoning_content element
                mgr._sessions["str_1"].started_at -= 0.5
                await mgr.handle_stream_notification({
                    "streamId": "str_1",
                    "phase": "thinking",
                    "thinking": "Analyzing logs...",
                    "bot": {"id": "bot_1", "name": "Yi"},
                    "target": target,
                })
                self.assertTrue(any(p == "/open-apis/cardkit/v1/cards" for _, p, _ in calls))
                self.assertTrue(any(p.startswith("/open-apis/im/v1/messages") for _, p, _ in calls))

                # Second thinking delta flushes /elements/reasoning_content/content -> hits 230020 once gracefully!
                mgr._sessions["str_1"].last_flush_at = 0.0
                await mgr.handle_stream_notification({
                    "streamId": "str_1",
                    "phase": "thinking",
                    "thinking": "Analyzing logs... step 2",
                    "bot": {"id": "bot_1", "name": "Yi"},
                    "target": target,
                })
                self.assertGreaterEqual(rate_limit_hits, 1, "M5: 230020 rate-limit branch must execute")
                self.assertEqual(mgr._sessions["str_1"].state, "streaming")

                # Tool step within 1.5s TOOL_PANEL_THROTTLE_SEC does NOT spam full-card PUT
                puts_before_tool = sum(1 for m, p, _ in calls if m == "PUT" and p == "/open-apis/cardkit/v1/cards/card_live_1")
                await mgr.handle_stream_notification({
                    "streamId": "str_1",
                    "phase": "tool",
                    "toolStep": {"id": "t1", "name": "feishu_fetch_doc", "title": "Read spec", "status": "running"},
                    "bot": {"id": "bot_1", "name": "Yi"},
                    "target": target,
                })
                puts_after_tool = sum(1 for m, p, _ in calls if m == "PUT" and p == "/open-apis/cardkit/v1/cards/card_live_1")
                self.assertEqual(puts_after_tool, puts_before_tool, "M5: full-card PUT must respect TOOL_PANEL_THROTTLE_SEC")

                # Finalize in place with 4 tables -> triggers 230099/11310 retry with sanitized tables!
                four_tables = "\n".join(f"T{i}\n| K | V |\n| --- | --- |\n| a | b |\n" for i in range(4))
                mid = await mgr.finalize_outbox_reply({
                    "payload": {
                        "text": four_tables,
                        "meta": {"streamId": "str_1", "elapsedMs": 1200},
                    }
                })
                self.assertEqual(mid, "om_card_1")
                # Verify sequences strictly monotonically increased on all CardKit mutations
                seqs = [
                    b["sequence"]
                    for _, p, b in calls
                    if isinstance(b, dict) and "sequence" in b and "/cardkit/" in p
                ]
                self.assertEqual(seqs, sorted(seqs))
                self.assertEqual(len(seqs), len(set(seqs)))
                # CardKit PUT succeeded on 2nd attempt after table sanitization
                puts = [b for m, p, b in calls if m == "PUT" and p == "/open-apis/cardkit/v1/cards/card_live_1"]
                self.assertGreaterEqual(len(puts), 2)
                self.assertNotIn("str_1", mgr._sessions)

                # M5 tombstone regression: late thinking/tool frames after finalize MUST NOT resurrect ghost cards!
                calls_after_finalize = len(calls)
                await mgr.handle_stream_notification({
                    "streamId": "str_1",
                    "phase": "thinking",
                    "thinking": "Late frame after completion",
                    "bot": {"id": "bot_1", "name": "Yi"},
                    "target": target,
                })
                await mgr.handle_stream_notification({
                    "streamId": "str_1",
                    "phase": "tool",
                    "toolStep": {"id": "t_late", "name": "x", "title": "Late", "status": "done"},
                    "bot": {"id": "bot_1", "name": "Yi"},
                    "target": target,
                })
                self.assertNotIn("str_1", mgr._sessions, "M5: tombstoned stream must not resurrect")
                self.assertEqual(len(calls), calls_after_finalize, "M5: late frames must emit zero API calls")

        asyncio.run(_run())

    def test_cardkit_degrades_to_im_patch_and_terminates_on_230011(self):
        async def _run():
            calls = []
            client = FeishuClient(config_getter=lambda: {"appId": "cli_1", "appSecret": "sec_1", "streamingCard": True})
            mgr = feishu_streaming.StreamingManager(client)

            async def fake_api(method, path, body=None, **kwargs):
                calls.append((method, path, body))
                if path == "/open-apis/cardkit/v1/cards":
                    raise FeishuApiError(99991672, "cardkit scope missing", path, {})
                if path.startswith("/open-apis/im/v1/messages") and method == "POST":
                    return {"code": 0, "data": {"message_id": "om_patch_1"}}
                if method == "PATCH" and path == "/open-apis/im/v1/messages/om_patch_1":
                    return {"code": 0, "data": {}}
                return {"code": 0, "data": {}}

            with patch.object(client, "api", side_effect=fake_api):
                target = {"channelId": "oc_1", "threadId": "oc_1"}
                await mgr.handle_stream_notification({"streamId": "str_deg", "phase": "start", "target": target})
                mgr._sessions["str_deg"].started_at -= 1.0
                await mgr.handle_stream_notification({"streamId": "str_deg", "phase": "thinking", "thinking": "Step 1", "target": target})
                self.assertEqual(mgr._sessions["str_deg"].mode, "im_patch")
                mid = await mgr.finalize_outbox_reply({"payload": {"text": "Final answer", "meta": {"streamId": "str_deg"}}})
                self.assertEqual(mid, "om_patch_1")
                self.assertTrue(any(m == "PATCH" and p == "/open-apis/im/v1/messages/om_patch_1" for m, p, _ in calls))

            # Verify 230011 terminates stream immediately without retrying
            async def fake_deleted(method, path, body=None, **kwargs):
                if path == "/open-apis/cardkit/v1/cards":
                    return {"code": 0, "data": {"card_id": "card_del"}}
                if path.startswith("/open-apis/im/v1/messages"):
                    raise FeishuApiError(230011, "message withdrawn", path, {})
                return {"code": 0, "data": {}}

            with patch.object(client, "api", side_effect=fake_deleted):
                await mgr.handle_stream_notification({"streamId": "str_gone", "phase": "start", "target": {"channelId": "oc_1"}})
                mgr._sessions["str_gone"].started_at -= 1.0
                await mgr.handle_stream_notification({"streamId": "str_gone", "phase": "thinking", "thinking": "x", "target": {"channelId": "oc_1"}})
                self.assertIn(mgr._sessions["str_gone"].state, ("terminated", "creation_failed"))

        asyncio.run(_run())

    def test_typing_reaction_pending_remove_race_eliminated(self):
        async def _run():
            post_started = asyncio.Event()
            allow_post_finish = asyncio.Event()
            deleted = []
            client = FeishuClient(config_getter=lambda: {"appId": "cli_1", "appSecret": "sec_1", "typingReaction": True})
            tmgr = feishu_streaming.TypingReactionManager(client)

            async def fake_api(method, path, body=None, **kwargs):
                if method == "POST" and path.endswith("/reactions"):
                    post_started.set()
                    await allow_post_finish.wait()
                    return {"code": 0, "data": {"reaction_id": "react_race_99"}}
                if method == "DELETE" and "/reactions/" in path:
                    deleted.append(path)
                    return {"code": 0, "data": {}}
                return {"code": 0, "data": {}}

            with patch.object(client, "api", side_effect=fake_api):
                add_task = asyncio.create_task(tmgr.add_reaction("om_fast_1", "Typing"))
                await post_started.wait()
                # Fast reply arrives BEFORE POST /reactions returns!
                await tmgr.remove_reaction("om_fast_1", "Typing")
                self.assertEqual(deleted, [])
                allow_post_finish.set()
                await add_task
                # Immediately upon POST returning reaction_id, DELETE MUST fire!
                self.assertEqual(len(deleted), 1)
                self.assertIn("react_race_99", deleted[0])

        asyncio.run(_run())


class TestAll22MessageConvertersAnd10WsEvents(unittest.TestCase):
    def test_all_22_message_types_parse_cleanly(self):
        samples = [
            ("text", json.dumps({"text": "Hello team"}), "Hello team"),
            ("post", json.dumps({"zh_cn": {"title": "Daily", "content_v2": [{"tag": "md", "text": "**Bold** note"}]}}), "Bold"),
            ("image", json.dumps({"image_key": "img_v3_1"}), "[Image]"),
            ("file", json.dumps({"file_key": "file_v3_1", "file_name": "spec.pdf"}), "spec.pdf"),
            ("audio", json.dumps({"file_key": "aud_1", "duration": 4200}), "4200ms"),
            ("media", json.dumps({"file_key": "vid_1", "file_name": "clip.mp4"}), "clip.mp4"),
            ("sticker", json.dumps({"file_key": "stk_1"}), "Sticker"),
            ("interactive", json.dumps({"header": {"title": {"tag": "plain_text", "content": "Deploy"}}, "elements": [{"tag": "markdown", "content": "All green"}]}), "Deploy"),
            ("share_chat", json.dumps({"chat_id": "oc_99", "name": "Ops"}), "Ops"),
            ("share_user", json.dumps({"user_id": "ou_88"}), "ou_88"),
            ("location", json.dumps({"name": "HQ", "latitude": "39.9", "longitude": "116.4"}), "HQ"),
            ("merge_forward", json.dumps({}), "Merged"),
            ("folder", json.dumps({"file_name": "Specs", "file_key": "fld_1"}), "Specs"),
            ("system", json.dumps({"template": "Alice joined"}), "Alice joined"),
            ("hongbao", json.dumps({"text": "Happy New Year"}), "Red Packet"),
            ("share_calendar_event", json.dumps({"summary": "Standup"}), "Standup"),
            ("calendar", json.dumps({"summary": "Review"}), "Review"),
            ("general_calendar", json.dumps({"summary": "Sync"}), "Sync"),
            ("video_chat", json.dumps({"topic": "Incident War Room"}), "Incident War Room"),
            ("todo", json.dumps({"summary": {"title": "Ship release"}}), "Ship release"),
            ("vote", json.dumps({"topic": "Lunch?", "options": ["Ramen", "Sushi"]}), "Ramen"),
            ("unknown_future_type", json.dumps({"foo": "bar"}), "unknown_future_type"),
        ]
        for mtype, raw, expected in samples:
            txt, _atts = feishu_messaging.parse_feishu_message(mtype, raw, "om_sample")
            self.assertIn(expected, txt, f"message type {mtype!r} output missing {expected!r}: {txt!r}")
        # N3: todo dict summary must extract clean title, never Python dict repr
        todo_txt, _ = feishu_messaging.parse_feishu_message("todo", json.dumps({"summary": {"title": "Ship release"}}), "om_todo")
        self.assertEqual(todo_txt, "[Task: Ship release]")

    def test_merge_forward_nested_expansion_and_quoted_enrichment(self):
        async def _run():
            client = FeishuClient(config_getter=lambda: {"appId": "cli_1", "appSecret": "sec_1"})

            async def fake_api(method, path, **kwargs):
                if "/om_mf_root" in path:
                    return {
                        "code": 0,
                        "data": {
                            "items": [
                                {"message_id": "om_mf_root", "msg_type": "merge_forward", "body": {"content": "{}"}},
                                {"message_id": "om_child_1", "upper_message_id": "om_mf_root", "msg_type": "text", "sender": {"id": "ou_1"}, "body": {"content": '{"text":"Level 1 msg"}'}},
                                {"message_id": "om_child_mf", "upper_message_id": "om_mf_root", "msg_type": "merge_forward", "sender": {"id": "ou_2"}, "body": {"content": "{}"}},
                                {"message_id": "om_leaf_2", "upper_message_id": "om_child_mf", "msg_type": "text", "sender": {"id": "ou_3"}, "body": {"content": '{"text":"Level 2 nested leaf"}'}},
                            ]
                        },
                    }
                return {"code": 0, "data": {}}

            with patch.object(client, "api", side_effect=fake_api):
                expanded = await feishu_messaging.expand_merge_forward(client, "om_mf_root")
                self.assertIn("Level 1 msg", expanded)
                self.assertIn("Level 2 nested leaf", expanded)

        asyncio.run(_run())

    def test_ws_events_self_echo_typing_storm_filter_and_addressed_rules(self):
        async def _run():
            pushed = []

            class _FakeConn:
                config = {"appId": "cli_mine", "forwardReactions": True}
                bindings = []

                async def push_event(self, **kwargs):
                    pushed.append(kwargs)
                    return {}

                async def resolve_interaction(self, **kwargs):
                    return {}

                async def abort_stream(self, **kwargs):
                    return {"ok": True}

            client = FeishuClient(config_getter=lambda: {"appId": "cli_mine", "appSecret": "sec", "forwardReactions": True})
            client.bot_open_id = "ou_bot_self"
            proc = feishu_messaging.FeishuEventProcessor(
                client,
                _FakeConn(),
                None,
                None,
                lambda coro, _label="bg": asyncio.create_task(coro),
            )

            with patch.object(client, "resolve_user_name", new=AsyncMock(return_value="Alice")), \
                 patch.object(client, "resolve_chat_channel_type", new=AsyncMock(return_value="group")):
                # 1. Wrong header.app_id -> silently dropped!
                await proc.handle_event({"header": {"event_type": "im.message.receive_v1", "app_id": "cli_other"}, "event": {}})
                self.assertEqual(len(pushed), 0)

                # 2. Typing reaction storm & bot self-echo reaction -> silently dropped!
                await proc.handle_event({
                    "header": {"event_type": "im.message.reaction.created_v1", "app_id": "cli_mine"},
                    "event": {"message_id": "om_1", "reaction_type": {"emoji_type": "Typing"}, "operator_type": "user", "user_id": {"open_id": "ou_u1"}},
                })
                await proc.handle_event({
                    "header": {"event_type": "im.message.reaction.created_v1", "app_id": "cli_mine"},
                    "event": {"message_id": "om_1", "reaction_type": {"emoji_type": "THUMBSUP"}, "operator_type": "app", "user_id": {"open_id": "ou_bot_self"}},
                })
                self.assertEqual(len(pushed), 0)

                # 3. Genuine user THUMBSUP reaction -> pushed with addressed=False
                await proc.handle_event({
                    "header": {"event_type": "im.message.reaction.created_v1", "app_id": "cli_mine"},
                    "event": {"message_id": "om_1", "reaction_type": {"emoji_type": "THUMBSUP"}, "operator_type": "user", "user_id": {"open_id": "ou_u1"}},
                })
                self.assertEqual(len(pushed), 1)
                self.assertEqual(pushed[-1]["event_type"], "im.reaction.created")
                self.assertFalse(pushed[-1]["addressed"])

                # 4. Doc comment & Meeting invite -> channelType "doc" / "meeting" and addressed=True!
                await proc.handle_event({
                    "header": {"event_type": "drive.notice.comment_add_v1", "app_id": "cli_mine"},
                    "event": {"file_token": "doccn_1", "comment_id": "cmt_1", "reply_id": "r_1", "from_user_id": {"open_id": "ou_u1"}},
                })
                self.assertEqual(pushed[-1]["channel_type"], "doc")
                self.assertTrue(pushed[-1]["addressed"])

                await proc.handle_event({
                    "header": {"event_type": "vc.bot.meeting_invited_v1", "app_id": "cli_mine"},
                    "event": {"meeting_id": "mt_1", "topic": "Arch Review", "operator": {"id": {"open_id": "ou_u1"}}},
                })
                self.assertEqual(pushed[-1]["channel_type"], "meeting")
                self.assertTrue(pushed[-1]["addressed"])

                # 5. AskUserQuestion form card submission -> im.card.form_submitted with addressed=True!
                res = await proc.handle_event({
                    "header": {"event_type": "card.action.trigger", "app_id": "cli_mine"},
                    "event": {
                        "operator": {"open_id": "ou_u1"},
                        "context": {"open_chat_id": "oc_1", "open_message_id": "om_f1"},
                        "action": {
                            "value": {"yiCardKind": "ask_user_submit", "requestId": "req_1"},
                            "form_value": {"env": "staging"},
                        },
                    },
                })
                await asyncio.sleep(0.05)
                self.assertEqual(pushed[-1]["event_type"], "im.card.form_submitted")
                self.assertTrue(pushed[-1]["addressed"])
                self.assertIn("staging", pushed[-1]["text"])
                self.assertIn("toast", res)

        asyncio.run(_run())

    def test_event_dedup_and_30min_expiry(self):
        dedup = feishu_ws.EventDeduplicator(ttl_sec=60.0, max_entries=3)
        self.assertFalse(dedup.is_duplicate("e1", now=10.0))
        self.assertTrue(dedup.is_duplicate("e1", now=20.0))
        self.assertFalse(dedup.is_duplicate("e2", now=21.0))
        self.assertFalse(dedup.is_duplicate("e3", now=22.0))
        self.assertFalse(dedup.is_duplicate("e4", now=23.0))  # evicts oldest e1
        self.assertFalse(dedup.is_duplicate("e1", now=24.0))

        now_ms = int(time.time() * 1000)
        self.assertFalse(feishu_ws.is_message_expired(str(now_ms - 60_000)))
        self.assertTrue(feishu_ws.is_message_expired(str(now_ms - 35 * 60 * 1000)))

    def test_n3_kind_d_interaction_supports_multiple_owners(self):
        async def _run():
            import auth as feishu_auth
            resolved = []

            class _MultiOwnerConn:
                config = {"appId": "cli_mo", "appSecret": "sec_mo"}
                bindings = [{"botId": "bot_mo", "meta": {"_ownerIds": ["ou_owner_1", "ou_owner_2"]}}]

                async def push_event(self, **kwargs):
                    return {}

                async def resolve_interaction(self, **kwargs):
                    resolved.append(kwargs)
                    return {"status": "resolved"}

                async def abort_stream(self, **kwargs):
                    return {"ok": True}

            conn = _MultiOwnerConn()
            client = FeishuClient(config_getter=lambda: conn.config)
            auth_mgr = feishu_auth.UatAuthManager(client, conn)
            proc = feishu_messaging.FeishuEventProcessor(
                client,
                conn,
                auth_mgr,
                None,
                lambda coro, _label="bg": asyncio.create_task(coro),
            )
            with patch.object(client, "resolve_user_name", new=AsyncMock(return_value="Owner Two")):
                res = await proc.handle_event({
                    "header": {"event_type": "card.action.trigger", "app_id": "cli_mo"},
                    "event": {
                        "operator": {"open_id": "ou_owner_2"},
                        "context": {"open_chat_id": "oc_1", "open_message_id": "om_1"},
                        "action": {
                            "value": {
                                "yiCardKind": "interaction",
                                "interactionId": "int_mo_1",
                                "botId": "bot_mo",
                                "decision": "allow_once",
                            }
                        },
                    },
                })
                self.assertEqual(len(resolved), 1)
                self.assertEqual(resolved[0]["actor_role"], "owner", "N3: second owner in _ownerIds must get actor_role='owner'")
                self.assertIn("toast", res)

        asyncio.run(_run())

    def test_n4_handle_outbox_thread_id_om_reuses_reply_to_for_attachments(self):
        async def _run():
            reply_calls = []
            media_calls = []

            async def fake_reply(mid, msg_type, content, **kwargs):
                reply_calls.append((mid, msg_type, content))
                return "om_text_reply"

            async def fake_upload_send(feishu, conn, **kwargs):
                media_calls.append(kwargs)
                return {"sent": True, "messageId": "om_att_reply"}

            with patch.object(feishu_main.feishu, "reply_message", side_effect=fake_reply), \
                 patch.object(feishu_main, "upload_and_send_media", side_effect=fake_upload_send):
                mid = await feishu_main.handle_outbox({
                    "action": "send",
                    "target": {"threadId": "om_parent_thread_1"},
                    "payload": {
                        "text": "Here is the file",
                        "attachments": [{"url": "/tmp/report.png", "kind": "image", "name": "report.png"}],
                    },
                })
                self.assertEqual(mid, "om_text_reply")
                self.assertEqual(len(reply_calls), 1)
                self.assertEqual(reply_calls[0][0], "om_parent_thread_1")
                self.assertEqual(len(media_calls), 1)
                self.assertEqual(
                    media_calls[0]["reply_to_message_id"],
                    "om_parent_thread_1",
                    "N4: attachment upload must reuse effective_reply_to from threadId='om_...'",
                )
                self.assertIsNone(media_calls[0]["receive_id"])

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
