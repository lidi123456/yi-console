# 接入新的 AI Agent

English: [Adding a new AI Agent](adding-a-tool.en.md)

这份文档说明接入一个新的 AI Agent（比如 Gemini CLI、OpenCode 或自定义 ACP Agent）时要做哪些事，才能和现有的 Claude Code、Codex、Cursor、Kiro、Qoder、CodeBuddy、Antigravity、OpenCode、Pi 用起来一样。

主引擎采用 **`AiAgent` 接口 + 能力声明（`AgentCapabilities` / `AgentAuthSchema`）+ `AgentRegistry`** 架构：后端 `hub/`、`server.rs` 和共享 ACP 运行时不再按具体 Agent 做 `match` 特判，前端也直接消费守护进程下发的 `HelloResult.agents` 能力与鉴权表单声明。Agent 本身不支持的能力只需在 `capabilities()` 里如实声明即可，界面会自动隐藏入口或给出明确提示。最后的验收清单逐条过一遍。

## 0. 先确定接入方式

| Agent 提供的接口 | 做法 | 参考 |
|---|---|---|
| 任意标准 ACP CLI（无需写 Rust 代码） | 直接在「主机设置 → 自定义 ACP Agent」中通过 `acp:<slug>` 配置接入 | `acpPresets.ts`、`agents/custom_acp/` |
| 内置 ACP（Agent Client Protocol，`xxx acp` / `xxx --acp`） | **首选**。在 `crates/yi-agentd/src/agents/<name>/` 实现 `AiAgent`，并在 `crates/yi-agentd/src/agents/<name>/dialect.rs` 实现 `AcpDialect` 复用 `adapters/acp/{mod.rs,dispatch.rs}`（不要再往 `adapters/acp/` 加具体 Agent） | `agents/codebuddy/dialect.rs`（及既有的 `adapters/acp/{cursor,kiro,qoder,antigravity,opencode}.rs`） |
| 自己的结构化协议（stream-json、JSON-RPC app-server 等） | 在 `crates/yi-agentd/src/agents/<name>/adapter.rs` 实现独立适配器并实现 `AiAgent` | `agents/claude/`、`agents/codex/`、`agents/pi/` |
| 只有交互界面 | 仅声明支持终端模式（实现 `AgentTerminal`） | `adapters/pty.rs` |

同一个内置 Agent 通常两种模式都要做：**对话模式**（结构化，Yi Console 自己画界面）和**终端模式**（在 tmux / 伪终端里跑它自己的界面）。两种模式要能**接着同一个会话**互相切换。

## 1. 基础登记（必做）

| 内容 | 位置 |
|---|---|
| 垂直实现目录：声明 `pub(crate) const ID: &str` 与 `BINARY_NAMES: &[&str]`，实现 `AiAgent`（`id`、`display_name`、`capabilities()`、`detect_info()`、`start_structured()`、经 `tools::resolve_agent_binary` 实现 `resolve_program()`、`native_memory_sources()`、`forget_probes()`、`pre_send_check()`、`native_statusline()` 等）及按需实现可选子 Trait（`AgentModelPolicy` / `AgentTerminal` / `agents/<name>/history.rs` 中的 `AgentHistory` / `probe.rs` 中的 `AgentProbe` / `accounts.rs` 中的 `AgentAccountDriver`（含 `auth_schema()`）/ `provider_auth.rs` 中的 `AgentProviderAuth` / `AgentSkills` / `stats.rs` 中的 `AgentStatsSource` / `AgentSubagentLog`），并在 `AgentRegistry::new(...)` 中注册一行 | `crates/yi-agentd/src/agents/<name>/`、`crates/yi-agentd/src/agents/mod.rs` |
| **严禁修改冻结的 v1 协议层**：`ToolKind`（`crates/proto/src/lib.rs`）、`crates/proto/src/agent.rs` 和 `crates/client/src/compat.rs` 仅用于冻结的 v1 历史兼容。新增内置 Agent 走开放 `AgentId` 字符串（`legacy_tool_kind() -> None`），零改动协议层即可端到端工作 | _（无需修改）_ |
| ACP 方言（启动参数、`probe_args()`、环境变量、超时、后台轮询、插话与 JSON-RPC 钩子） | `crates/yi-agentd/src/agents/<name>/dialect.rs`（实现 `AcpDialect`，**不要**再往 `adapters/acp/` 加具体 Agent） |
| 可选的前端离线回退能力（连上 v2 守护进程后会被 `hello.agents` 及 `AgentInfo.displayName`/`color` 自动覆盖；严禁扩充冻结的 v1 `ToolKind` 与 `TOOL_LABEL`） | `app/src/types.ts`（`OFFLINE_BUILTIN_CAPS`） |
| **官方品牌徽标与主题配色（必做）**：所有内置 Agent 必须使用其官方 SVG Logo（优先取自 MIT 协议的 `@lobehub/icons` 或官方矢量资产，在 24×24 圆角 `TILE` 中居中绘制），**不要**退化成纯字母首字母头像（首字母兜底仅用于自定义 ACP 或未知 Agent）；同步在 `tokens.css` 补充 `--c-<id>` 配色变量并与后端 `AgentInfo.color` 对齐 | `app/src/components/Icon.tsx` 的 `ToolBadge`、`app/src/styles/tokens.css` |
| 若有 Agent 专属文案则补充中英文 key（保持既有 `errors.json` key 和 `{{tool}}` 占位符不变） | `app/src/locales/{zh,en}/*.json`（跑 `npm run i18n:check` 校验） |

