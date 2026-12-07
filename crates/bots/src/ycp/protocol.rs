//! YCP v1.0 wire types matching `protocol/ycp-v1/schemas/ycp-v1.schema.json`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

pub const PROTOCOL_VERSION: &str = "1.0";

pub const ALL_SCOPES: &[&str] = &[
    "inbox:write",
    "outbox:write",
    "mcp:expose",
    "interactions:resolve",
    "resources:read",
    "kv:access",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// Standard MCP server exposed by an external connector.
/// YCP itself never bridges tool calls; `yi-agentd` queries `tools/list` and executes `tools/call`
/// directly over standard MCP (Streamable HTTP, SSE, or Stdio).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerRef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `http` | `sse` | `stdio`
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    /// `bot_and_tasks` | `bot_only` | `tasks_only`
    #[serde(default = "default_mcp_mount")]
    pub mount: String,
    /// Fallback risk (`read` | `write` | `destructive`) when an MCP tool omits `annotations.readOnlyHint` / `destructiveHint`
    #[serde(default = "default_mcp_risk")]
    pub risk_default: String,
}

fn redact_url_query(url: &str) -> String {
    let Some((base, after_q)) = url.split_once('?') else {
        return url.to_string();
    };
    let (query, fragment) = match after_q.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (after_q, None),
    };
    let redacted_query: String = query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((k, _)) => format!("{k}=********"),
            None => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");
    match fragment {
        Some(f) => format!("{base}?{redacted_query}#{f}"),
        None => format!("{base}?{redacted_query}"),
    }
}

fn is_sensitive_arg_flag(flag: &str) -> bool {
    if matches!(flag, "-s" | "-k" | "-t") {
        return true;
    }
    matches!(
        flag.to_ascii_lowercase().as_str(),
        "--secret"
            | "--app-secret"
            | "--token"
            | "--api-key"
            | "--apikey"
            | "--password"
            | "--passwd"
            | "--auth"
            | "--access-token"
            | "--client-secret"
    )
}

fn redact_stdio_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            out.push("********".into());
            redact_next = false;
            continue;
        }
        if let Some((flag, _)) = arg.split_once('=') {
            if is_sensitive_arg_flag(flag) {
                out.push(format!("{flag}=********"));
                continue;
            }
        }
        if is_sensitive_arg_flag(arg) {
            out.push(arg.clone());
            redact_next = true;
            continue;
        }
        out.push(arg.clone());
    }
    out
}

impl McpServerRef {
    /// UI-safe view that strips secret header, env, URL query parameter, and sensitive stdio arg values
    /// while retaining transport, endpoint, and metadata.
    pub fn redacted(&self) -> McpServerRef {
        McpServerRef {
            name: self.name.clone(),
            description: self.description.clone(),
            transport: self.transport.clone(),
            url: self.url.as_deref().map(redact_url_query),
            headers: self.headers.keys().map(|k| (k.clone(), "********".into())).collect(),
            command: self.command.clone(),
            args: redact_stdio_args(&self.args),
            cwd: self.cwd.clone(),
            env: self.env.keys().map(|k| (k.clone(), "********".into())).collect(),
            mount: self.mount.clone(),
            risk_default: self.risk_default.clone(),
        }
    }

    pub fn allows_role(&self, is_task: bool) -> bool {
        match self.mount.as_str() {
            "bot_only" => !is_task,
            "tasks_only" => is_task,
            _ => true,
        }
    }
}

fn default_mcp_transport() -> String {
    "http".into()
}

fn default_mcp_mount() -> String {
    "bot_and_tasks".into()
}

fn default_mcp_risk() -> String {
    "write".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BindingView {
    pub binding_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub enabled: bool,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub meta: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: String,
    pub token: String,
    pub client_info: ClientInfo,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerRef>,
    #[serde(default)]
    pub prompt_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub server_info: ServerInfo,
    pub connector_id: String,
    pub session_id: String,
    pub heartbeat_ms: u64,
    pub bindings: Vec<BindingView>,
    pub pending_outbox: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Sender {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `owner` | `user` | `bot` | `system`
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub meta: Value,
}

fn default_role() -> String {
    "user".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ThreadInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default = "default_channel_type")]
    pub channel_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<String>,
    #[serde(default)]
    pub is_thread_scoped: bool,
}

