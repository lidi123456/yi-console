//! Shared infrastructure helpers for AI Agent implementations (zero concrete agent knowledge).

pub(crate) mod acp_effort;
pub(crate) mod chatgpt_wham;
pub(crate) mod github_copilot_quota;
pub mod jsonl_rewind;
pub(crate) mod lsp_rpc;
pub(crate) mod projects_jsonl;

use crate::agents::{AgentHistory, AiAgent, LaunchContext};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;
use yi_proto::*;

/// Resolve a built-in agent's executable from `DaemonSettings` overrides (`agents` / `tools`) or PATH.
pub fn resolve_builtin_program(
    agent: &dyn AiAgent,
    settings: &DaemonSettings,
) -> Result<PathBuf> {
    crate::tools::resolve_agent_binary(agent.id().as_str(), agent.binary_names(), settings)
        .ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "session.toolNotFound",
                format!("{} was not found on this machine", agent.id().as_str()),
            )
            .param("tool", agent.id().as_str())
            .param("agent", agent.id().as_str())
            .into()
        })
}

/// Detect availability, executable path, `--version`, and capability metadata for a built-in agent.
pub fn detect_builtin_info(agent: &dyn AiAgent, settings: &DaemonSettings) -> AgentInfo {
    let path = resolve_builtin_program(agent, settings).ok();
    let version = path.as_deref().and_then(crate::tools::version_of);
    let oauth_isolation = agent
        .accounts()
        .map(|a| a.oauth_isolation())
        .unwrap_or(AccountIsolation::HostActive);
    AgentInfo {
        id: agent.id().clone(),
        display_name: agent.display_name().to_string(),
        custom: false,
        enabled: true,
        available: path.is_some(),
        path: path.map(|p| p.display().to_string()),
        version,
        color: None,
        login_hint: None,
        oauth_isolation,
        account_count: 0,
        active_account_id: None,
        active_account_label: None,
        capabilities: agent.capabilities(settings),
    }
}

/// Format MCP server configs as standard ACP JSON `mcpServers` entries.
pub fn inject_acp_mcp(servers: &[McpServerConfig]) -> Vec<Value> {
    servers
        .iter()
        .map(|server| match server.transport {
            McpTransport::Stdio => json!({
                "name": server.name,
                "command": server.command,
                "args": server.args,
                "env": server.env.iter().map(|(name, value)| json!({"name": name, "value": value})).collect::<Vec<_>>(),
            }),
            McpTransport::Http => json!({
                "type": "http",
                "name": server.name,
                "url": server.url,
                "headers": server.headers.iter().map(|(name, value)| json!({"name": name, "value": value})).collect::<Vec<_>>(),
            }),
        })
        .collect()
}

/// Shared launch hook for agents that pin `--session-id` on first terminal launch.
pub fn prepare_pinned_terminal_session(ctx: &mut LaunchContext<'_>, history: &dyn AgentHistory) {
    if ctx.info.mode != SessionMode::Terminal {
        return;
    }
    let data_dir = ctx.resolved_account.and_then(|r| r.data_dir.as_deref());
    match &ctx.info.external_id {
        Some(id) if history.session_exists(id, data_dir) => {}
        Some(id) => {
            *ctx.resume = None;
            *ctx.session_id = Some(id.clone());
        }
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            ctx.hub.set_external_id(&ctx.info.id, &id);
            *ctx.session_id = Some(id);
        }
    }
}

/// Shared history copy helper for isolated-config agents switching accounts.
pub fn copy_isolated_history_on_switch(
    agent: &AgentId,
    accounts: &crate::accounts::AccountManager,
    cur: &SessionInfo,
    to_acc: &crate::accounts::StoredAccount,
    external_id: &str,
) -> bool {
    match accounts.copy_session_history_for_switch(
        agent,
        cur.account_id.as_deref(),
        &to_acc.id,
        external_id,
    ) {
        Ok(v) => v,
        Err(e) => {
            crate::warn!(
                "failed to copy history for session {} during account switch: {e:#}",
                cur.id
            );
            false
        }
    }
}

/// Helper to build `PermissionModesSpec` from static slices.
pub fn perm_spec(structured: &[&str], terminal: &[&str]) -> PermissionModesSpec {
    PermissionModesSpec {
        structured: structured.iter().map(|s| (*s).to_string()).collect(),
        terminal: terminal.iter().map(|s| (*s).to_string()).collect(),
    }
}

/// Helper to build `UpdateCapability` for standard CLI updaters.
pub fn update_cap(display: &str, args: &[&str], npm_package: Option<&str>) -> UpdateCapability {
    UpdateCapability {
        can_update: true,
        display_command: Some(display.to_string()),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        npm_package: npm_package.map(str::to_string),
    }
}

/// Guard session id against path traversal, drive-relative paths (`C:foo`), and control chars
/// when constructing direct log paths.
pub fn is_safe_session_id(id: &str) -> bool {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains(['/', '\\', ':', '\0'])
        || id.chars().any(|c| c.is_control())
    {
        return false;
    }
    let mut comps = std::path::Path::new(id).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// Extract a trimmed non-empty string slice from a JSON value so empty `""` fields never
/// short-circuit `.or_else(...)` fallback chains.
pub fn non_empty_str(v: &serde_json::Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}