> 权限模式、终端/思考等级/历史离线读取/账号/多 Provider 鉴权/额度/用量说明/版本升级/原生记忆路径等能力均由 `AiAgent` 声明并通过 `hello.agents` 下发，**无需**修改 `crates/proto/`、`crates/client/src/compat.rs`、`hub/`、`adapters/acp/{mod.rs,dispatch.rs,dialect.rs}`、`tools.rs`、`history.rs`、`skills.rs`、`mcp.rs`、`memory/store.rs`、`review_service.rs`、`crates/bots/src/backend.rs` 或前端业务组件（`AccountManagerModal`、`McpSettingsCard`、`SettingsView`、`HostToolsSection`、`HistoryView`、`ContinueCliModal`、`SubagentTab`、`StatsView`、`perm.ts`、`chat.css`）——上述全部受词边界静态架构守卫单测保护。

## 2. 对话模式（适配器）

适配器是一个 tokio 任务，独占工具子进程：从 `rx` 收 `AdapterCmd`，把工具的输出翻译成统一事件交给 `Emitter`。**不要直接写库**，所有事件都经 `Emitter` 落库、广播。

### 2.1 要处理的命令（`AdapterCmd`，定义在 `adapters/mod.rs`）

| 命令 | 要求 |
|---|---|
| `Send(Prompt)` | 发一轮用户消息。带图片时：工具支持就内联（ACP 看 `promptCapabilities.image`），不支持就给出明确的错误 |
| `Interrupt` | 中断当前回合（ACP 是 `session/cancel`），之后必须发 `TurnEnd` |
| `SetModel` | 切换模型，下一轮生效（ACP 是 `session/set_model`）。失败时发 `Error`，别让界面卡在「切换中」 |
| `SetPermissionMode` | 尽量在运行中切换（ACP 是 `session/set_mode`）。做不到的在 `capabilities().bypass_restart` 声明重启策略（`OnEnter` / `OnToggle`），由 hub 自动重启进程 |
| `SetEffort` | 思考等级。在 `capabilities().effort = true` 声明支持即可，`Hub::set_effort` 按能力自动放行，无需修改 hub 分支 |
| `Permission` | 回答审批或提问（见 2.4） |
| `StopTask` | 停止后台任务（只在工具有后台任务时实现） |
| `Kill` | 结束进程，不要再发后续事件 |

### 2.2 要发出的事件和状态（`Emitter`，定义在 `hub/emit.rs`）

