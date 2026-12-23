# Jira 连接器（`jira`）

English: [README.en.md](README.en.md)

基于 **YCP v1.0** 的零第三方依赖 Python 连接器，同时支持 **Jira Cloud（REST API v3）** 与 **Jira Server / Data Center（REST API v2）**。

## 核心能力

- **双模式上游兼容**：
  - **Jira Cloud (`cloud_basic`)**：使用 HTTP Basic（账号邮箱 + Atlassian API Token），严格调用 `POST /rest/api/3/search/jql` 与 `nextPageToken` 分页（不调用已下线的 `/rest/api/3/search`），并内置双向 ADF（Atlassian Document Format）与 Markdown/纯文本转换。
  - **Jira Server / Data Center (`server_pat`)**：使用 `Authorization: Bearer <PAT>`，调用 `POST /rest/api/2/search` 与 `startAt` 分页，支持自托管子路径（如 `https://jira.corp.local/jira`）和自定义 CA 证书束（`caBundlePath`）。
- **增量轮询与防环路**：
  - 首次启动记录当前工单基线快照，不泛洪历史工单。
  - 增量轮询自动按游标收窄 JQL（保留用户 `ORDER BY`），精准推送分配（`jira.issue.assigned`）、状态流转（`jira.issue.status_changed`）、评论（`jira.comment.created`）与通用更新（`jira.issue.updated`）事件。
  - 启动时查询 `/myself` 识别当前账号，自动过滤自身评论，避免 Bot 回复触发死循环。
  - 轮询游标与工单快照通过 LRU 严格裁剪在 32 KiB 以内后持久化到 YCP `kv`。
  - 自动映射 Jira 优先级（如 `Highest`/`Blocker`/`Critical` → `priority="high"`、`meta.severity="high"`），按 `jira:<ISSUE-KEY>` 隔离线程上下文。
- **AI 动态监听规则**：
  - 支持在对话中通过 `jira_get_watch_rules` / `jira_set_watch_rules` 查看或热更新监控项目（最多 20 个，支持 `replace` / `add_projects` / `remove_projects` / `reset`）、自定义 `jql` 以及 `watchComments` 开关。
  - 保存前自动逐一校验项目存在性并对最终拼接后的 `build_effective_jql` 执行试跑（`limit=1`），立即唤醒轮询协程；范围变更后下一次轮询仅对新增工单静默补打基线（不刷屏历史工单），同时保留已追踪工单的正常变更与评论推送。
- **出站评论与上下文读取**：
  - 支持通过 Outbox 向目标工单发表评论（Cloud 自动转为 ADF，Server 发送纯文本），正确区分 `429`/`5xx` 可重试错误（带 `Retry-After`）与 `401`/`403`/`404`/非法工单号的永久错误。
  - 实现 `context/read`，按页返回工单描述与评论记录。
- **内置标准 MCP 服务（`jira`，11 个零依赖工具）**：
  - 只读：`jira_search`（JQL 检索）、`jira_get_issue`（工单详情/ADF 自动转文本/近期评论）、`jira_get_transitions`（可用状态流转）、`jira_list_projects`（项目列表）、`jira_search_users`（Cloud v3 `query` / Server v2 `username` 用户检索）、`jira_get_watch_rules`（查看生效监听规则与桥接状态）。
  - 写入：`jira_set_watch_rules`（动态更新监听规则）、`jira_create_issue`（新建工单，Cloud 自动转 ADF 与 `accountId`，Server 发送纯文本与 `name`）、`jira_add_comment`（发表评论）、`jira_transition_issue`（状态流转）、`jira_update_issue`（更新白名单字段）。
- **可选上游 MCP 联邦融合（`mcpMode`）**：
  - `builtin`（默认）：仅使用内置 11 个零依赖工具，无需安装 `uvx` 或任何额外运行时。
  - `external`：保留稳定的内置 `jira` 服务，并在后台常驻拉起第三方 Stdio MCP（默认 `uvx --python <sys.executable> mcp-atlassian==0.24.10`，配合 `UV_PYTHON_PREFERENCE=only-system`，不注入 Confluence 环境变量故仅暴露 Jira 工具；若配置了 `caBundlePath` 自动设置 `MCP_ATLASSIAN_USE_SYSTEM_TRUSTSTORE=false` + `JIRA_SSL_VERIFY=true`），以独立服务名 `jira_ext` 挂载到 `/mcp/upstream`；支持 `externalMcpEnabledTools` 工具白名单裁剪、白名单环境变量隔离与 OS 级父亡子灭回收；`--check-config` 绝不执行 `externalMcpCommand`。

## 配置项说明

| 字段 | 必填 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `baseUrl` | 是 | - | Jira 站点根地址（非环回地址强制 `https://`，支持子路径） |
| `authMode` | 是 | `cloud_basic` | `cloud_basic`（Jira Cloud）或 `server_pat`（Jira Server/DC） |
| `apiToken` | 是 | - | Atlassian API Token（Cloud）或 Personal Access Token（Server/DC） |
| `email` | Cloud 必填 | - | Jira Cloud 账号邮箱（`cloud_basic` 模式下必填） |
| `projects` | 否 | - | 逗号分隔的项目 Key（如 `PROJ,OPS`） |
| `jql` | 高级 | `assignee = currentUser() OR watcher = currentUser() ORDER BY updated DESC` | 自定义轮询 JQL |
| `watchComments` | 高级 | `true` | 是否监听其他用户的工单新评论 |
| `pollIntervalSec` | 高级 | `45` | 轮询间隔秒数（范围 `15..3600`） |
| `maxIssuesPerPoll` | 高级 | `30` | 单次轮询拉取上限（范围 `1..100`） |
| `caBundlePath` | 高级 | - | 自托管私有证书 CA 束 PEM 文件路径 |
| `mcpMode` | 高级 | `builtin` | `builtin`（仅内置 11 工具）或 `external`（额外挂载常驻 `jira_ext` 上游 MCP） |
| `externalMcpCommand` | 高级 | `uvx` | `external` 模式可选可执行命令覆盖 |
| `externalMcpArgs` | 高级 | `--python <python> mcp-atlassian==0.24.10` | `external` 模式可选命令行参数字符串或 JSON 数组 |
| `externalMcpEnabledTools` | 高级 | - | 可选逗号分隔工具白名单（同时透传给 `ENABLED_TOOLS` 与桥接层过滤） |

## 快速接入

1. **Jira Cloud**：在 [Atlassian API Tokens](https://id.atlassian.com/manage-profile/security/api-tokens) 生成 API Token；**Jira Server / DC**：在个人资料 → Personal Access Tokens 中创建 PAT。
2. 在 Yi Console → **Connectors** 中选择 **Jira**，填写 `baseUrl`、`authMode`、`apiToken`（Cloud 需填 `email`），点击测试连接验证凭据。
3. 将连接器绑定至目标 Bot，即可接收工单事件、在工单中回复评论，并通过 `yi_mcp` 调用 `jira` 工具。
