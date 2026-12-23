# Jira Connector (`jira`)

中文: [README.md](README.md)

Zero-dependency Python **YCP v1.0** connector supporting both **Jira Cloud (REST API v3)** and **Jira Server / Data Center (REST API v2)**.

## Features

- **Dual Upstream API Support**:
  - **Jira Cloud (`cloud_basic`)**: HTTP Basic Auth (`email:apiToken`), strictly uses `POST /rest/api/3/search/jql` with `nextPageToken` pagination (never calls the removed `/rest/api/3/search` endpoint), and includes bidirectional Atlassian Document Format (ADF) <-> Markdown/plain-text conversion.
  - **Jira Server / Data Center (`server_pat`)**: `Authorization: Bearer <PAT>`, uses `POST /rest/api/2/search` with `startAt` pagination, supports self-hosted sub-paths (e.g. `https://jira.corp.local/jira`) and custom CA bundles (`caBundlePath`).
- **Incremental Polling & Loop Prevention**:
  - First startup records baseline issue snapshots without flooding old tickets.
  - Subsequent polls narrow the JQL window safely before `ORDER BY` and emit targeted events for new assignments (`jira.issue.assigned`), status transitions (`jira.issue.status_changed`), new comments (`jira.comment.created`), and general updates (`jira.issue.updated`).
  - Queries `/myself` on startup to filter out self-authored comments and prevent feedback loops.
  - Persists polling cursor and issue snapshots in YCP `kv` with LRU eviction strictly capped below 32 KiB.
  - Maps Jira priority (`Highest`/`Blocker`/`Critical` -> `priority="high"`, `meta.severity="high"`) and scopes threads per issue (`thread.id = "jira:<ISSUE-KEY>"`, `isThreadScoped: true`).
- **AI-Configurable Dynamic Watch Rules**:
  - Bots can inspect or hot-update watched project keys (up to 20, supporting `replace` / `add_projects` / `remove_projects` / `reset`), custom `jql`, and `watchComments` via `jira_get_watch_rules` and `jira_set_watch_rules`.
  - Live-validates every target project key and dry-runs the final composed `build_effective_jql` (`limit=1`) before persisting to YCP `kv` (`jira_watch_rules_v1`), immediately wakes the poller, and performs an incremental seed-only pass for newly matched issues (`prev is None`) so historical tickets never flood while already-tracked tickets keep emitting real updates.
- **Outbound Comments & Context Reading**:
  - Delivers outbox messages as Jira issue comments (ADF on Cloud, plain text on Server/DC), returning retryable errors (honoring `Retry-After`) on `429`/`5xx`/network failures and permanent errors on invalid keys or `401`/`403`/`404`.
  - Implements paginated `context/read` returning the issue summary/description followed by comments.
- **Built-in Standard MCP Server (`jira`, 11 zero-dependency tools)**:
  - Read-only: `jira_search`, `jira_get_issue`, `jira_get_transitions`, `jira_list_projects`, `jira_search_users` (Cloud v3 `query` / Server v2 `username`), `jira_get_watch_rules`.
  - Write: `jira_set_watch_rules`, `jira_create_issue` (Cloud ADF + `accountId` / Server plain text + `name`), `jira_add_comment`, `jira_transition_issue`, `jira_update_issue`.
- **Optional Warm Upstream MCP Federation (`mcpMode`)**:
  - `builtin` (default): built-in 11 zero-dependency tools only (no `uvx` or extra runtime required).
  - `external`: keeps the built-in `jira` server untouched and warms a persistent third-party stdio MCP server in the background (default `uvx --python <sys.executable> mcp-atlassian==0.24.10` with `UV_PYTHON_PREFERENCE=only-system`; never injects `CONFLUENCE_*` vars so only Jira tools are exposed; when `caBundlePath` is set, also injects `MCP_ATLASSIAN_USE_SYSTEM_TRUSTSTORE=false` and `JIRA_SSL_VERIFY=true`), mounted under a separate `jira_ext` server name on `/mcp/upstream`. Supports `externalMcpEnabledTools` filtering, allowlisted env isolation, OS-level parent-death process-tree cleanup, and `StatusAggregator` degraded-state reporting; `--check-config` never executes `externalMcpCommand`.

## Configuration

| Field | Required | Default | Description |
| --- | --- | --- | --- |
| `baseUrl` | Yes | - | Jira site root URL (`https://` enforced for non-loopback hosts; sub-paths supported) |
| `authMode` | Yes | `cloud_basic` | `cloud_basic` (Jira Cloud v3) or `server_pat` (Jira Server/DC v2) |
| `apiToken` | Yes | - | Atlassian API token (Cloud) or Personal Access Token (Server/DC) |
| `email` | Cloud only | - | Atlassian account email (required when `authMode` is `cloud_basic`) |
| `projects` | No | - | Comma-separated Jira project keys (e.g. `PROJ,OPS`) |
| `jql` | Advanced | `assignee = currentUser() OR watcher = currentUser() ORDER BY updated DESC` | Custom JQL filter for polling |
| `watchComments` | Advanced | `true` | Emit inbound events for new comments from other users |
| `pollIntervalSec` | Advanced | `45` | Poll interval in seconds (clamped `15..3600`) |
| `maxIssuesPerPoll` | Advanced | `30` | Maximum issues fetched per poll cycle (clamped `1..100`) |
| `caBundlePath` | Advanced | - | Custom PEM CA certificate bundle path for self-hosted Jira |
| `mcpMode` | Advanced | `builtin` | `builtin` (11 zero-dep tools) or `external` (additionally mount warm `jira_ext` upstream MCP) |
| `externalMcpCommand` | Advanced | `uvx` | Optional executable override for `external` mode |
| `externalMcpArgs` | Advanced | `--python <python> mcp-atlassian==0.24.10` | Optional CLI argument string or JSON array for `external` mode |
| `externalMcpEnabledTools` | Advanced | - | Optional comma-separated tool allowlist (`ENABLED_TOOLS` + bridge filter) |

## Setup

1. **Jira Cloud**: Create an API token at [Atlassian API Tokens](https://id.atlassian.com/manage-profile/security/api-tokens). **Jira Server / DC**: Create a Personal Access Token under your Jira profile settings.
2. In Yi Console -> **Connectors**, pick **Jira**, enter `baseUrl`, `authMode`, `apiToken` (and `email` for Cloud), and test credentials.
3. Bind the connector to a Bot to receive ticket updates, post issue comments, and expose the `jira` MCP tools via `yi_mcp`.