| 方法 / 事件 | 什么时候发 |
|---|---|
| `external_id(id)` | 工具的会话 id 一拿到就发（ACP 是 `session/new` / `session/load` 的结果）。它是续会话、切换模式、导入历史的根本，必须有 |
| `status(...)` | starting → idle / running / waiting_permission / error |
| `EventBody::UserMessage` | 由 hub 发，适配器不要重复发。只有回放历史时，适配器把工具回放的用户消息转成它 |
| `AssistantDelta` / `ThinkingDelta` | 流式文字（临时事件，seq 为 0，不落库） |
| `AssistantText` / `Thinking` | 一段文字结束时发完整内容，以它为准 |
| `ToolCall` / `ToolResult` | 工具调用和结果。`name` 用工具原本的名字（ACP 从 `_meta.<工具>.toolName` 取，见 `meta_tool_name`），`input` 尽量保留原始参数，前端靠它们显示摘要 |
| `PermissionRequest` / `PermissionResolved` | 审批（见 2.4） |
| `Plan` | 任务清单（见 2.6） |
| `TurnEnd` | **每一轮都必须发**，包括出错、被中断的回合。排队消息、换审批模式重启都靠它触发（`after_turn`） |
| `Usage` / `context(%)` | token、费用 / 积分、上下文占比，能拿到就报（见第 6 节） |
| `models(list)` / `model(id)` | 可选模型和当前模型 |
| `commands(list)` | 斜杠命令和 Skill 列表（ACP 是 `available_commands_update`；能区分 Skill 时标上 `kind: "skill"`、`scope`、`displayName`，见 2.7） |
| `permission_mode(mode)` | 工具自己换了审批模式（比如规划完退出 plan）。认不出的模式也照原样报 |
| `Compact` | 上下文压缩开始、完成、失败（见 2.7） |
| `Error` / `System` | 错误和系统提示。错误信息要让人看得懂（见 2.8） |
| `title_if_empty` | 工具给了会话标题就报 |
| `exited(msg)` | 进程退出，异常退出要带原因 |

### 2.3 续会话和回放历史

- **`StartSpec.resume` 有值时接着已有会话**（ACP 是 `session/load`）。
- **`StartSpec.replay` 为 true 时，把工具回放的历史记进事件日志**（从工具历史导入的会话）；为 false 时回放的内容全部丢掉，不然会重复。
- **`replay_skip`**：从终端模式切回对话模式时，只记跳过前 N 条用户消息之后的内容。参考 `adapters/acp/mod.rs` 和 `dispatch.rs` 里 `replay_users` 的计数。
- **工具里找不到这个会话时**（会话建了没说话就退出，工具没存），改成新开，不要报错卡住。参考 `is_missing_session`。
- **会话被别的进程占着时**，说清楚是谁占着。参考 Kiro 的 `kiro_lock_holder`。
- **能离线读工具的会话文件**（Claude、Codex、Qoder、OpenCode、Pi）就在 `capabilities().history.local_readable = true` 声明，并实现 `AgentHistory::read_offline`（以及按需实现 `read_limited`）；hub 会自动在建会话时离线导入，无需修改 `hub/` 分支。

### 2.4 审批和提问

- 审批模式统一为 `default / acceptEdits / auto / plan / bypass`，只开放 Agent 真正支持的：在 `AiAgent::capabilities()` 的 `permission_modes`（分别列出 chat 与 terminal）中声明，前端 `app/src/perm.ts` 自动按 `AgentCapabilities.permissionModes` 渲染（离线默认与 v1 兼容表分别在 `app/src/types.ts` 和 `crates/client/src/compat.rs` 同步）。
- 审批请求转成 `PermissionRequest`，选项保留工具给的 id。自动放行时，优先选「只允许这一次」，不要选会改变工具自身模式的选项（Qoder 的「本会话都允许」会把它自己切到 acceptEdits）。
- 工具向用户提问时，走同一条路：`PermissionRequest` 带 `questions`，选项固定为 `answer` / `skip`。参考 Claude 的 AskUserQuestion 和 Cursor 的 `cursor/ask_question`。工具没有提问机制、只在正文里问的（Kiro），可以在前端识别后给出可点选的卡片（`ChatView.tsx`）。

### 2.5 回复中继续发消息

`session.send` 带 `queue: true`：
- Agent 支持插话（Claude 写 stdin，Codex `turn/steer`，ACP 方言实现 `AcpDialect::supports_mid_turn_steer` / `send_mid_turn_steer`）时，在 `capabilities().mid_turn_steer`（`SteerCapability`）中声明支持及约束（`allow_slash`、`allow_images`、`allow_while_waiting_perm`），hub 与前端会自动启用插话，无需改动 `hub/`。
- 不支持的保持默认 `SteerCapability::default()` 即可，hub 会排队，回合结束后再发。

### 2.6 任务清单

工具有 todo / plan 时：
- 标准形式（ACP `plan`、Codex `turn/plan/updated`）在适配器里转成 `EventBody::Plan`。
- 通过工具调用维护的（Kiro `todo_list`、Claude `TaskCreate` / `TaskUpdate`），在 `app/src/plan.ts` 的 `PlanTracker` 里解析，并把工具名加进 `PLAN_TOOLS`（这些调用本身就不在时间线显示了）。

### 2.7 斜杠命令、Skills、/clear、/compact

