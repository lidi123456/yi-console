# 编写 Bot 外部连接器（YCP v1.0）

English: [Writing Bot External Connectors (YCP v1.0)](connectors.en.md)

Yi Console 使用语言无关的 **Yi Connector Protocol (YCP v1.0)** 连接各类外部应用（飞书机器人、个人飞书桥接、邮件、Slack、GitHub、企业内部系统、自定义脚本等）。

外部连接器**无需编译进 Yi Console**，也不受编程语言限制（Python / TypeScript / Go / Rust / 任意支持 WebSocket 或 Stdio 的语言均可），统一与本机守护进程 `yi-agentd` 双向通信。

- 协议规范与机器契约：[`protocol/ycp-v1/SPEC.md`](../protocol/ycp-v1/SPEC.md) · [`openrpc.json`](../protocol/ycp-v1/openrpc.json) · [`ycp-v1.schema.json`](../protocol/ycp-v1/schemas/ycp-v1.schema.json)
- 官方多语言 SDK 与开箱即用连接器：[`extensions/`](../extensions/README.md)

## 两种接入模式

| 模式 | 传输方式 | 适用场景 |
| --- | --- | --- |
| **独立模式（Standalone）** | 本机回环 WebSocket (`ws://127.0.0.1:19800/ycp/v1`) | 任意外部进程、常驻服务、跨语言脚本、开发调试 |
| **托管模式（Managed）** | Stdio JSON-RPC 2.0（每行一条 JSON） | 放在 `extensions/connectors/<id>/` 或 `~/.yi-console/extensions/connectors/<id>/` 下、带 `manifest.json` 的连接器，由 `yi-agentd` 自动拉起与守护 |

> 安全约束：本地 YCP WebSocket 网关仅监听 `127.0.0.1`，严格拒绝带浏览器 `Origin` 头的握手（返回 `403`），并在 10 秒内要求通过 `initialize` 校验 Token（`ycp_v1_<id>.<secret>`）。

## 核心能力与双向方法

连接器在 `initialize` 握手时声明能力（`capabilities`）与标准 MCP 服务（`mcpServers`），守护进程返回该连接器获授权绑定的 Bot 列表（`bindings`）及每个 Bot 的权限范围（`scopes`）。**YCP 协议本身不做工具调用桥接**——工具发现与执行直接走标准 MCP，并由 `yi-agentd` 通过 `yi_mcp`（`mcp_guide` / `mcp_call`）以渐进式披露方式挂载给 Bot 和 Task 会话：

| 方向 | 方法 | 用途 |
| --- | --- | --- |
| 连接器 → 守护进程 | `initialize` / `ping` / `status/report` | 鉴权、能力与 `mcpServers` 声明、心跳与健康状态上报 |
| 连接器 → 守护进程 | `notifications/mcp/list_changed` | 动态变更暴露的 MCP 服务（无需重启 AI 会话即可热更新） |
| 连接器 → 守护进程 | `inbox/push` | 批量推送标准化事件（按 `eventId` 幂等去重，支持指定或广播到已绑定 Bot） |
| 守护进程 → 连接器 | `notifications/outbox/deliver` | 实时下发发件箱消息（`reply` / `send` / `notify` / `confirm` / `update`） |
| 连接器 → 守护进程 | `outbox/pull` / `outbox/ack` / `outbox/nack` / `outbox/extend` | 租约制发件箱拉取、确认回执（回传 `externalMessageId`）与失败重试 |
| 连接器 → 守护进程 | `interactions/resolve` | 外部平台互动卡片按钮或文本指令触发的双向确认回执（后端严格校验 Owner 身份） |
| 守护进程 → 连接器 | `context/read` / `media/fetch` | 按需拉取历史会话上下文与附件媒体 |
| 连接器 → 守护进程 | `kv/get` / `kv/set` / `kv/delete` | 连接器专属持久化键值存储（游标、用户名缓存等） |

## 30 秒编写一个 Python 连接器

直接使用零依赖官方 SDK `extensions/sdks/python/yi_connector.py`（内置本机 Streamable HTTP 标准 MCP 服务，也可通过 `conn.expose_mcp_server(...)` 直接挂载外部现成 MCP Server 如 `@larksuiteoapi/lark-mcp`）：

```python
import asyncio
import sys
from yi_connector import YcpConnector

conn = YcpConnector(
    name="my-alert-bridge",
    version="1.0.0",
    capabilities=["inbox", "outbox", "mcp"],
    prompt_hint="Receives production alerts and sends summaries.",
)

@conn.on_outbox
async def handle_outbox(env):
    print("Send:", env["action"], env["payload"]["text"], file=sys.stderr)
    return f"msg_{env['outboxId']}"

@conn.mcp_tool("ping_upstream", "Check upstream status", read_only=True)
async def ping_upstream(args):
    return {"ok": True}

asyncio.run(conn.run())
```

1. 在 Yi Console 打开 **连接器 → 右上角「⋯」→ 自定义连接器**，绑定到你的 Bot 并复制一次性生成的 `YCP_TOKEN`（托管模式无需手动复制 Token）。
2. 运行：
   ```bash
   YCP_TOKEN="ycp_v1_..." python3 my_connector.py
   ```
3. 也可提供 `manifest.json` 放到 `~/.yi-console/extensions/connectors/<id>/`（或在连接器页面 **「⋯ → 从文件夹 / Git 安装扩展」** 一键安装），支持以下可选元数据字段：
   - `"category"`（`messaging` / `productivity` / `automation` / `developer` 或自定义分类名）
   - `"icon"`（内置图标键，或扩展目录内相对路径如 `"./icon.svg"` / `"./icon.png"`，≤ 64 KiB）
   - `"group"` / `"groupName"`（将同一应用的不同接入方式如企业机器人与个人桥接合并展示为一张卡片）
   - `"developerOnly": true`（仅在连接器「开发者模式」下展示，避免干扰普通用户）
   - `"setup"`（分步获取凭证引导 `steps`、`docsUrl`、`recommended`、`experimental`、`supportsOwnerClaim`）
   - 实现 `--check-config` CLI 参数（读取 `YCP_CONFIG_JSON` 并输出 `{"ok": true/false, "detail"/"error": "..."}`），用户点击「测试连接」即可当场校验凭证。

## 官方开箱连接器

- [`extensions/connectors/example-echo/`](../extensions/connectors/example-echo/README.md)：最小参考模板与测试工具。
- [`extensions/connectors/feishu-bot/`](../extensions/connectors/feishu-bot/README.md)：飞书 / Lark 开放平台长连接机器人（零外部依赖、支持富文本/附件、互动卡片双向确认、飞书工具）。
- [`extensions/connectors/feishu-personal/`](../extensions/connectors/feishu-personal/README.md)：个人飞书消息桥接器（回环 HTTP 接入、DM 防串任务、支持 `确认 #int_xxx` / `总是允许 #int_xxx` / `拒绝 #int_xxx` 文本确认）。

## 合规验证

使用零依赖协议合规测试套件直接验证本地网关或自定义连接器：

```bash
python3 protocol/ycp-v1/conformance/test_ycp.py --url ws://127.0.0.1:19800/ycp/v1 --token <TOKEN> --bot-id <BOT_ID>
```
