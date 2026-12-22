# GitLab 连接器（`gitlab`）

English: [GitLab Connector (`gitlab`)](README.en.md)

基于 **YCP v1.0** 的零第三方依赖 Python 官方连接器，同时支持 **GitLab Cloud（`https://gitlab.com`）** 与 **自托管 GitLab 实例**（含子路径部署，如 `https://git.corp.local/gitlab`，以及企业私有 CA 证书）。

## 核心功能

- **增量防 N+1 轮询**：
  - **待办事项（Todos）**：轮询 `/api/v4/todos?state=pending`，支持 `ETag` / `If-None-Match`（无变更时 `304` 零开销），默认标记 `addressed: true`。
  - **MR / Issue 评论**：先按 `updated_after` 增量拉取近期更新的 MR / Issue，仅对变更条目拉取 `/notes`，避免全量 N+1 请求；自动过滤系统动态与当前 Token 账号自身评论（防止 Bot 回复形成死循环），并保留 `discussion_id` 以便精准回复讨论串。
  - **失败流水线（Pipelines）**：轮询 `status=failed` 的新增流水线并附带失败 Job 列表，以 `priority: "high"` 与 `meta.severity: "high"` 推送告警。
  - **有界持久化状态**：游标、去重集合与 ETag 持久化在 YCP `kv` 中，通过 LRU 严格裁剪在 32 KiB 以内（远低于 YCP 64 KiB 上限）；首次启动建立基线，不刷屏历史记录。
- **严格线程隔离与出站回复**：
  - 线程 ID 格式：`gitlab:<project_enc>:mr:<iid>`、`gitlab:<project_enc>:issue:<iid>`、`gitlab:<project_enc>:pipeline:<pid>`（全部 `isThreadScoped: true`，多级子群组路径如 `org/sub/repo` 严格 URL 编码）。
  - 支持直接将 Bot 回复写回 MR 评论、MR 讨论串（`discussion_id` / `replyToId`）、Issue 评论或 Commit 评论，并准确区分永久错误（401/403/404）与可重试错误（429 + `Retry-After` / 5xx / 网络异常）。
- **上下文回溯（`context/read`）**：按线程 ID 分页读取 MR / Issue 描述及历史评论。
- **标准 MCP 工具（`gitlab`）**：
  - 只读：`gitlab_list_projects`、`gitlab_list_mrs`、`gitlab_get_mr`（含安全截断 Diff 摘要）、`gitlab_get_issue`、`gitlab_get_pipeline_jobs`
  - 写入：`gitlab_post_comment`、`gitlab_create_mr`
- **安全加固**：
  - 禁用所有 3xx HTTP 重定向，防止 `PRIVATE-TOKEN` 在跳转时泄露。
  - 远程地址强制 `https://`（仅本地回环 `127.0.0.1` / `localhost` / `::1` 允许 `http://` 用于本地测试），拒绝携带凭据或查询参数的 URL。
  - 日志与错误信息自动脱敏 Token 及 URL 查询参数；完整遵守 `429` + `Retry-After` 退避。

## 配置指南

1. 在 GitLab（云端 `https://gitlab.com/-/user_settings/personal_access_tokens` 或自托管实例）中创建 Personal / Project / Group Access Token，授予 `api` 权限（若仅需只读监控可授予 `read_api`）。
2. 在 Yi Console → **连接器（Connectors）** 中选择 **GitLab**，填写：
   - **GitLab Base URL**：默认 `https://gitlab.com`，自托管可填 `https://git.corp.local` 或 `https://git.corp.local/gitlab`。
   - **Access Token**：填入上述访问令牌。
   - **Projects（可选）**：以逗号分隔的项目路径（如 `org/team/repo`）或数字项目 ID；留空时仅监控个人 Todos。
3. 可按需在 **高级设置** 中调整 `watchTodos`、`watchComments`、`watchPipelines`、`pollIntervalSec`（10–3600 秒）、`maxItemsPerPoll`（1–100）以及私有根证书 `caBundlePath`，点击 **测试连接**（内部执行 `--check-config`）验证 Token 与项目可访问性后绑定至 Bot。

## 本地验证与测试

```bash
# 验证配置（示例）
YCP_CONFIG_JSON='{"baseUrl":"https://gitlab.com","token":"glpat-...","projects":"org/sub/repo"}' \
  python3 extensions/connectors/gitlab/main.py --check-config

# 运行完整单元测试与本地 Mock GitLab E2E 测试
python3 -m unittest -v extensions/tests/test_gitlab.py
```
