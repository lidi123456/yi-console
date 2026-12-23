# Yi Connector Protocol (YCP) v1.0 规范

English: [Yi Connector Protocol (YCP) v1.0 Specification](SPEC.en.md)

Yi Connector Protocol（YCP）是 Yi Console 守护进程（`yi-agentd`）与外部应用连接器之间的**跨语言、传输无关、双向 JSON-RPC 2.0 标准协议**。任何语言（Python / TypeScript / Go / Rust / Java 等）编写的外部进程，无需集成或编译进 Yi Console，即可接入任意应用并同时服务一个或多个 Bot。

机器可读契约见 [`openrpc.json`](openrpc.json) 与 [`schemas/ycp-v1.schema.json`](schemas/ycp-v1.schema.json)。

## 1. 设计目标与参考标准

- **事件平面与工具平面解耦（零工具桥接）**：YCP 专注 MCP 不覆盖的事件收发、事务性发件箱与双向确认；应用工具直接以标准 **MCP Server**（本机 Streamable HTTP / Stdio）在 `initialize.mcpServers` 声明暴露，由 `yi-agentd` 通过 `yi_mcp` 渐进式披露网关（`mcp_guide` / `mcp_call`）按需向 AI CLI 暴露并接入 `ActionPolicy` 确认门控与热重载，完全复用社区现成 MCP 生态。
- **CloudEvents v1.0 对齐的收件箱信封**：统一表达 IM 消息、邮件、日历提醒、工单更新、监控告警、Webhook 等任意应用事件。
- **持久化发件箱（Transactional Outbox）**：租约（`leaseToken`）+ 幂等键（`idempotencyKey`）+ 精确回执（`ack` / `nack` / `extend`），断线重启不丢不重。
- **平台无关双向交互确认（Interactions）**：支持在外部应用（如飞书卡片）或桌面/手机 App 任一端确认，支持 `allow_once` / `allow_always` / `reject` / `option` / `reply`，并自动同步更新原卡片状态。

## 2. 传输方式（双传输同构）

| 传输 | 适用场景 | 帧格式 |
| :--- | :--- | :--- |
| **本机 WebSocket（独立进程）** | 用户自行启动的任意语言外部连接器，连接到 `ws://127.0.0.1:<port>/ycp/v1`（默认端口 `19800`，发现文件 `~/.yi-console/connector-gateway.json`） | 每个 Text Frame 为一个 JSON-RPC 2.0 对象；网关强制拒绝带浏览器 `Origin` 头的握手 |
| **托管 Stdio（子进程）** | 在桌面端配置的本地/仓库扩展连接器（带 `manifest.json`），由 `yi-agentd` 自动拉起并监督生命周期 | 每行（`\n` 分隔）为一个 JSON-RPC 2.0 对象；日志输出到 `stderr` |

托管模式下 `yi-agentd` 自动注入环境变量：`YCP_TRANSPORT=stdio`、`YCP_TOKEN`、`YCP_CONNECTOR_ID`、`YCP_DATA_DIR`、`YCP_GATEWAY_URL`、`YCP_CONFIG_JSON`。

`manifest.json` 中面向界面的基础文本字段（`name`、`groupName`、`description`、`setup.*` 及 `configSchema.properties.*.title/description`）保持纯字符串以兼容 JSON Schema 与旧版客户端；连接器可通过顶层 `i18n.<lang>` 与字段级 `configSchema.properties.*.x-i18n.<lang>`（`title`、`description`、`placeholder`）提供按 BCP 47 语言标签索引的多语言文案。

### 2.1 交互式认证会话（`authType: "qrcode" | "interactive"` 与 `setup.secondaryAuth`）

对于支持扫码登录、Device Code 或多步交互鉴权的托管连接器，可在 `manifest.json` 的 `setup.authType` 中声明 `"qrcode"` 或 `"interactive"`（或对凭据型连接器声明可选 `"secondaryAuth": { "mode": "oauth_device", "requiresFields": [...] }` 用于保存后的二级用户身份授权），并实现 `--auth`（及可选 `--revoke-uat`）命令行模式。守护进程通过 `connectors.auth`（`start` / `poll` / `submit` / `cancel` / `revoke`）托管单个短生命周期子进程：连接器向 `stdout` 逐行输出标准 JSON-Lines 事件（`qr`、`status`、`input_required`、`confirmed`、`expired`、`cancelled`、`error`），并从 `stdin` 读取用户提交的多步输入。认证成功后返回的 `configPatch` 仅保存在守护进程内存态 `authSessionId` 中（不下发明文给浏览器），在创建或更新连接器时由守护进程服务端原子合并；对于已保存连接器的 `secondaryAuth` 会话，确认后立即完成 Owner 归属补齐并向在线连接器推送 `notifications/auth/updated` 热刷新，不覆写已有配置。

## 3. 鉴权与多 Bot 识别