fn default_channel_type() -> String {
    "group".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Mention {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RoutingInfo {
    #[serde(default)]
    pub addressed: bool,
    #[serde(default)]
    pub mentions: Vec<Mention>,
    #[serde(default = "default_priority")]
    pub priority: String,
}

fn default_priority() -> String {
    "normal".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EventContent {
    #[serde(default)]
    pub text: String,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

fn default_format() -> String {
    "plain".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InboxEvent {
    pub event_id: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default = "default_event_type", rename = "type", alias = "eventType")]
    pub event_type: String,
    #[serde(default)]
    pub occurred_at: i64,
    #[serde(default)]
    pub bot_id: Option<String>,
    pub thread: ThreadInfo,
    pub sender: Sender,
    #[serde(default)]
    pub routing: RoutingInfo,
    pub content: EventContent,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub meta: Value,
}

fn default_event_type() -> String {
    "im.message.created".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxPushResult {
    pub event_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yi_event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_rule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InteractionOption {
    pub id: String,
    pub label: String,
    #[serde(default = "default_opt_style")]
    pub style: String,
}

fn default_opt_style() -> String {
    "default".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InteractionPayload {
    pub interaction_id: String,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(default)]
    pub allow_edit: bool,
    #[serde(default)]
    pub allow_always: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub options: Vec<InteractionOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxBotRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_message_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxPayload {
    #[serde(default)]
    pub text: String,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction: Option<InteractionPayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub meta: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxEnvelope {
    pub outbox_id: String,
    pub idempotency_key: String,
    pub lease_token: String,
    pub lease_expires_at: i64,
    pub attempt: u32,
    pub bot: OutboxBotRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    #[serde(default)]
    pub binding_meta: Value,
    /// `reply` | `send` | `notify` | `confirm` | `update` | `react`
    pub action: String,
    pub target: OutboxTarget,
    pub payload: OutboxPayload,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InteractionResolveParams {
    pub interaction_id: String,
    pub bot_id: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    pub actor: Sender,
    /// `allow_once` | `allow_always` | `reject` | `option` | `reply`
    pub decision: String,
    #[serde(default)]
    pub option_id: Option<String>,
    #[serde(default)]
    pub edited_text: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Optional setup metadata declared in `manifest.json` for guided user onboarding.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorSetup {
    #[serde(default)]
    pub mode_label: String,
    #[serde(default)]
    pub recommended: bool,
    #[serde(default)]
    pub experimental: bool,
    #[serde(default)]
    pub auth_type: String,
    #[serde(default)]
    pub docs_url: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub supports_owner_claim: bool,
}

/// Discovered `manifest.json` for a managed connector under `extensions/connectors/<dir>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_manifest_version")]
    pub version: String,
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    #[serde(default, alias = "runtime")]
    pub language: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub group_name: String,
    #[serde(default)]
    pub developer_only: bool,
    #[serde(default)]
    pub setup: Option<ConnectorSetup>,
    pub command: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub config_schema: Value,
    /// Absolute directory path (populated at discovery time, not read from manifest.json).
    #[serde(default, skip_deserializing)]
    pub dir: String,
    /// Inline data URL loaded when `icon` points to a relative `.svg`/`.png` file inside `dir`.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub icon_data: Option<String>,
}

fn default_manifest_version() -> String {
    "1.0.0".into()
}

fn default_protocol_version() -> String {
    PROTOCOL_VERSION.into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LocalizedText {
    #[serde(default)]
    pub zh: String,
    #[serde(default)]
    pub en: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_server_ref_redacts_url_query_and_sensitive_stdio_args() {
        let srv = McpServerRef {
            name: "feishu".into(),
            transport: "stdio".into(),
            url: Some("http://127.0.0.1:8080/mcp?token=abc&foo=bar".into()),
            args: vec![
                "-m".into(),
                "lark_mcp".into(),
                "-a".into(),
                "cli_123".into(),
                "-s".into(),
                "app_secret_val".into(),
                "-k".into(),
                "key_val".into(),
                "-t".into(),
                "tok_val".into(),
                "--api-key=sk_123".into(),
                "--client-secret".into(),
                "cs_456".into(),
                "--APP-SECRET=as_789".into(),
                "--port".into(),
                "8080".into(),
            ],
            ..Default::default()
        };
        let red = srv.redacted();
        assert_eq!(
            red.url.as_deref(),
            Some("http://127.0.0.1:8080/mcp?token=********&foo=********")
        );
        assert_eq!(
            red.args,
            vec![
                "-m",
                "lark_mcp",
                "-a",
                "cli_123",
                "-s",
                "********",
                "-k",
                "********",
                "-t",
                "********",
                "--api-key=********",
                "--client-secret",
                "********",
                "--APP-SECRET=********",
                "--port",
                "8080",
            ]
        );
    }
}
