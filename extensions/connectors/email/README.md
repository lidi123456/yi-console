# 通用邮箱连接器（自动发现 · Exchange EWS / IMAP / SMTP）(`email`)

English: [Universal Email Connector (Auto-Discovery · Exchange EWS / IMAP / SMTP)](README.en.md)

零第三方依赖的 Python 连接器，基于 **YCP v1.0** 协议，提供**类似 Foxmail 的极简两项配置**（只需填写邮箱地址和密码），自动识别并接入**主流公共/企业云邮局（IMAP + SMTP）**以及**企业内网 Microsoft Exchange Server（EWS SOAP + NTLMv2/EPA / Basic）**。

## 核心特性
- **零外部依赖**：仅使用 Python 3.10+ 标准库（内置纯 Python RFC 1320 MD4、MS-NLMP NTLMv2、RFC 5929 TLS Channel Binding / EPA 与 EWS SOAP 引擎）与内置 `yi_connector.py` SDK，开箱即用。
- **极简自动发现**：只需输入 `emailAddress` + `password`，两阶段自动探测：
  - **阶段 A（零认证消耗）**：内置主流服务商预设表（QQ / Foxmail / 163 / 126 / Yeah / Gmail / iCloud / Aliyun / Fastmail / Zoho / Yahoo 等）、受信任云邮局 MX 白名单（腾讯企业邮 / 阿里企业邮 / 网易企业邮 / 飞书邮箱 / Google Workspace 等）、Exchange EWS 与 Autodiscover 无认证探测（同时从 NTLM Type 2 提取 NetBIOS 域名）、Mozilla Autoconfig 与 IMAP/SMTP Banner 探测。
  - **阶段 B（防 AD 锁号）**：全局共享认证预算（最多 2 次失败尝试），企业 Exchange 401/403 绝不回退试探 IMAP；运行时若密码失效/过期，立即熔断锁存（`status="error"` 并持久化凭证指纹，0 网络重试），修改凭证保存后自动恢复。
- **原生企业 Exchange 支持（EWS SOAP）**：支持 Exchange 2013 / 2016 / 2019 / SE，完整实现 NTLMv2 + TLS Extended Protection（`MsvAvChannelBindings` / `MsvAvTargetName` / 16 字节 MIC）与 Basic 回退；单次调用完成首启水位基线（不拉全量历史邮件）、增量轮询、`CreateItem` 严格 `types.xsd` 序发信、AQS/Restriction 检索与附件下载。
- **IMAP 严格隔离与网易 ID 兼容**：后台 IMAP IDLE / 轮询使用独立专属连接（RFC 2177 每 20 分钟自动续期，不支持时自动降级轮询），登录网易 163/126/yeah.net 等邮局时自动发送 RFC 2971 `IMAP ID`；MCP 工具、`context/read` 与 `media/fetch` 各自使用短生命周期独立连接。
- **编码、线程、自循环与安全防护**：完整解码 RFC 2047 与 UTF-8/GB18030/GBK/Big5/Latin-1；基于 `References`/`In-Reply-To` 聚合会话线程（`thread.id = "email:<root-id>"`）；`X-Yi-Console-Bot` + `X-Yi-Console-Msg-Id` 防自循环；严格防 RFC 5322 Header 注入与 XXE；KV 状态严格控制在 32 KiB 以内；默认不标已读（`markSeen: false`）。
- **多目录 / 子目录动态监听**：支持同时监听多个邮箱目录及嵌套子目录（每目录独立水位基线，新加目录不回灌历史邮件；上限 10 个目录），并支持在对话中让 AI 通过 MCP 工具实时查询与修改监听目录规则，立即热生效且重启持久化。
- **内置标准 MCP 服务 (`email`)**：提供 `email_list_folders`、`email_search`、`email_read`（同时支持 `itemId` 与 `uid`）、`email_send`、`email_get_watch_folders`、`email_set_watch_folders` 六个工具，并支持 `context/read` 与 `media/fetch`（单附件内联上限 5.5 MiB）。

