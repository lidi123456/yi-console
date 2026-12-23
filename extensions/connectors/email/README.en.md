# Universal Email Connector (Auto-Discovery · Exchange EWS / IMAP / SMTP) (`email`)

中文：[通用邮箱连接器（自动发现 · Exchange EWS / IMAP / SMTP）](README.md)

Zero-dependency Python connector implementing **YCP v1.0** with **Foxmail-style 2-field setup** (just email address and password). Automatically discovers and connects to **popular cloud/standard mail providers (IMAP + SMTP)** and **on-premises Microsoft Exchange Server (EWS SOAP over NTLMv2+EPA / Basic)**.

## Features
- **Zero External Dependencies**: Uses only Python 3.10+ standard library modules (including pure-Python RFC 1320 MD4, MS-NLMP NTLMv2, RFC 5929 TLS Channel Binding / EPA, and an EWS SOAP client) plus the bundled `yi_connector.py` SDK.
- **Foxmail-Style Automatic Discovery**: Enter only `emailAddress` + `password`; a two-phase discovery engine handles the rest:
  - **Phase A (0 Password Attempts)**: Built-in provider presets (QQ / Foxmail / 163 / 126 / Yeah / Gmail / iCloud / Aliyun / Fastmail / Zoho / Yahoo), hardcoded trusted MX allowlist (Tencent Exmail / Alimail / NetEase Enterprise / Feishu / Google Workspace), unauthenticated Exchange EWS & Autodiscover probes (reading NetBIOS domain from NTLM Type 2), Mozilla Autoconfig, and IMAP/SMTP banner probes.
  - **Phase B (Active Directory Anti-Lockout)**: Shared `AuthBudget` caps failed auth attempts at 2 and never falls back to IMAP after an Exchange 401/403. At runtime, any authentication failure triggers a persistent credential latch (`status="error"`, 0 further mail-server calls) until you update and save credentials.
- **Native Microsoft Exchange EWS Support**: Supports Exchange 2013 / 2016 / 2019 / SE with NTLMv2 + TLS Extended Protection (`MsvAvChannelBindings`, `MsvAvTargetName`, 16-byte MIC) and HTTP Basic fallback; 1-call baseline watermark (no historical flood), incremental watermark polling, `CreateItem` in strict `types.xsd` element order, AQS/Restriction search, and attachment download.
- **Strictly Isolated IMAP + NetEase ID Support**: Dedicated background IMAP IDLE/polling connection (RFC 2177 20-min renewal with seamless polling fallback), automatic RFC 2971 `IMAP ID` for NetEase 163/126/yeah.net mailboxes, and short-lived per-request connections for MCP tools, `context/read`, and `media/fetch`.
- **MIME, Threading, Self-Loop & Security Hygiene**: Decodes RFC 2047 headers across UTF-8, GB18030/GBK, Big5, and Latin-1; correlates threads via `References` / `In-Reply-To` (`thread.id = "email:<root-id>"`); guards against reply loops (`X-Yi-Console-Bot` + `X-Yi-Console-Msg-Id`); rejects CRLF/NUL header injection and XXE; keeps KV state strictly under 32 KiB; preserves unread state (`markSeen: false`).
- **Dynamic Multi-Folder & Subfolder Monitoring**: Monitors multiple folders and optional nested subfolders with independent per-folder watermarks (newly added folders establish a baseline with zero historical flood; safety cap of 10 folders). Users can also inspect or update watch rules directly via AI chat using MCP tools — changes persist across restarts and hot-reload immediately without restarting the connector.
- **Standard MCP Server (`email`) & Resources**: Exposes `email_list_folders`, `email_search`, `email_read` (accepting `itemId` or IMAP `uid`), `email_send`, `email_get_watch_folders`, and `email_set_watch_folders`, plus `context/read` thread history and `media/fetch` attachment downloads (capped at 5.5 MiB raw inline Base64).

## Setup
1. In Yi Console, open **Connectors → Connect App → Email**.
2. Fill in just two fields:
   - **Email Address**: Your email address (for example, `alice@corp.example.com`, `user@gmail.com`, `user@qq.com`, or `user@163.com`).
   - **Password / App Password**: Domain password for corporate Exchange, or an app-specific password / authorization code for Gmail, QQ, 163, or iCloud.
3. Click **Verify & Connect** (runs `--check-config` to auto-discover and verify credentials), then bind the connector to your Bot.

> **Outlook.com / Microsoft 365 Note**: Microsoft retired Basic Auth (password login) for cloud Outlook.com / Microsoft 365 IMAP/SMTP; OAuth2 is required for Microsoft cloud mailboxes. On-premises Microsoft Exchange Server (EWS over NTLMv2 / Basic) works out of the box.

## Advanced Configuration (Optional Overrides)
Most accounts work without touching Advanced settings. Expand **Advanced** only when you need custom overrides:
- `protocol`: Protocol mode (`auto`, `ews`, or `imap`)
- `username`: Login username override (for example, `DOMAIN\user` when AD sAMAccountName differs from the email prefix)
- `ewsUrl` / `ewsAuth`: Explicit Exchange EWS URL (e.g. `https://webmail.corp.example.com/EWS/Exchange.asmx`) and auth mode (`auto` / `ntlm` / `basic`)
- `imapHost` / `imapPort` / `imapSecurity`: Explicit IMAP server settings (bypasses auto-discovery)
- `smtpHost` / `smtpPort` / `smtpSecurity`: Explicit SMTP server settings (leave blank with manual `imapHost` for read-only IMAP)
- `folder`: Default monitored mailbox folder(s) (default `INBOX`; accepts comma-separated names like `INBOX, Alerts`, maps to Exchange distinguished `inbox` on localized servers, and can also be changed dynamically via `email_set_watch_folders`)
- `includeSubfolders`: Automatically monitor nested subfolders under the watched folder(s) (default `false`, capped at 10 folders total)
- `pollIntervalSec`: Polling interval in seconds (default `30`, clamped `10..3600`)
- `useIdle`: Enable RFC 2177 IMAP IDLE push in IMAP mode (default `true`)
- `markSeen`: Mark ingested emails as read (default `false`)
- `defaultRecipient`: Default fallback recipient for proactive `send` / `notify` / `confirm` deliveries
- `caBundlePath`: Custom PEM CA bundle path for private or self-signed corporate mail servers
- `maxBodyChars`: Maximum extracted body characters per message (default `16000`)

## Embedded MCP Tools (`email`)
| Tool | Read-Only | Description |
| --- | --- | --- |
| `email_list_folders` | Yes | List available mailbox folders with hierarchical `path` and unread counts (Exchange EWS or IMAP) |
| `email_search` | Yes | Search emails by query text, sender, subject, unread flag, or date (returns unified `itemId`) |
| `email_read` | Yes | Read full decoded email body and attachment list by `itemId` or IMAP `uid` without marking read |
| `email_send` | No | Send a plain-text email (Exchange EWS or SMTP) with optional `cc` and `reply_to_message_id` |
| `email_get_watch_folders` | Yes | Inspect the active inbound watch-folder rules, resolved monitored folders, and available mailbox folders |
| `email_set_watch_folders` | No | Update watched folders (`replace`/`add`/`remove`/`reset`, `include_subfolders`, `exclude_folders`); persists in KV and hot-reloads immediately |
