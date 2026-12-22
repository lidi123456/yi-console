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
- **Standard MCP Server (`gitlab`)**:
  - Read-only: `gitlab_list_projects`, `gitlab_list_mrs`, `gitlab_get_mr` (with safely truncated diff summary), `gitlab_get_issue`, `gitlab_get_pipeline_jobs`
  - Write: `gitlab_post_comment`, `gitlab_create_mr`
- **Security Hardening**:
  - Disables all 3xx HTTP redirects (`NoRedirectHandler`) so `PRIVATE-TOKEN` is never leaked across redirects.
  - Enforces `https://` for remote hosts (allowing `http://` only for loopback `127.0.0.1` / `localhost` / `::1` testing) and rejects credentials, query strings, or fragments in `baseUrl`.
  - Redacts tokens and URL query parameters from all logs and error strings, supports custom `caBundlePath` + macOS system CA fallback, and honors HTTP `429` + `Retry-After` backoff.

## Setup

1. Create a Personal, Project, or Group Access Token in GitLab (`https://gitlab.com/-/user_settings/personal_access_tokens` or your self-hosted instance) with the `api` scope (or `read_api` for read-only monitoring).
2. In Yi Console → **Connectors**, choose **GitLab** and enter:
   - **GitLab Base URL**: `https://gitlab.com` (or your self-hosted URL, e.g. `https://git.corp.local/gitlab`).
   - **Access Token**: your GitLab token.
   - **Projects (optional)**: comma-separated project paths (`group/sub/repo`) or numeric IDs; leave empty to monitor personal Todos only.
3. Optionally expand **Advanced** settings to customize `watchTodos`, `watchComments`, `watchPipelines`, `pollIntervalSec` (`10..3600`), `maxItemsPerPoll` (`1..100`), or `caBundlePath`, click **Test connection** (`--check-config`), and bind the connector to a Bot.

## Local Verification & Tests

```bash
# Validate credentials and configured projects
YCP_CONFIG_JSON='{"baseUrl":"https://gitlab.com","token":"glpat-...","projects":"org/sub/repo"}' \
  python3 extensions/connectors/gitlab/main.py --check-config

# Run full unit + local mock GitLab E2E test suite
python3 -m unittest -v extensions/tests/test_gitlab.py
```