## 配置步骤
1. 在 Yi Console 中打开 **连接器（Connectors）→ 连接应用 → 邮件（Email）**。
2. 只需填写两项：
   - **Email Address**：你的邮箱地址（例如 `alice@corp.example.com`、`user@qq.com`、`user@163.com`、`user@gmail.com`）。
   - **Password / App Password**：企业 Exchange 填写域账号密码；QQ / 163 / Gmail / iCloud 等填写服务商后台生成的授权码或应用专用密码。
3. 点击 **验证并连接**（内部执行 `--check-config` 自动探测并验证凭证），通过后绑定到目标 Bot 即可。

> **Outlook.com / Microsoft 365 云邮局提示**：微软已对公共云 Outlook.com / M365 关闭基础密码认证（IMAP/SMTP Basic Auth），仅支持 OAuth2。企业自建 Exchange Server（支持 EWS + NTLMv2 / Basic）可直接开箱使用。

## 高级配置项（可选覆盖）
大多数场景无需填写高级设置；仅在自动发现无法覆盖的私有网络或需自定义登录名（如 `CORP\alice`）时展开 **高级设置（Advanced）**：
- `protocol`：协议选择（`auto` 自动识别 / `ews` 强制 Exchange EWS / `imap` 强制 IMAP+SMTP）
- `username`：登录用户名（默认自动推导；若域账号名与邮箱前缀不同可填 `DOMAIN\user`）
- `ewsUrl` / `ewsAuth`：显式指定 Exchange EWS 地址（如 `https://webmail.corp.example.com/EWS/Exchange.asmx`）与认证模式（`auto` / `ntlm` / `basic`）
- `imapHost` / `imapPort` / `imapSecurity`：显式指定 IMAP 服务器（填写后跳过自动发现）
- `smtpHost` / `smtpPort` / `smtpSecurity`：显式指定 SMTP 服务器（手动填 `imapHost` 且 `smtpHost` 留空时为只读接收模式）
- `folder`：默认监听的邮箱目录（默认 `INBOX`，支持逗号分隔多目录如 `INBOX, Alerts`，Exchange 自动映射本地化收件箱；也可在对话中通过 `email_set_watch_folders` 动态调整）
- `includeSubfolders`：是否自动递归监听所选目录下的子目录（默认 `false`，总计最多 10 个目录）
- `pollIntervalSec`：轮询间隔秒数（默认 `30`，范围 `10..3600`）
- `useIdle`：IMAP 模式是否启用 IDLE 实时推送（默认 `true`）
- `markSeen`：拉取邮件后是否标记为已读（默认 `false`）
- `defaultRecipient`：主动发送 / 通知 / 确认邮件的默认收件人
- `caBundlePath`：企业内网自签名证书的自定义 PEM CA 证书路径
- `maxBodyChars`：单封邮件正文最大字符数（默认 `16000`）

## 内置 MCP 工具（`email`）
| 工具名 | 只读 | 说明 |
| --- | --- | --- |
| `email_list_folders` | 是 | 列出当前邮箱账号的所有目录（含层级 `path`、邮件数与未读数，支持 Exchange EWS 与 IMAP） |
| `email_search` | 是 | 按关键词、发件人、主题、未读状态、起始日期检索邮件（返回统一 `itemId`） |
| `email_read` | 是 | 按 `itemId`（或 IMAP `uid`）读取完整解码正文与附件列表（不标已读） |
| `email_send` | 否 | 发送纯文本邮件（Exchange EWS 或 SMTP，支持 `cc` 与 `reply_to_message_id`） |
| `email_get_watch_folders` | 是 | 查询当前入站监听目录规则、实际生效的目录列表及可选的全部邮箱目录 |
| `email_set_watch_folders` | 否 | 动态修改监听目录规则（支持 `replace`/`add`/`remove`/`reset`、递归子目录 `include_subfolders` 与排除目录 `exclude_folders`，持久化并立即热生效） |
