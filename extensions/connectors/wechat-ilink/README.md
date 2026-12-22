[English](README.en.md)

# 个人微信连接器（ClawBot / iLink 协议，`wechat-ilink`）

零第三方依赖的官方 **YCP v1.0** 托管连接器（仅使用 Python 3.10+ 标准库与 `extensions/sdks/python/yi_connector.py`），通过微信 ClawBot / iLink 长轮询协议连接个人微信账号（实验性能力，无需公网 IP 或 Webhook）。

## 核心特性

- **交互式扫码登录（`--auth`）**：通过 `/ilink/bot/get_bot_qrcode?bot_type=3` 与 `/ilink/bot/get_qrcode_status` 在 Yi Console 内直接展示登录二维码，扫码确认后自动回填 `botToken`、`botId`、`ownerUserId` 与校验后的 `baseUrl`，并支持 Owner 自动认领。
- **长轮询消息接入与有界 KV 持久化**：
  - 使用 `/ilink/bot/getupdates` 接收一对一私聊消息，过滤机器人自身回声，按需将图片、语音、文件、视频等非文本消息提取为清晰的附件元数据摘要（写入文本与 `meta.attachmentsSummary`，不依赖第三方加密库解密 CDN）。
  - 在 YCP `kv` 中持久化游标 `get_updates_buf`、用户 `context_token` LRU（上限 200 条）、已处理消息去重表（上限 500 条）与待确认卡片记录（上限 50 条、1 小时自动过期），每个 KV 键严格控制在 32 KiB 以内。
- **防误触纯文本确认闭环（`interactions/resolve`）**：
  - 由于个人微信 iLink 不支持交互式按钮卡片，Yi Console 会将需要确认的敏感操作转为带 `[int_xxxxxxxx]` 编号与选项列表的纯文本消息下发。
  - **显式编号回复**（推荐，如 `int_abc123 1`、`[int_abc123] 2`、`int_abc123 approve`、`int_abc123 reject`、`int_abc123 always`）：精准映射标准决策与自定义选项；若该确认已过期或已在桌面端处理，将直接向微信回复简短状态提示，**绝不会**将失效指令转发给 Bot 对话。
  - **极简裸回复**（如单个数字 `1`~`9` 或 `同意`/`批准`/`拒绝`/`yes`/`approve`/`reject`）：仅当该用户在 `bareApprovalWindowSec`（默认 300 秒 / 5 分钟）内**恰好只有一条**待处理确认时才尝试匹配；若存在 0 条、多条或超时，则不拦截并正常作为聊天消息转发。若该确认已在桌面端提前处理，则自动清理本地缓存并将该裸回复放行至 Bot，避免误吞普通消息。
- **会话失效保护（`-14` / HTTP 401/403）**：一旦检测到 `errcode == -14` 或鉴权失败，立即停止轮询并上报 `error` 状态提示重新扫码，避免死循环频繁请求上游接口。
- **内置标准 MCP Server（`wechat`）**：
  - `wechat_session_status`（只读）：返回当前连接状态、Bot/Owner 标识与活跃用户的 `context_token` 更新时间（绝不暴露任何 Token）。
  - `wechat_send_text`（写入）：向拥有有效 `context_token` 的微信用户发送纯文本消息（超长自动按 4000 字符安全分段，并可选发送输入中状态）。

## 在 Yi Console 中配置

1. 打开 Yi Console → **Connectors（连接器）** → 选择 **WeChat (Personal ClawBot / iLink)**。
2. 点击 **扫码登录（Scan QR Code）**，使用手机微信扫描二维码并确认授权，系统会自动保存 `botToken` 及账号配置。
3. 将该连接器绑定到你的 Bot，并在手机微信中向机器人发送任意一条消息，以建立回复所需的 `context_token`（如尚未绑定 Owner，可在桌面端一键确认认领）。

### 高级配置项（Advanced）

| 配置项 | 默认值 | 说明 |
| --- | --- | --- |
| `botId` | 扫码自动填充 | iLink 机器人标识（`ilink_bot_id`） |
| `ownerUserId` | 扫码自动填充 | 机器人拥有者的微信标识（`ilink_user_id`），同时作为默认通知目标 |
| `baseUrl` | `https://ilinkai.weixin.qq.com` | iLink API 基础地址（远程地址强制 `https://`，禁止 3xx 重定向） |
| `skRouteTag` | 空 | 可选路由标签请求头（`SKRouteTag`） |
| `sendTyping` | `true` | 回复前尽力发送输入中状态（`/ilink/bot/sendtyping`） |
| `pollTimeoutSec` | `35` | 长轮询超时秒数（自动限制在 `5..=60`） |
| `bareApprovalWindowSec` | `300` | 单条待确认时允许裸回复（如 `1` / `同意`）的时间窗口（自动限制在 `60..=1800`） |

## 常见问题

- **提示缺少 `context_token`（永久失败）**：iLink 协议要求每条回复携带该用户最近入站消息下发的 `context_token`。请先在微信中向机器人发一条消息以刷新上下文。
- **提示会话过期（`errcode -14`）**：个人微信登录态已过期，连接器已主动暂停轮询。请在连接器设置中重新扫码登录即可恢复。