1. 连接建立后 **10 秒内**，连接器必须先发送 `initialize` 请求并携带桌面端签发的凭证 `token`（格式 `ycp_v1_<id>.<secret>`）。未认证前任何其他方法均返回 `-32008`（Unauthorized）。
2. `yi-agentd` 仅存储 `token` 的 SHA-256 哈希；轮换或吊销凭证后立即发送 `notifications/disconnect` 并关闭旧连接。
3. **多 Bot 识别与隔离（`bindings`）**：
   - 每个外部连接器在桌面端绑定 1 个或多个 Bot，每条绑定包含 `{ bindingId, botId, botName, enabled, scopes, meta }`。
   - `initialize` 响应返回完整 `bindings`；运行期修改绑定时，守护进程实时推送 `notifications/bindings/updated`。
   - **收件箱 `inbox/push`**：指定 `botId` 时仅投递给该已授权 Bot（未授权返回 `rejected`）；省略 `botId` 时广播给该连接器所有已绑定且启用的 Bot，由各 Bot 自身的 L1 规则引擎决定过滤与处理。
   - **发件箱 / 资源 / MCP 暴露**：守护进程下发的每一条出站或资源请求都携带 `bot: { id, name }` 与 `bindingMeta`；仅授予 `mcp:expose` 作用域的 Bot 及其 Task 会话才可见该连接器声明的 `mcpServers`。

## 4. 能力模型（Capabilities）

连接器在 `initialize` 时声明支持的能力子集：

- `inbox`：向 Bot 投递入站事件（`inbox/push`）
- `outbox`：消费出站消息（`notifications/outbox/deliver`、`outbox/pull`、`outbox/ack`、`outbox/nack`、`outbox/extend`）
- `outbox.interactive`：支持把 `action="confirm"` 渲染为平台原生交互卡片（未声明时守护进程自动降级为带操作指引的文本通知）
- `outbox.update`：支持 `action="update"` 更新已发消息/卡片状态
- `outbox.stream`：支持接收瞬态流式进展推送（`notifications/outbox/stream`）及授权 Owner 发起的流中止请求（`stream/abort`）
- `outbox.react`：支持接收瞬态消息表情开关通知（`notifications/outbox/react`，如处理中 `Typing` 表情）
- `interactions`：支持将外部渠道的人工确认回传给守护进程（`interactions/resolve`）
- `mcp`：通过 `initialize.mcpServers`（及运行期 `notifications/mcp/list_changed`）声明本机标准 MCP Server（`http` / `stdio`），可选附带 `source`（`builtin` / `external` / `native`）区分连接器内置工具与外部/原生上游 MCP；YCP 本身不桥接 `tools/call`，工具发现与调用直接走标准 MCP JSON-RPC，风险分级优先读取 MCP 标准 `annotations.readOnlyHint` / `destructiveHint`
- `resources.context`：按需分页读取会话历史（`context/read`）
- `resources.media`：按需获取图片/文件附件（`media/fetch`，本机可直接返回 `localPath` 或 `dataBase64`）

## 5. 收件箱、发件箱与确认闭环

### 5.1 收件箱（`inbox/push`）
- 单次支持 1~50 条事件，按 `(connectorId, botId, eventId)` 幂等去重。
- 关键语义字段：
  - `sender.role`：`owner`（Bot 主人本人）/ `user`（普通人）/ `bot`（告警/外部机器人）/ `system`。
  - `thread.channelType`：`dm` | `group` | `topic` | `email` | `ticket` | `webhook` | `system` | `doc` | `meeting`。
  - `thread.isThreadScoped`：`true` 表示独立话题/回复串（后续消息自动跟进正在处理该话题的 Task）；`false` 表示普通私聊或大群流（由 Bot 判断归属，避免多任务串线）。
- 守护进程同步执行 L1 确定性规则引擎，逐条返回 `accepted` / `duplicate` / `filtered` / `held` / `rejected` 及 `matchedRuleId`。

### 5.2 发件箱（Outbox Lease & Ack）
- 所有外发消息先持久化到 SQLite，附带不变的 `idempotencyKey`。
- 连接器在线时守护进程通过 `notifications/outbox/deliver` 实时推送；连接器重启或刚连上时调用 `outbox/pull` 补拉待发项。
- 消费完毕必须调用 `outbox/ack`（建议回传平台生成的 `externalMessageId`）或 `outbox/nack`：
  - `retryable`：网络抖动/限流（可带 `retryAfterSec`），守护进程按退避重试；
  - `gone`：会话已解散/消息已撤回，永久终止不重试；
  - `permanent`：权限或参数错误，标记失败供桌面端人工重试。
- 若租约过期仍未回执，守护进程定时任务自动回收租约并重新派发。

### 5.3 交互确认（`interactions/resolve`）
- 当动作命中 `confirm` 策略或任务需要人工决策时，守护进程生成唯一 `interactionId`，同时在 App 渲染确认卡并向通知渠道派发 `action="confirm"`。
- 外部应用将用户点击或回复通过 `interactions/resolve` 回传；守护进程校验 `actor` 身份属于该 Bot 的授权 Owner 后原子落库，立即恢复执行，并自动下发一条 `action="update"` 更新外部原卡片为已处理状态。

## 6. 一致性验证

仓库提供自动化协议校验脚本 [`conformance/test_ycp.py`](conformance/test_ycp.py)，可用于验证 `yi-agentd` 网关以及任意语言编写的自定义连接器是否符合 YCP v1.0 规范。
