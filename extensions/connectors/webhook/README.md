# 通用 Webhook 网关连接器（`webhook`）

[English](README.en.md)

零第三方依赖的 Python 官方内置连接器（基于 **YCP v1.0**），为 Yi Console Bot 提供统一的 **HTTP Webhook 入站接收**、**多平台出站投递（含 SSRF 纵深防御）** 以及标准 **MCP 工具**。

## 核心特性

- **入站 HTTP 监听（`listenEnabled`）**：
  - 基于 `ThreadingHTTPServer`（守护线程、请求体严格限流，超出 `maxBodyBytes` 返回 `413`、优雅停机）。
  - 拒绝带 `Origin` / `Sec-Fetch-Site: cross-site` 或 `OPTIONS` 预检的浏览器跨站请求（返回 `403`），防范本地 CSRF / DNS 重绑定。
  - 当配置 `inboundSecret` 时，支持三种常时间比对（`hmac.compare_digest`）鉴权方式（缺失或无效返回 `401`）：
    - `Authorization: Bearer <secret>`
    - `X-Webhook-Token: <secret>`（兼容 GitLab `X-Gitlab-Token`）
    - 基于原始请求体字节的 HMAC-SHA256 签名：`X-Webhook-Signature`、`X-Hub-Signature-256`、`X-Signature-256`（兼容 `Sentry-Hook-Signature`），支持 `sha256=<hex>` 或裸 `<hex>`。
  - 内置 6 类 Payload 解析预设（默认 `auto` 自动识别，也可手动指定）：
    - **Sentry**：提取项目、标题、culprit、level（映射 `priority` 与 `meta.severity`）、URL 与事件 ID。
    - **Prometheus Alertmanager**：展开 `alerts[]` 数组，按 `fingerprint + status + startsAt` 生成确定性 `eventId`，将 `firing` / `resolved` 关联到同一 `thread.id`（按 `fingerprint`/`alertname`），并按 `severity` 映射 `high` / `urgent` 优先级。
    - **Grafana Alert**：解析 `ruleName`/`title`、`state`、`message`、`evalMatches` 与 `ruleUrl`。
    - **GitHub Webhook**：识别 `X-GitHub-Event` / `X-GitHub-Delivery` 与 Issue、PR、`workflow_run`、Push、Release 事件。
    - **GitLab Webhook**：识别 `X-Gitlab-Event` / `X-Gitlab-Event-UUID` 与 Issue、MR、Pipeline、Push、Note 事件。
    - **Generic JSON / 纯文本**：提取 `title`/`subject`、`text`/`message`/`body`、`eventId`/`id`、`threadId`、`sender`/`source`、`priority`/`severity`、`url`、`meta`。
- **出站投递（`on_outbox`）与纵深 SSRF 防护**：
  - 内置 7 种出站预设：
    - `generic_json`：发送结构化 JSON（配置 `outboundSecret` 时自动附带 `Authorization: Bearer`）。
    - `feishu_webhook`：飞书自定义机器人文本格式，配置 `outboundSecret` 时自动计算 `timestamp` + HMAC-SHA256 `sign`。
    - `wecom_webhook`：企业微信群机器人 Markdown 格式。
    - `dingtalk_webhook`：钉钉自定义机器人 Markdown 格式，配置 `outboundSecret` 时自动在 URL 查询参数附加 `timestamp` 与 URL 编码的 HMAC-SHA256 `sign`。
    - `slack_webhook`：Slack Incoming Webhook `{"text": ...}` 格式。
    - `bark`：Bark JSON 推送 `{"title": ..., "body": ...}`（支持 `Authorization: Bearer` 及 `/push` 下的 `device_key`）。
    - `ntfy`：纯文本 POST 并携带 `Title` 与 `Priority` 请求头（配置 `outboundSecret` 时附带 `Authorization: Bearer`）。
  - **连接时 IP 校验防 SSRF**：仅允许 `http`/`https`，禁止 URL 内嵌凭证与控制字符，禁止一切 3xx 重定向（`NoRedirectHandler`），通过自定义 `HTTPConnection` / `HTTPSConnection` 固定 DNS 解析并在建连后复核真实对端 IP（同时保留 HTTPS 的 TLS SNI `server_hostname` 与 macOS CA 兜底）。默认（`allowPrivateOutbound=false`）拦截回环（`127.0.0.0/8`、`::1`、`::ffff:127.0.0.0/104`）、未指定地址（`0.0.0.0/8`、`::`）、RFC1918 私网、CGNAT（`100.64.0.0/10`）、链路本地（`169.254.0.0/16`、`fe80::/10`）、ULA（`fc00::/7`）、组播及保留网段。
  - **分级出站错误（`OutboxError`）**：429 返回 `retryable` 并解析 `Retry-After`；5xx/408/网络超时返回 `retryable`；4xx/3xx/SSRF 拦截/未配置 `outboundUrl` 返回 `permanent`。