- **统一 `/` 交互**：所有工具的内置/项目/用户 Skill 统一在输入框的 `/` 弹层里呈现（带「技能」独立分组，`kind: "skill"`），选中后插入 `/<skill-name> `，不让用户在界面上区分 `$` / `@` / `/` 前缀。
- **上报与分类**：
  - 优先从工具协议里取命令与 Skill 列表（ACP 走 `available_commands_update`；若带 `_meta.type == "skill"` 则直接解析 `kind` 与 `scope`，参考 CodeBuddy；若靠描述尾标或独立 RPC 上报，则分别参考 Cursor、Codex 的 `skills/list`、`skills/changed`）。
  - 工具协议未合并 Skill（如 Kiro 用私有通知 `_kiro.dev/commands/available` 仅下发命令）或冷会话未启动时，在 `agents/<name>/mod.rs` 实现 `AgentSkills`（复用 `crates/yi-agentd/src/skills.rs` 的扫描与分类原语）：一方面为未启动的冷会话提供零延迟 Skill 列表兜底，另一方面辅助把协议列表里同名的项归类到「技能」分组（`classify_commands`）。
- **命令缓存隔离**：`Hub::tool_commands`（`command_cache_key`）按 `(agent_id, cwd, scope)` 维度缓存，避免不同仓库、账号或自定义 ACP 实例间的 Skill 列表互相串话；有独立 `skills/list` 接口的 Agent 可在 `AgentProbe` 中实现 `has_cold_commands_probe` / `probe_cold_commands` 按需探测冷会话（参考 Codex）。
- **隔离账号下保留宿主机 Skills**：若 Agent 支持多账号并重写配置目录环境变量（如 `CODEX_HOME`、`CLAUDE_CONFIG_DIR`、`QODER_CONFIG_DIR`），必须保留宿主机个人 Skill：要么通过协议挂载额外目录（Codex `skills/extraRoots/set`），要么在 `agents/<name>/accounts.rs` 准备隔离配置目录时调用 `accounts.rs` 的 `sync_host_skill_links` / `unlink_dir_link` 安全链接并在删除账号前解除链接。
- **发送语义区分控制命令与 Skill**：
  - 控制类斜杠命令（`/clear`、`/compact`、`/review`、`/init` 等）跳过 Git 检查点与临时 worktree 自动重命名，也不走 Bot 路由（`bots.send`）。
  - 用户调用 `/<skill>` 应视为正常任务回合：在 `deliver.rs`（`is_skill_invocation`）里识别后保留 Git 检查点与临时 worktree 自动重命名；原生依赖 `/` 位于首字符的 Agent 在 `capabilities().slash_commands.skill_at_zero = true` 声明，会推迟 `pending_handoff` 与 Bot 同步块（`Composer.tsx`、`bots::send_owner_message`）以保持 `/` 处于消息第 0 个字符；自带其它触发符的 Agent（如 Codex）设为 `false`，允许 `/<skill>` 走 `bots.send` 携带同步块，并在适配器里跳过前缀标签（`handoff_body_start`）后透明改写为 `$<skill>` + `UserInput::Skill`。
- `/clear` 由 hub 统一处理（清空事件、`external_id` 置空、下次新开），适配器不用管。
- `/compact` 等同发一条 `/compact` 消息。工具不认 `/` 命令的，要在适配器里转成对应的接口（参考 `agents/codex/adapter.rs` 的 `start_turn`）。有压缩事件的转成 `EventBody::Compact`；是否隐藏用户气泡或允许空闲压缩通过 `capabilities().compact` 声明，并在 `docs/internals/tools.md` 里注明。

### 2.8 错误提示

- 没登录：在 `AcpDialect::login_command` / `format_auth_error`（或 `AgentInfo.login_hint`）给出这台机器上该执行的登录命令。
- 工具不是用 JSON-RPC error 报失败的（CodeBuddy 用 `stopReason: refusal` + `_meta`），在对应 `AcpDialect` 中专门取出错误信息（参考 `CodebuddyDialect` 的 `meta_error`）。
- 只给 "Internal error" 这类信息时，尽量查出真实原因（占用、找不到会话、版本过旧）。
- 守护进程的运行时日志与回退文案一律使用英文；面向用户的错误和系统提示携带结构化 `key` + `params`（`ErrorDetail` / `EventBody`），由前端通过 `app/src/locales/{en,zh}/errors.json` 映射为中英文文案。

### 2.9 回复里的图片

