# 通用邮箱连接器（IMAP / SMTP）(`email`)

English: [Universal Email Connector (IMAP / SMTP)](README.en.md)

零第三方依赖的 Python 连接器，基于 **YCP v1.0** 协议通过标准 **IMAP + SMTP** 接入任意邮箱（Gmail、Outlook、QQ 邮箱、网易 163 邮箱、iCloud、Fastmail 或企业自建邮件服务器）。

## 核心特性
- **零外部依赖**：仅使用 Python 3.10+ 标准库与内置 `yi_connector.py` SDK，开箱即用。
- **连接严格隔离**：后台 IMAP IDLE / 轮询使用独立专属连接；MCP 工具、`context/read` 与 `media/fetch` 各自使用短生命周期独立连接，彻底避免并发锁死与协议串包。
- **实时推送与自动降级**：优先使用 RFC 2177 `IMAP IDLE` 实时接收新邮件（每 20 分钟自动续期），服务器不支持或异常时自动无缝降级为定时间隔轮询。
- **首次启动基线保护**：首次连接时记录邮箱当前 `UIDVALIDITY` 与最大 `UID` 作为基线，绝不会把收件箱历史旧邮件一次性灌入 Bot；`UIDVALIDITY` 变更时自动重置基线。
- **编码与线程还原**：完整解码 RFC 2047 邮件头（支持 UTF-8、GB18030/GBK、Big5、Latin-1），优先提取 `text/plain` 并在仅含 HTML 时安全清洗标签（自动跳过 `<script>`/`<style>`）；基于 `References` / `In-Reply-To` 自动聚合会话线程（`thread.id = "email:<root-id>"`）。
- **防自循环与防头注入**：发出的邮件自动附加 `X-Yi-Console-Bot: 1` 并记录 `Message-ID` 至有界 LRU 缓存（KV 总大小严格控制在 32 KiB 以内），防止 Bot 自发自收死循环（同时保留主人通过普通邮件客户端给自己发邮件触发 Bot 的能力）；所有出站邮件头严格校验并拒绝 `\r`/`\n`/`\0` 注入攻击。
- **不破坏未读状态**：默认 `markSeen: false`，全程使用 `BODY.PEEK[]` 拉取邮件与附件，不会把用户的未读邮件标为已读。
- **内置标准 MCP 服务 (`email`)**：提供 `email_list_folders`、`email_search`、`email_read`、`email_send` 四个工具，并支持按需拉取历史上下文（`context/read`）与附件下载（`media/fetch`，单附件内联上限 5.5 MiB）。

## 配置步骤
1. 在你的邮箱服务商后台开启 **IMAP**（如需让 Bot 发送或回复邮件，同时开启 **SMTP**）。
2. 为 Yi Console 生成专用 **应用专用密码** 或 **客户端授权码**（不要直接填写邮箱主密码）：
   - **Gmail**：开启两步验证后，在 Google 账号安全设置中生成 App Password（IMAP：`imap.gmail.com:993`，SMTP：`smtp.gmail.com:465`）。
   - **QQ 邮箱**：设置 → 账号 → POP3/IMAP/SMTP 服务 → 开启并获取授权码（IMAP：`imap.qq.com:993`，SMTP：`smtp.qq.com:465`）。
   - **网易 163 邮箱**：设置 → POP3/SMTP/IMAP → 开启并获取授权密码（IMAP：`imap.163.com:993`，SMTP：`smtp.163.com:465`）。
   - **iCloud / Fastmail / 企业邮箱**：使用服务商提供的应用专用密码及对应 IMAP/SMTP 主机与端口。
3. 在 Yi Console 中打开 **连接器（Connectors）→ 添加连接器 → Email (IMAP / SMTP)**，填写：
   - **Email Address**：邮箱地址
   - **IMAP Server Host**：IMAP 服务器域名
   - **Password / App Password**：应用专用密码或授权码
   - **SMTP Server Host**（可选）：SMTP 服务器域名（留空则仅接收只读）
4. 点击 **测试连接**（内部执行 `--check-config` 校验 IMAP 选夹及可选 SMTP 登录），通过后绑定到目标 Bot 即可。

## 高级配置项
在配置弹窗展开 **高级设置（Advanced）** 可按需调整：
- `username`：登录用户名（默认与 `emailAddress` 相同）
- `imapPort` / `imapSecurity`：IMAP 端口（默认 `993`）与加密方式（`ssl` / `starttls` / `none`）
- `smtpPort` / `smtpSecurity`：SMTP 端口（默认 `465`）与加密方式（`ssl` / `starttls` / `none`）
- `folder`：监听的邮箱目录（默认 `INBOX`）
- `pollIntervalSec`：轮询间隔秒数（默认 `30`，范围 `10..3600`）
- `useIdle`：是否启用 IMAP IDLE 实时推送（默认 `true`）
- `markSeen`：拉取邮件后是否标记为已读（默认 `false`）
- `defaultRecipient`：主动发送 / 通知 / 确认邮件的默认收件人
- `caBundlePath`：企业自建邮件服务器的自定义 PEM CA 证书路径
- `maxBodyChars`：单封邮件正文最大字符数（默认 `16000`）

## 内置 MCP 工具（`email`）
| 工具名 | 只读 | 说明 |
| --- | --- | --- |
| `email_list_folders` | 是 | 列出当前邮箱账号的所有 IMAP 目录 |
| `email_search` | 是 | 按关键词、发件人、主题、未读状态、起始日期检索邮件 |
| `email_read` | 是 | 按 `uid` 读取完整解码正文与附件列表（使用 `BODY.PEEK[]`） |
| `email_send` | 否 | 通过 SMTP 发送纯文本邮件（支持 `cc` 与 `reply_to_message_id`） |
