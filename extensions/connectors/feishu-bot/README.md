# Feishu / Lark Open Platform Bot Connector (`feishu-bot`)

Zero-dependency Python 3.10+ connector implementing **YCP v1.0** for Feishu / Lark Open Platform enterprise bots using official persistent `pbbp2` WebSocket long-connection (no public IP or webhook URL required).

## Architecture (18 Pure-Python Modules)

- `main.py` — Thin entrypoint, YCP wiring, 58-tool MCP registration, `--check-config`, `--auth`, and `--revoke-uat` CLI hooks.
- `frame.py` — Pure-Python protobuf `pbbp2` frame codec.
- `client.py` — Feishu HTTP/OAPI client, `PinnedHTTPSConnection` DNS-rebinding defense, multipart upload, and official Feishu hosted Docs MCP (`https://mcp.feishu.cn/mcp`, JSON + SSE dual parser).
- `ws_client.py` — Persistent binary WebSocket client, multipart `FrameAssembler`, 12h/5000 `EventDeduplicator`, and 30-minute stale message filter.
- `streaming.py` — CardKit v1 streaming card engine (350ms lazy creation, monotonic sequence per-stream lock, 3-table Markdown fallback on `230099`/`11310`, `230020` rate-limit skip, IM Patch degradation, 10m orphan watchdog) and race-safe `(message_id, emoji)` `TypingReactionManager`.
- `messaging.py` — All 22 inbound message converters (including `post` v1/v2, recursive interactive card text, nested `merge_forward` trees up to depth 10, 3s quoted-message enrichment), interactive confirmation & `AskUserQuestion` form cards, and 10 WebSocket event handlers with self-echo & Typing storm suppression.
- `media.py` — Controlled sandbox media downloads (`O_CREAT|O_EXCL|O_NOFOLLOW`, executable extension neutralization to `.bin`, 30MB/200MB/200-file/24h quota), OGG/Opus & MP4 duration parsers, local media guard, and IM/Doc/Drive/Task uploads.
- `scopes.py` — Complete Feishu OAuth scope registry (108+ scopes, 20 required app scopes, 4 sensitive scopes excluded from batch auth) with 5-minute app-scope cache.
- `token_store.py` — Encrypted local UAT persistence: Windows DPAPI (`WinDLL` ctypes `CryptProtectData`/`CryptUnprotectData`), macOS Keychain (`security -i` stdin with 5s timeout), Linux `0700`/`0600` atomic `flock` + `O_NOFOLLOW`.
- `auth.py` — Dual-entry RFC 8628 UAT Device Flow (Feishu in-chat auto guidance cards on `99991672`/`99991679` + desktop secondary OAuth `--auth` / `--revoke-uat` + `notifications/auth/updated` hot sync).
- `tools_im.py`, `tools_docs.py`, `tools_drive_wiki.py`, `tools_bitable.py`, `tools_sheets.py`, `tools_calendar.py`, `tools_task.py`, `tools_common.py` — **57 risk-classified standard MCP tools (24 `read` + 22 `write` + 11 `destructive`) + 1 backward-compatible alias (`feishu_read_doc`) = 58 entries** across 11 domains.

## Key Features

- **Streaming Replies & Typing Feedback**: Owner DM `Auto` turns stream progress via CardKit v1 and finalize in place; external groups strictly never receive thinking/tool deltas (Typing reaction + final reply only).
- **Dual-Entry User Identity (UAT) Authorization**: Authorize once via Feishu Device Flow card or Yi Console Connector Details / Edit modal to unlock personal Docs, Wiki, Drive, Bitable, Sheets, Calendar, and Tasks v2; revoke anytime with one click.
- **Anti-Exfiltration Media Security**: 4 read-only download/export tools write strictly to a controlled sandbox directory (no free `output_path`); local file uploads on replies and MCP tools are canonicalized and SHA-256 verified by `yi-agentd`'s 6-layer `media_guard.rs`.
- **58 MCP Tools Across 11 Domains**:
  - **IM (11)**: `feishu_list_chats`, `feishu_send_message`, `feishu_chat_read`, `feishu_im_get_messages`, `feishu_im_search_messages`, `feishu_im_fetch_resource`, `feishu_send_media`, `feishu_im_reactions_list`, `feishu_im_message_edit`, `feishu_im_user_message`, `feishu_im_recall_message`.
  - **Cloud Docs (8 + 1 alias)**: `feishu_fetch_doc`, `feishu_read_doc`, `feishu_create_doc`, `feishu_update_doc`, `feishu_doc_overwrite_or_delete`, `feishu_doc_comments_read`, `feishu_doc_comments_write`, `feishu_doc_media_download`, `feishu_doc_media_insert`.
  - **Search / Wiki / Drive / Perm (11)**: `feishu_search_doc_wiki`, `feishu_wiki_space_read`, `feishu_wiki_space_create`, `feishu_wiki_node_read`, `feishu_wiki_node_write`, `feishu_drive_file_read`, `feishu_drive_file_write`, `feishu_drive_file_delete`, `feishu_drive_perm_list`, `feishu_drive_perm_write`, `feishu_drive_perm_delete`.
  - **Bitable (10)**: `feishu_bitable_app_read`, `feishu_bitable_app_write`, `feishu_bitable_table_read`, `feishu_bitable_table_write`, `feishu_bitable_table_delete`, `feishu_bitable_field_write`, `feishu_bitable_field_delete`, `feishu_bitable_record_read`, `feishu_bitable_record_write`, `feishu_bitable_record_delete`.
  - **Sheets (2)**: `feishu_sheet_read`, `feishu_sheet_write`.
  - **Calendar (5)**: `feishu_calendar_read`, `feishu_calendar_event_read`, `feishu_calendar_event_write`, `feishu_calendar_event_delete`, `feishu_calendar_attendee_add`.
  - **Tasks v2 (4)**: `feishu_task_read`, `feishu_task_write`, `feishu_tasklist_section_write`, `feishu_task_attachment_agent`.
  - **Contacts, OAuth & Form Cards (6)**: `feishu_get_user`, `feishu_search_user`, `feishu_oauth_status`, `feishu_oauth_authorize`, `feishu_oauth_revoke`, `feishu_ask_user_question`.

## Setup in Feishu Open Platform

1. Create a Custom App at `open.feishu.cn` (or `open.larksuite.com`), enable **Bot** capability, and grant IM / Contact / Docs / Bitable / Calendar / Task scopes as needed.
2. In **Events & Callbacks**, choose **Long Connection (WebSocket)** and subscribe to `im.message.receive_v1` (plus optional chat/reaction/drive/meeting events) and callback `card.action.trigger`.
3. In Yi Console → **Connectors** → **Connect App** → **Feishu / Lark**, enter `appId` and `appSecret`, test credentials, and bind to your Bot.
4. Optionally authorize your **User Identity (UAT)** in Connector Details (or when prompted in Feishu chat) to enable personal Docs, Bitable, Calendar, and Tasks operations.