对话模式要告诉模型「回复里用 Markdown 图片引用主机上的绝对路径，客户端会显示」：
- 内容是 `adapters::IMAGE_HINT`。
- 工具有系统提示词入口的就传进去：Claude 用 `--append-system-prompt`，Codex 用 `developerInstructions`。
- 没有入口的，目前不加，并在 `docs/internals/tools.md` 里注明。

## 3. 终端模式

| 内容 | 位置 / 说明 |
|---|---|
| 交互界面的启动参数与模式开关：在 `agents/<name>/mod.rs` 实现 `AgentTerminal`（`interactive_args`、`pins_session_id` 等），并在 `capabilities().terminal = true` 声明 | `agents/<name>/mod.rs`、`adapters/pty.rs` |
| 能不能第一次启动就指定会话 id（Claude、Qoder、CodeBuddy 的 `--session-id`）：在 `AgentTerminal::pins_session_id()` 返回 `true` 并实现 `AgentHistory::session_exists` | `agents/<name>/mod.rs` |
| 不能指定 id 的，hub 通过 `Hub::guess_terminal_session` 经 `AgentHistory::list_history` 自动从同目录找本会话创建后用过且未被占用的最新会话 | `hub/terminal.rs`（无需新增特判） |
| 对话 / 终端两种模式的会话存储不是同一份时，在 `AgentHistory::on_mode_switch` 中完成搬运（参考 Cursor 的 `cursor_handoff`） | `agents/<name>/mod.rs` |
| 退出后还被工具的后台服务占着、对话模式接不上的，在 `AiAgent::prepare_launch` 中补充参数（参考 Codex 的 `--no-daemon`） | `agents/<name>/mod.rs` |
| 「在终端里继续」复制的命令 | `capabilities().resume_cli_template`（如 `"claude --resume {id}"`） |
| 终端模式下的审批模式 | 同 2.4，`capabilities().permission_modes.terminal` |

## 4. 历史会话

| 内容 | 位置 |
|---|---|
| 列出历史会话（标题、目录、时间、id）：在 `agents/<name>/history.rs` 实现 `AgentHistory::list_history` 并在 `capabilities().history` 中声明 `supported` / `local_listable` / `local_readable` | `agents/<name>/history.rs`（格式级 JSONL 公共原语在 `agents/common/projects_jsonl.rs`，通用编排在 `history.rs`） |
| 读出完整对话（能离线读的话），用于导入和查看 | `AgentHistory::read_offline` / `read_limited`（参考 Claude、Codex、OpenCode、Pi） |
| 会话记录文件的路径，「换个工具继续」要用 | `AgentHistory::session_file` |
| 会话记录格式说明，给接手的工具看 | `capabilities().handoff_format_hint_key`（由 `app/src/handoff.ts` 读取对应 i18n 文案） |
| 导入后的会话第一次加载失败（被占用、没登录），恢复时重新回放 | `Hub::needs_history_replay` 按 `AgentHistory::needs_replay_when_empty` 自动判断，无需改 hub |

## 5. 模型、账号和额度

- **模型列表（`agents/<name>/probe.rs` + `crates/yi-agentd/src/probe.rs`）**：实现 `AgentProbe`（ACP Agent 可复用 `AcpProbeDialect`）。临时起一次进程（工作目录 `<base>/probe`）询问模型列表，探测时建的空会话若会进历史需删掉（如 Qoder / OpenCode 用 `session/delete`，Kiro 用 `_kiro/session/delete`）。模型列表清洗与推理等级规则可按需实现 `AgentModelPolicy`。
- **多账号与多 Provider 鉴权（`agents/<name>/accounts.rs` / `provider_auth.rs`）**：按需实现 `AgentAccountDriver`（含 `auth_schema()`、`keyring_spec()`、`host_auth_paths()`、`resolve_launch()`、`login_command()` 等）或 `AgentProviderAuth`，并在 `capabilities().auth_mode` 声明 `accounts` / `providerAuth`，共享底座 `accounts.rs` / `account_login.rs` / `provider_auth.rs` / `keyring.rs` 与前端弹窗自动适配。
- **账号额度**：在 `agents/<name>/probe.rs` 实现 `AgentProbe::probe_quota_raw` 并在 `capabilities().quota = true` 声明即可（若基于 ChatGPT OAuth Wham 协议可复用 `agents/common/chatgpt_wham.rs`）；`probe::quotas_for_registry`、`StatsView.tsx`、`UsageDialog.tsx`、`StatusLine.tsx` 和 `AccountManagerModal.tsx` 均按能力自动启用，无需硬编码工具列表。

