# Universal Email Connector (IMAP / SMTP) (`email`)

中文：[通用邮箱连接器（IMAP / SMTP）](README.md)

Zero-dependency Python connector implementing **YCP v1.0** over standard **IMAP + SMTP**, compatible with Gmail, Outlook, QQ Mail, 163 Mail, iCloud, Fastmail, and self-hosted mail servers.

## Features
- **Zero External Dependencies**: Uses only Python 3.10+ standard library modules and the bundled `yi_connector.py` SDK.
- **Strictly Isolated IMAP Connections**: Background IDLE/polling runs on its own dedicated IMAP connection while MCP tools, `context/read`, and `media/fetch` each open short-lived per-request connections—eliminating deadlocks and protocol interleaving.
- **IMAP IDLE Push + Polling Fallback**: Uses RFC 2177 `IDLE` when advertised by the server (re-issuing IDLE every 20 minutes and terminating cleanly with `DONE`), falling back seamlessly to interval polling if unsupported or rejected.
- **First-Start Baseline Protection**: Records current `UIDVALIDITY` and highest `UID` on initial startup so existing inbox history is never flooded into your Bot; resets cleanly if `UIDVALIDITY` changes.
- **MIME & Thread Correlation**: Decodes RFC 2047 headers across UTF-8, GB18030/GBK, Big5, and Latin-1; prefers `text/plain` with safe HTML stripping (skipping `<script>`/`<style>`); correlates threads via `References` / `In-Reply-To` (`thread.id = "email:<root-id>"`).
- **Self-Loop & Header-Injection Defense**: Tags outbound messages with `X-Yi-Console-Bot: 1` and tracks generated `Message-ID`s in a bounded LRU persisted in YCP KV (strictly under 32 KiB), preventing reply loops while still allowing the owner to email themselves from a normal mail client (`addressed=True`). Rejects `\r`, `\n`, and `\0` across all outbound headers and strictly validates email addresses.
- **Preserves Unread State**: Uses `BODY.PEEK[]` by default (`markSeen: false`) so messages are never unexpectedly marked `\Seen`.
- **Standard MCP Server (`email`) & Resources**: Exposes `email_list_folders`, `email_search`, `email_read`, and `email_send`, plus `context/read` thread history and `media/fetch` attachment downloads (capped at 5.5 MiB raw inline Base64).

## Setup
1. Enable **IMAP** (and **SMTP** if you want your Bot to send or reply to emails) in your email provider's account settings.
2. Generate an **app-specific password** or **authorization code** rather than using your main login password:
   - **Gmail**: Enable 2-Step Verification and create an App Password (IMAP: `imap.gmail.com:993`, SMTP: `smtp.gmail.com:465`).
   - **QQ Mail**: Settings → Account → Enable POP3/IMAP/SMTP and generate an authorization code (IMAP: `imap.qq.com:993`, SMTP: `smtp.qq.com:465`).
   - **163 Mail**: Settings → POP3/SMTP/IMAP → Enable service and obtain an authorization password (IMAP: `imap.163.com:993`, SMTP: `smtp.163.com:465`).
   - **iCloud / Fastmail / Self-Hosted**: Use your provider's app-specific password and IMAP/SMTP host details.
3. In Yi Console, open **Connectors → Add Connector → Email (IMAP / SMTP)** and fill in:
   - **Email Address**: Account email address
   - **IMAP Server Host**: IMAP server hostname
   - **Password / App Password**: App-specific password or authorization code
   - **SMTP Server Host** (optional): SMTP server hostname (leave blank for read-only inbox ingestion)
4. Click **Test connection** (runs `--check-config` to verify IMAP authentication + folder `SELECT` and optional SMTP authentication), then bind the connector to your Bot.

## Advanced Configuration
Expand **Advanced** in the setup dialog to customize:
- `username`: Login username (defaults to `emailAddress`)
- `imapPort` / `imapSecurity`: IMAP port (default `993`) and transport security (`ssl` / `starttls` / `none`)
- `smtpPort` / `smtpSecurity`: SMTP port (default `465`) and transport security (`ssl` / `starttls` / `none`)
- `folder`: Monitored IMAP mailbox folder (default `INBOX`)
- `pollIntervalSec`: Polling interval in seconds (default `30`, clamped `10..3600`)
- `useIdle`: Enable RFC 2177 IMAP IDLE push (default `true`)
- `markSeen`: Mark ingested emails as `\Seen` (default `false`)
- `defaultRecipient`: Default fallback recipient for proactive `send` / `notify` / `confirm` deliveries
- `caBundlePath`: Custom PEM CA bundle path for self-signed or private corporate mail servers
- `maxBodyChars`: Maximum extracted body characters per message (default `16000`)

## Embedded MCP Tools (`email`)
| Tool | Read-Only | Description |
| --- | --- | --- |
| `email_list_folders` | Yes | List available IMAP mailbox folders |
| `email_search` | Yes | Search emails by query text, sender, subject, unread flag, or date |
| `email_read` | Yes | Read full decoded email body and attachment list by `uid` (`BODY.PEEK[]`) |
| `email_send` | No | Send a plain-text email over SMTP with optional `cc` and `reply_to_message_id` |
