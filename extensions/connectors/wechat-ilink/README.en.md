[中文](README.md)

# Personal WeChat Connector (ClawBot / iLink Protocol, `wechat-ilink`)

Zero-dependency official managed **YCP v1.0** connector (Python 3.10+ standard library + `extensions/sdks/python/yi_connector.py` only) for connecting a personal WeChat account via the ClawBot / iLink long-polling protocol (experimental, no public IP or webhook required).

## Features

- **Interactive QR Login (`--auth`)**: Fetches a login QR code via `/ilink/bot/get_bot_qrcode?bot_type=3` and polls `/ilink/bot/get_qrcode_status` directly inside Yi Console. Upon confirmation, it automatically saves `botToken`, `botId`, `ownerUserId`, and a validated `baseUrl`, and supports automatic owner claim.
- **Long-Polling Ingestion & Bounded KV Persistence**:
  - Polls `/ilink/bot/getupdates` for 1:1 direct messages, skips outbound bot echoes, and extracts non-text items (images, voice messages, files, videos) into readable attachment summaries in both inbound text and `meta.attachmentsSummary` (no third-party crypto dependency needed).
  - Persists `get_updates_buf`, per-user `context_token` LRU (max 200), `seen_msg_ids` dedupe LRU (max 500), and pending confirmation cards (max 50, 1-hour TTL) in YCP `kv`, strictly bounded below 32 KiB per key.
- **Anti-Misclick Plain-Text Approval Loop (`interactions/resolve`)**:
  - Because personal WeChat iLink does not support native interactive cards, Yi Console formats confirmation requests as plain text prefixed with `[int_xxxxxxxx]` and a numbered option list.
  - **Explicit code reply** (recommended, e.g. `int_abc123 1`, `[int_abc123] 2`, `int_abc123 approve`, `int_abc123 reject`, `int_abc123 always`): Maps standard decisions (`allow_once`, `allow_always`, `reject`) and custom options (`decision="option"`, `optionId=...`). If the confirmation is already handled, expired, or forbidden, the connector replies directly in WeChat with a short status notice and **never** forwards stale command codes to Bot chat.
  - **Bare reply** (exact single digit `1`–`9` or exact approval/rejection word such as `yes`, `approve`, `reject`, `no`, or Chinese equivalents): Only intercepted when there is **exactly one** active pending confirmation for that sender within `bareApprovalWindowSec` (default 300s / 5 min). With 0 pending, multiple pending, or expired window, the message passes through normally to `inbox/push`. If a bare reply hits a confirmation that was already handled in Desktop App, the local cache entry is evicted and the message passes through to `inbox/push` so normal chat replies are never swallowed.
- **Fail-Fast Session Expiry (`-14` / HTTP 401/403)**: Stops polling immediately on `errcode == -14` or HTTP 401/403 and reports `error` status prompting QR re-login instead of hammering the API.
- **Embedded Standard MCP Server (`wechat`)**:
  - `wechat_session_status` (read-only): Returns connection state, bot/owner IDs, and users with cached `context_token` timestamps (never exposes tokens).
  - `wechat_send_text` (write): Sends plain text to a user with an active `context_token` (with optional typing indicator and automatic 4000-character chunking).

## Setup in Yi Console

1. Open Yi Console → **Connectors** → select **WeChat (Personal ClawBot / iLink)**.
2. Click **Scan QR Code**, scan with WeChat on your phone, and confirm authorization to save `botToken` and account settings automatically.
3. Bind the connector to your Bot and send any message to your bot in WeChat to activate reply `context_token` (and confirm owner claim in Yi Console if prompted).

### Advanced Configuration

| Field | Default | Description |
| --- | --- | --- |
| `botId` | Auto-filled via QR | iLink bot identifier (`ilink_bot_id`) |
| `ownerUserId` | Auto-filled via QR | Owner WeChat identifier (`ilink_user_id`), also used as default notification target |
| `baseUrl` | `https://ilinkai.weixin.qq.com` | iLink API base URL (`https://` required for remote hosts; 3xx redirects are blocked) |
| `skRouteTag` | Empty | Optional `SKRouteTag` request header |
| `sendTyping` | `true` | Best-effort typing indicator (`/ilink/bot/sendtyping`) before replying |
| `pollTimeoutSec` | `35` | Long-poll timeout in seconds (clamped to `5..=60`) |
| `bareApprovalWindowSec` | `300` | Time window in seconds for unique bare approval replies (clamped to `60..=1800`) |

## Troubleshooting

- **Permanent error: missing `context_token`**: The iLink protocol requires echoing a recent inbound `context_token` when replying. Send any message to the bot in WeChat first to establish an active context.
- **Session expired (`errcode -14`)**: The personal WeChat session has expired and polling has paused automatically. Re-scan the QR code in Connector settings to restore connectivity.