## 6. 用量统计（`agents/<name>/stats.rs` + `crates/yi-agentd/src/stats.rs`）

- 工具在本地日志里记了每次请求的 token / 费用（Claude、Codex、Antigravity、Qoder、CodeBuddy、OpenCode、Pi），则在 `agents/<name>/stats.rs` 实现 `AgentStatsSource` 复用 `stats.rs` 的文件缓存与聚合引擎，并按需声明 `capabilities().session_usage_mode`（`tokens` / `credits` / `none`）。这样直接在终端里用的也算在内，同时该 Agent 的 `usage_log` 只取日志里没有的部分，避免重复计算。
- 没有日志的，用适配器报的 `Usage` 事件（只统计 Yi Console 里的会话），并在 `docs/internals/tools.md` 中说明统计口径。
- 上下文占比：ACP 标准的 `usage_update`，或者工具私有的位置（Qoder 的 `context_usage_ratio`、Cursor 的 `store.db`）。

## 7. 对话区显示兼容（在后端规范化，严禁侵入 `ChatView.tsx`）

- **不要往 `app/src/components/ChatView.tsx` 新增具体 Agent 的分支或工具名映射表**。
- **ACP Agent**：`adapters/acp/dispatch.rs` 会自动回退到标准 ACP `kind` 字段（`execute` / `edit` / `read` / `search` / `fetch` 等），并把 ACP `diff` 块直接转为 `FileDiff`。各家私有的命令/输出包装格式在各自 `AcpDialect` 的 `format_command_text`、`format_raw_output_text`、`on_tool_call_done` 钩子中解包。
- **独立适配器**：在发出 `EventBody::ToolCall` / `EventBody::ToolResult` 前自行将工具名规范化为统一名称（`Bash` / `Read` / `Update` / `Write` / `Grep` / `Glob` / `WebFetch` 等），并抽离命令 stdout/stderr/退出码。
- 未识别的工具会自动展示原名并以「输出前 3 行」兜底。

## 8. 文档和测试

- `docs/internals/tools.md`：写一条这个工具的特殊之处（接入方式、会话文件位置、和其他工具不一样的地方），以及不支持的功能。
- 单元测试：协议解析、错误识别、历史文件解析，用真实输出截取的样例写成测试（参考 `adapters/acp/tests.rs`）。
- 端到端测试在隔离环境里做（`YI_CONSOLE_HOME=<临时目录>`），不要动 `~/.yi-console`。

## 9. 验收清单

对话模式：
- [ ] 新建会话，发消息，流式显示文字和思考，回合正常结束
- [ ] 工具调用在时间线里显示成统一的名字和摘要，改文件能看到 diff
- [ ] 发图片：能用或者提示不支持
- [ ] 中断：能停下来，状态回到空闲
- [ ] 回复中继续发消息：插话或排队，都不丢消息
- [ ] 审批：各审批模式表现正确，界面只列出支持的模式；运行中切换审批模式有效
- [ ] 提问（如果工具有）：能回答、能跳过
- [ ] 切换模型生效；模型列表能在新建会话时取到
- [ ] 斜杠命令出现在菜单里；`/clear`、`/compact` 正常
- [ ] Skills 统一在 `/` 菜单「技能」分组展示（含冷会话与隔离多账号），发送 `/<skill>` 能正确执行且保留 Git 检查点与 Bot 路由
- [ ] 任务清单显示在时间线和输入框上方
- [ ] 用量、上下文占比显示（拿不到的不显示，不显示错的）
- [ ] 结束进程后再发消息，自动接着原会话；闲置释放后也能接上
- [ ] 没登录、找不到会话、会话被占用时，提示看得懂

终端模式：
- [ ] 新开、关掉后重开，接着同一个会话
- [ ] 对话 → 终端 → 对话来回切换，对话内容不丢、不重复
- [ ] 守护进程重启后，终端会话还能接上（tmux）

历史和其他：
- [ ] 历史页能列出、能查看、能接着做（包括第一次加载失败后再恢复）
- [ ] 「换个工具继续」能把这个工具的记录交给别的工具，也能接别的工具的
- [ ] 用量页、额度显示正确，说明文字写清楚统计口径
- [ ] 已接入该 Agent 自己的官方 SVG 品牌 Logo（非字母兜底头像），且徽标与配色在亮色和暗色下都正常；中英文界面都正常
- [ ] Windows、Linux、macOS 上都能找到可执行文件
- [ ] `docs/internals/tools.md` 已更新
