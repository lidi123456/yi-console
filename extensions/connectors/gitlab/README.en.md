# GitLab Connector (`gitlab`)

中文：[GitLab 连接器（`gitlab`）](README.md)

Zero-dependency Python official connector implementing **YCP v1.0** for both **GitLab Cloud (`https://gitlab.com`)** and **Self-Hosted GitLab instances** (including sub-path deployments such as `https://git.corp.local/gitlab` and private CA bundles).

## Features

- **Anti-N+1 Incremental Polling**:
  - **Todos (`watchTodos`)**: Polls `/api/v4/todos?state=pending` with `ETag` / `If-None-Match` (`304 Not Modified` zero-overhead idle polls) and emits new todos (`assigned`, `mentioned`, `review_requested`, `build_failed`, etc.) with `addressed: true`.
  - **MR & Issue Comments (`watchComments`)**: Queries `/merge_requests` and `/issues` with `updated_after` first and fetches `/notes` **only** for recently updated items. Skips system notes and self-authored notes (preventing infinite Bot reply loops), and preserves `discussion_id` / `replyToId` for MR discussion threads.
  - **Failed Pipelines (`watchPipelines`)**: Polls newly failed CI/CD pipelines, summarizes failed jobs, and emits alerts with `priority: "high"` and `meta.severity: "high"`.
  - **Bounded KV State**: Persists cursors, deduplication sets, and ETags in YCP `kv` with strict LRU trimming well below 32 KiB (safely under YCP's 64 KiB `kv/set` limit). Establishes a baseline on first startup without flooding historical events.
- **Strict Thread Scoping & Outbound Replies**:
  - Thread IDs: `gitlab:<project_enc>:mr:<iid>`, `gitlab:<project_enc>:issue:<iid>`, and `gitlab:<project_enc>:pipeline:<pid>` (all `isThreadScoped: true`, with nested subgroup paths like `org/sub/repo` strictly URL-encoded).
  - Posts Bot replies back to MR notes, MR discussion threads, Issue notes, or Commit comments, mapping 401/403/404/invalid targets to `permanent` outbox errors and 429 (`Retry-After`) / 5xx / network failures to `retryable` outbox errors.
- **Thread Context (`context/read`)**: Paginates MR or Issue descriptions and chronological notes for any valid thread ID.
- **AI-Configurable Dynamic Watch Rules**:
  - Bots can inspect or hot-update watched projects (up to 20, supporting `replace` / `add_projects` / `remove_projects` / `reset`) and `watchTodos` / `watchComments` / `watchPipelines` flags at runtime via `gitlab_get_watch_rules` and `gitlab_set_watch_rules`.
  - Live-validates every target project via `GET /projects/<enc>` before persisting to YCP `kv` (`gitlab_watch_rules_v1`), immediately wakes the poller, and seeds newly added projects with a zero-flood baseline so historical notes/pipelines are never replayed.
- **Built-in Standard MCP Server (`gitlab`, 12 zero-dependency tools)**:
  - Read-only: `gitlab_list_projects`, `gitlab_list_mrs`, `gitlab_get_mr` (with safely truncated diff summary), `gitlab_list_issues`, `gitlab_get_issue`, `gitlab_list_pipelines`, `gitlab_get_pipeline_jobs`, `gitlab_get_job_trace` (bounded UTF-8-safe last 16 KiB log tail), `gitlab_get_watch_rules`
  - Write: `gitlab_set_watch_rules`, `gitlab_post_comment`, `gitlab_create_mr`
- **Optional Warm Upstream MCP Federation (`mcpMode`)**:
  - `builtin` (default): built-in 12 zero-dependency tools only (no Node.js or external runtime required).
  - `external`: keeps the built-in `gitlab` server untouched and warms a persistent third-party stdio MCP server in the background (default `npx -y @zereight/mcp-gitlab@3.4.3`, scoped by `externalMcpToolsets` defaulting to `core,pipelines` plus optional `externalMcpDeniedToolsRegex`), mounted under a separate `gitlab_ext` server name on `/mcp/upstream`. Degrades gracefully on startup/runtime errors via `StatusAggregator` without affecting built-in tools or approval rules.
  - `native`: connects to GitLab 18.x native Streamable HTTP MCP at `<baseUrl>/api/v4/mcp` mounted under `gitlab_native` (requires `mcpToken` with the `mcp` scope — never probes `/api/v4/mcp` with a regular REST `api` PAT).
- **Security Hardening**:
  - Disables all 3xx HTTP redirects (`NoRedirectHandler`) so `PRIVATE-TOKEN` and `mcpToken` are never leaked across redirects.
  - Enforces `https://` for remote hosts (allowing `http://` only for loopback `127.0.0.1` / `localhost` / `::1` testing) and rejects credentials, query strings, or fragments in `baseUrl`.
  - External stdio MCP subprocesses use allowlisted env isolation (never exposing `YCP_*` / `YI_*` host secrets) and OS-level parent-death process-tree cleanup (Windows Job Object `KILL_ON_JOB_CLOSE` / Linux `PR_SET_PDEATHSIG`); `--check-config` validates syntax and binary presence without ever executing `externalMcpCommand`.
  - Redacts tokens and URL query parameters from all logs and error strings, supports custom `caBundlePath` + macOS system CA fallback, and honors HTTP `429` + `Retry-After` backoff.

## Setup

1. Create a Personal, Project, or Group Access Token in GitLab (`https://gitlab.com/-/user_settings/personal_access_tokens` or your self-hosted instance) with the `api` scope (or `read_api` for read-only monitoring).
2. In Yi Console → **Connectors**, choose **GitLab** and enter:
   - **GitLab Base URL**: `https://gitlab.com` (or your self-hosted URL, e.g. `https://git.corp.local/gitlab`).
   - **Access Token**: your GitLab token.
   - **Projects (optional)**: comma-separated project paths (`group/sub/repo`) or numeric IDs; leave empty to monitor personal Todos only (or update dynamically later via `gitlab_set_watch_rules`).
3. Optionally expand **Advanced** settings to customize:
   - Polling & TLS: `watchTodos`, `watchComments`, `watchPipelines`, `pollIntervalSec` (`10..3600`), `maxItemsPerPoll` (`1..100`), `caBundlePath`.
   - Upstream MCP federation: `mcpMode` (`builtin` / `external` / `native`), `mcpToken` (for `native`), `externalMcpCommand`, `externalMcpArgs`, `externalMcpToolsets` (default `core,pipelines`), `externalMcpDeniedToolsRegex`.
   - Click **Test connection** (`--check-config`) and bind the connector to a Bot.

## Local Verification & Tests

```bash
# Validate credentials and configured projects
YCP_CONFIG_JSON='{"baseUrl":"https://gitlab.com","token":"glpat-...","projects":"org/sub/repo"}' \
  python3 extensions/connectors/gitlab/main.py --check-config

# Run full unit + local mock GitLab E2E test suite
python3 -m unittest -v extensions/tests/test_gitlab.py
```
