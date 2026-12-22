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
- **Outbound Comments & Context Reading**:
  - Delivers outbox messages as Jira issue comments (ADF on Cloud, plain text on Server/DC), returning retryable errors (honoring `Retry-After`) on `429`/`5xx`/network failures and permanent errors on invalid keys or `401`/`403`/`404`.
  - Implements paginated `context/read` returning the issue summary/description followed by comments.
- **Standard MCP Server (`jira`)**:
  - `jira_search` (read-only): Run JQL queries.
  - `jira_get_issue` (read-only): Fetch issue details, converted description, and recent comments.
  - `jira_get_transitions` (read-only): List available workflow transitions.
  - `jira_add_comment` (write): Post a comment on an issue.
  - `jira_transition_issue` (write): Transition an issue by `transition_id` or `name` (with optional `comment`).
  - `jira_update_issue` (write): Update allowlisted fields (`summary`, `description`, `labels`, `priority`, `assignee`).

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

## Setup

1. **Jira Cloud**: Create an API token at [Atlassian API Tokens](https://id.atlassian.com/manage-profile/security/api-tokens). **Jira Server / DC**: Create a Personal Access Token under your Jira profile settings.
2. In Yi Console -> **Connectors**, pick **Jira**, enter `baseUrl`, `authMode`, `apiToken` (and `email` for Cloud), and test credentials.
3. Bind the connector to a Bot to receive ticket updates, post issue comments, and expose the `jira` MCP tools via `yi_mcp`.
