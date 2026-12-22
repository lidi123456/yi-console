# Universal Webhook Gateway Connector (`webhook`)

[中文](README.md)

Zero-dependency official built-in **YCP v1.0** connector (Python 3.10+ stdlib only) providing **inbound HTTP webhook ingestion**, **SSRF-protected outbound webhook delivery presets**, and a standard **MCP server** (`webhook`) for Yi Console Bots.

## Features

- **Inbound HTTP Listener (`listenEnabled`)**:
  - Backed by `ThreadingHTTPServer` with daemon threads, strictly bounded body reads (`413 Payload Too Large` above `maxBodyBytes`), and graceful shutdown.
  - Rejects browser cross-origin requests (`Origin`, `Sec-Fetch-Site: cross-site`, and `OPTIONS` preflight) with `403 Forbidden` to prevent local CSRF and DNS-rebinding abuse.
  - When `inboundSecret` is configured, verifies requests using constant-time `hmac.compare_digest` (missing/invalid credentials return `401 Unauthorized`):
    - `Authorization: Bearer <secret>`
    - `X-Webhook-Token: <secret>` (also accepts GitLab's `X-Gitlab-Token`)
    - HMAC-SHA256 over the raw request body bytes via `X-Webhook-Signature`, `X-Hub-Signature-256`, or `X-Signature-256` (also accepts `Sentry-Hook-Signature`), supporting both `sha256=<hex>` and raw `<hex>`.
  - Built-in payload parsers (`payloadPreset = "auto"` auto-detects, or force any preset):
    - **Sentry**: Extracts project, title, culprit, level (mapped to `routing.priority` and `meta.severity`), URL, and event/issue ID.
    - **Prometheus Alertmanager**: Expands `alerts[]` into individual events with deterministic `fingerprint + status + startsAt` event IDs, maps severity to `high` / `urgent` priority + `meta.severity`, and correlates `firing` and `resolved` events into the same `thread.id` keyed by alert `fingerprint` (or `alertname`).
    - **Grafana Alert**: Parses `ruleName`/`title`, `state`, `message`, `evalMatches`, and `ruleUrl`.
    - **GitHub Webhook**: Parses `X-GitHub-Event` / `X-GitHub-Delivery` and repository, issue, PR, `workflow_run`, push, and release payloads.
    - **GitLab Webhook**: Parses `X-Gitlab-Event` / `X-Gitlab-Event-UUID` and project, issue, MR, pipeline, push, and note payloads.
    - **Generic JSON / Plain Text**: Extracts `title`/`subject`, `text`/`message`/`body`, `eventId`/`id`, `threadId`, `sender`/`source`, `priority`/`severity`, `url`, and `meta`.
- **Outbound Delivery (`on_outbox`) & Deep SSRF Protection**:
  - 7 built-in outbound payload presets:
    - `generic_json`: Posts structured JSON (`action`, `bot`, `text`, `target`, `meta`, `outboxId`, `idempotencyKey`) with optional `Authorization: Bearer <outboundSecret>`.
    - `feishu_webhook`: Feishu/Lark custom robot text payload with optional `timestamp` + HMAC-SHA256 `sign`.
    - `wecom_webhook`: WeCom group robot Markdown payload.
    - `dingtalk_webhook`: DingTalk custom robot Markdown payload with optional `timestamp` and URL-encoded HMAC-SHA256 `sign` query parameters.
    - `slack_webhook`: Slack Incoming Webhook `{"text": ...}` payload.
    - `bark`: Bark JSON push `{"title": ..., "body": ...}` with optional `Authorization: Bearer` (and `device_key` for `/push` endpoints).
    - `ntfy`: Plain-text POST with `Title` and `Priority` headers plus optional `Authorization: Bearer <outboundSecret>`.
  - **Connection-time IP validation**: Allows `http`/`https` only, rejects embedded URL credentials and control characters, disables all 3xx redirects (`NoRedirectHandler`), preserves TLS SNI `server_hostname` (with macOS CA fallback), and connects directly via custom `http.client.HTTPConnection` / `HTTPSConnection` subclasses that verify both resolved and connected peer IPs. When `allowPrivateOutbound` is `false` (default), blocks loopback (`127.0.0.0/8`, `::1`, `::ffff:127.0.0.0/104`), unspecified (`0.0.0.0/8`, `::`), RFC1918 private, CGNAT (`100.64.0.0/10`), link-local (`169.254.0.0/16`, `fe80::/10`), ULA (`fc00::/7`), multicast, and reserved ranges.
  - **Typed `OutboxError` dispositions**: HTTP `429` -> `retryable` with parsed `Retry-After`; HTTP `408`/`5xx`/network timeout -> `retryable`; missing `outboundUrl`/SSRF block/3xx redirect/other `4xx` -> `permanent`.
- **Standard MCP Server (`webhook`)**:
  - `webhook_status` (`readOnlyHint: true`): Reports inbound listener state, path, counters, and outbound configuration flags without exposing secrets or URL credentials.
  - `webhook_send` (`readOnlyHint: false`, `destructiveHint: false`): Sends a text or raw JSON message to the configured `outboundUrl` or an explicit `url` under the same SSRF and no-redirect protections (configured `outboundSecret` and `outboundHeadersJson` are never forwarded to overridden URLs).

## Configuration

### Primary Fields

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `listenEnabled` | boolean | `true` | Enable the local inbound HTTP webhook listener |
| `listenPort` | integer | `19880` | TCP port for the inbound listener (`1..=65535`) |
| `inboundSecret` | string (secret) | `""` | Optional shared secret for Bearer, token, or HMAC-SHA256 auth |
| `outboundUrl` | string | `""` | Outbound target webhook URL |
| `outboundPreset` | enum | `generic_json` | `generic_json`, `feishu_webhook`, `wecom_webhook`, `dingtalk_webhook`, `slack_webhook`, `bark`, or `ntfy` |

### Advanced Fields (`x-advanced`)

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `listenHost` | string | `127.0.0.1` | Bind host for the inbound HTTP listener |
| `listenPath` | string | `/webhook` | Inbound HTTP path (must start with `/`) |
| `payloadPreset` | enum | `auto` | `auto`, `generic`, `sentry`, `alertmanager`, `grafana`, `github`, or `gitlab` |
| `outboundSecret` | string (secret) | `""` | Outbound Bearer token or Feishu/DingTalk signing secret |
| `outboundHeadersJson` | string | `""` | JSON object of extra outbound headers (no CR/LF allowed) |
| `allowPrivateOutbound` | boolean | `false` | Permit outbound connections to private/loopback IP ranges |
| `maxBodyBytes` | integer | `1048576` | Max inbound body size in bytes (clamped to `4096..=4194304`) |

> Note: At least one of `listenEnabled` or `outboundUrl` must be configured. `--check-config` never falsely fails with `EADDRINUSE` when re-testing an already-running webhook connector.

## Quick Examples

```bash
# 1. Send a Generic JSON inbound webhook with Bearer auth
curl -X POST http://127.0.0.1:19880/webhook \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer your-secret' \
  -d '{"title":"Deploy Finished","text":"api-server v2.4.0 deployed","severity":"info","threadId":"deploy-api"}'

# 2. Send an HMAC-SHA256 signed webhook
BODY='{"title":"High Latency","text":"p99 > 800ms","severity":"critical"}'
SIG=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac 'your-secret' | awk '{print $NF}')
curl -X POST http://127.0.0.1:19880/webhook \
  -H 'Content-Type: application/json' \
  -H "X-Webhook-Signature: sha256=$SIG" \
  -d "$BODY"
```