- **标准 MCP 服务器（`webhook`）**：
  - `webhook_status`（只读）：查看入站监听状态、路径、收发计数与出站配置标记（绝不泄露任何密钥或完整 URL 令牌）。
  - `webhook_send`（写操作）：向已配置的 `outboundUrl` 或显式指定 `url` 发送文本/JSON 消息（同样受 SSRF 与禁止重定向策略约束；覆写到其他 URL 时不携带已配置的 `outboundSecret` 或自定义请求头）。

## 配置项说明

### 常用配置

| 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `listenEnabled` | boolean | `true` | 是否开启本地入站 HTTP 监听 |
| `listenPort` | integer | `19880` | 入站监听端口（`1..=65535`） |
| `inboundSecret` | string (secret) | `""` | 可选入站鉴权密钥（Bearer / Token / HMAC-SHA256） |
| `outboundUrl` | string | `""` | 出站目标 Webhook URL |
| `outboundPreset` | enum | `generic_json` | `generic_json` / `feishu_webhook` / `wecom_webhook` / `dingtalk_webhook` / `slack_webhook` / `bark` / `ntfy` |

### 高级配置（`x-advanced`）

| 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `listenHost` | string | `127.0.0.1` | 入站监听地址 |
| `listenPath` | string | `/webhook` | 入站路径（必须以 `/` 开头） |
| `payloadPreset` | enum | `auto` | `auto` / `generic` / `sentry` / `alertmanager` / `grafana` / `github` / `gitlab` |
| `outboundSecret` | string (secret) | `""` | 出站签名密钥或 Bearer Token |
| `outboundHeadersJson` | string | `""` | 附加出站 HTTP 请求头（JSON 对象字符串，禁止 CR/LF） |
| `allowPrivateOutbound` | boolean | `false` | 是否允许出站访问私网 / 回环地址 |
| `maxBodyBytes` | integer | `1048576` | 入站最大请求体字节数（限制在 `4096..=4194304`） |

> 提示：`listenEnabled` 与 `outboundUrl` 至少配置一项。执行 `--check-config` 校验时，如端口正被当前运行中的连接器占用，不会误报失败。

## 快速测试

```bash
# 1. 发送一条 Generic JSON 入站事件（Bearer 鉴权）
curl -X POST http://127.0.0.1:19880/webhook \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer your-secret' \
  -d '{"title":"Deploy Finished","text":"api-server v2.4.0 deployed","severity":"info","threadId":"deploy-api"}'

# 2. 发送一条 HMAC-SHA256 签名的入站事件
BODY='{"title":"High Latency","text":"p99 > 800ms","severity":"critical"}'
SIG=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac 'your-secret' | awk '{print $NF}')
curl -X POST http://127.0.0.1:19880/webhook \
  -H 'Content-Type: application/json' \
  -H "X-Webhook-Signature: sha256=$SIG" \
  -d "$BODY"
```
