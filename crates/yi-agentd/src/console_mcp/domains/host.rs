//! `host` domain for unified `yi_console` / external MCP (host status, Protocol v2 `AgentRegistry`,
//! models, redacted quotas, usage statistics, and local skills discovery).

use super::{blocking_val, CallCtx};
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use yi_proto::{AgentId, ExternalMcpTier};

pub const NAME: &str = "host";
pub const SUMMARY: &str = "Inspect host status, installed AI agents & capabilities, models, redacted quotas, usage stats, and local skills.";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    match act.name {
        "info" => call_host_info(ctx),
        "agents" => call_host_agents(ctx, &args).await,
        "models" => call_host_models(ctx, act, &args).await,
        "quotas" => call_host_quotas(ctx, act, &args).await,
        "usage" => call_host_usage(ctx, &args).await,
        "skills" => call_host_skills(ctx, act, &args).await,
        _ => tool_error(&format!("Unknown action: {NAME}.{}", act.name)),
    }
}

fn call_host_info(ctx: &CallCtx<'_>) -> Value {
    let hub = ctx.hub;
    let sessions = hub.list();
    let top_level = sessions
        .iter()
        .filter(|s| s.parent_id.is_none() && s.workspace_dir.is_none() && s.bot.is_none())
        .count();
    let running = sessions
        .iter()
        .filter(|s| matches!(s.status, yi_proto::SessionStatus::Running | yi_proto::SessionStatus::Starting))
        .count();
    let side_chats = sessions.iter().filter(|s| s.side_chat).count();
    let desktop_clients = hub.clients.desktops();
    let desktop_count = desktop_clients.as_array().map(Vec::len).unwrap_or(0);
    let hostname = gethostname::gethostname().to_string_lossy().into_owned();
    let ext = &ctx.settings.console_mcp.external;
    let caller_info = match ctx.caller {
        crate::capabilities::CallerContext::Session { session, .. } => json!({
            "kind": "session",
            "principalId": ctx.caller.principal_id(),
            "sessionId": session.id,
        }),
        crate::capabilities::CallerContext::External(e) => json!({
            "kind": "external",
            "principalId": e.identity.principal_id,
            "clientName": e.identity.client_name,
            "tier": e.tier.as_str(),
            "registered": e.registered,
            "allowedRoots": e.allowed_roots,
        }),
    };
    let payload = json!({
        "version": yi_proto::DAEMON_VERSION,
        "protocolVersion": yi_proto::PROTOCOL_VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "hostname": hostname,
        "sessions": {
            "total": sessions.len(),
            "topLevel": top_level,
            "running": running,
            "sideChats": side_chats,
        },
        "desktopClients": desktop_clients,
        "memoryEnabled": ctx.settings.memory.enabled,
        "externalMcp": {
            "enabled": ext.enabled,
            "defaultTier": ext.default_tier.as_str(),
            "maxStdioTier": ext.max_stdio_tier.as_str(),
            "principalsCount": ext.principals.len(),
        },
        "caller": caller_info,
    });
    let text = format!(
        "Yi Console daemon {} (protocol v{}, {}/{}, host={})\nSessions: {} top-level, {} running, {} side chats | Desktop clients: {}",
        yi_proto::DAEMON_VERSION,
        yi_proto::PROTOCOL_VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH,
        hostname,
        top_level,
        running,
        side_chats,
        desktop_count
    );
    tool_ok(&text, payload)
}

async fn call_host_agents(ctx: &CallCtx<'_>, args: &Value) -> Value {
    let hub = ctx.hub.clone();
    let refresh = args["refresh"].as_bool().unwrap_or(false);
    let only_available = args["onlyAvailable"].as_bool().unwrap_or(false);
    blocking_val(move || {
        let mut agents = crate::server::agents(&hub, refresh);
        if only_available {
            agents.retain(|a| a.enabled && a.available);
        }
        let mut text = format!("AI agents on this host ({} listed):\n", agents.len());
        for a in &agents {
            let ver = a.version.as_deref().unwrap_or("-");
            let modes = a.capabilities.permission_modes.structured.join("/");
            text.push_str(&format!(
                "- {} ({}) available={} enabled={} custom={} version={} mcp={} modes=[{}]\n",
                a.id.as_str(),
                a.display_name,
                a.available,
                a.enabled,
                a.custom,
                ver,
                a.capabilities.mcp,
                modes
            ));
        }
        let rows = serde_json::to_value(&agents).unwrap_or_else(|_| json!([]));
        tool_ok(&text, json!({"agents": rows}))
    })
    .await
}

fn parse_agent_arg(args: &Value) -> Option<AgentId> {
    let raw = args["agent"]
        .as_str()
        .or_else(|| args["tool"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if raw == "acp" {
        let slug = args["acpAgentId"].as_str()?.trim();
        return AgentId::custom_acp(slug).ok();
    }
    AgentId::try_new(raw).ok()
}

async fn call_host_models(ctx: &CallCtx<'_>, act: &ActionDef, args: &Value) -> Value {
    let Some(agent_id) = parse_agent_arg(args) else {
        return fq_schema_error(
            NAME,
            act,
            "Missing or invalid `agent` (e.g. `claude`, `codex`, `pi`, `acp:<slug>`).",
        );
    };
    let hub = ctx.hub;
    let refresh = args["refresh"].as_bool().unwrap_or(false);
    let account = hub.agent_model_scope(
        &agent_id,
        args["accountId"].as_str().filter(|s| !s.is_empty()),
    );
    let models = if refresh {
        match hub.refresh_agent_models(&agent_id, account).await {
            Ok(m) => m,
            Err(e) => return tool_error(&e.to_string()),
        }
    } else {
        hub.saved_or_fallback_for(&agent_id, account.as_deref())
    };
    let mut text = format!("Models for {} ({} cached):\n", agent_id.as_str(), models.len());
    for m in models.iter().take(60) {
        if m.name.is_empty() || m.name == m.id {
            text.push_str(&format!("- {}\n", m.id));
        } else {
            text.push_str(&format!("- {} ({})\n", m.id, m.name));
        }
    }
    if models.len() > 60 {
        text.push_str(&format!("... (+{} more)\n", models.len() - 60));
    }
    tool_ok(
        &text,
        json!({
            "agent": agent_id.as_str(),
            "count": models.len(),
            "models": models,
        }),
    )
}

async fn call_host_quotas(ctx: &CallCtx<'_>, act: &ActionDef, args: &Value) -> Value {
    let has_filter = args["agent"].as_str().map(str::trim).is_some_and(|s| !s.is_empty())
        || args["tool"].as_str().map(str::trim).is_some_and(|s| !s.is_empty());
    let filter = if has_filter {
        let Some(aid) = parse_agent_arg(args) else {
            return fq_schema_error(NAME, act, "Invalid `agent` filter.");
        };
        Some(aid)
    } else {
        None
    };
    let refresh = args["refresh"].as_bool().unwrap_or(false);
    let res = match crate::probe::quotas_for_registry(ctx.hub, filter.as_ref(), refresh, false).await {
        Ok(v) => v,
        Err(e) => return tool_error(&e.to_string()),
    };
    let agents_val = res.get("agents").cloned().unwrap_or_else(|| json!([]));
    let count = agents_val.as_array().map(Vec::len).unwrap_or(0);
    let text = format!("Fetched redacted quota status for {count} agent(s).");
    tool_ok(&text, json!({"agents": agents_val}))
}

async fn call_host_usage(ctx: &CallCtx<'_>, args: &Value) -> Value {
    let cwd_raw = args["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let has_root_restrictions = ctx
        .caller
        .external()
        .is_some_and(|e| !e.allowed_roots.is_empty());
    let cwd = if let Some(raw) = cwd_raw {
        match ctx.caller.resolve_and_check_path(ctx.hub, Some(raw)) {
            Ok(p) => Some(p.to_string_lossy().into_owned()),
            Err(msg) => return tool_error(&msg),
        }
    } else if has_root_restrictions {
        // When an external caller is constrained by `allowedRoots`, never return unscoped global
        // host usage across unauthorized directories: default to their authorized `default_cwd` or
        // require an explicit authorized `cwd`.
        match ctx.caller.default_cwd() {
            Some(def) => match ctx.caller.check_path(def) {
                Ok(p) => Some(p.to_string_lossy().into_owned()),
                Err(msg) => return tool_error(&msg),
            },
            None => {
                return tool_error(
                    "External principal is restricted by `allowedRoots`; pass an authorized `cwd` to query `host.usage`",
                );
            }
        }
    } else {
        None
    };
    let q = crate::stats::UsageQuery {
        days: args["days"].as_i64(),
        from: args["from"].as_str().map(str::to_string),
        to: args["to"].as_str().map(str::to_string),
        all: args["all"].as_bool().unwrap_or(false),
        cwd,
        tz_offset_min: args["tzOffset"].as_i64().unwrap_or(0),
    };
    let hub = ctx.hub.clone();
    let caller = ctx.caller.clone();
    blocking_val(move || match crate::stats::usage_with_registry(&hub.store, &hub.agents, &q) {
        Ok(mut v) => {
            if has_root_restrictions {
                if let Some(arr) = v.get_mut("projects").and_then(Value::as_array_mut) {
                    arr.retain(|p| {
                        p["cwd"]
                            .as_str()
                            .is_some_and(|c| caller.check_path(Path::new(c)).is_ok())
                    });
                }
            }
            let mut total_in = 0u64;
            let mut total_out = 0u64;
            let mut total_cost = 0.0f64;
            if let Some(totals) = v.get("totals").and_then(Value::as_object) {
                for stats in totals.values() {
                    total_in += stats["inputTokens"].as_u64().unwrap_or(0);
                    total_out += stats["outputTokens"].as_u64().unwrap_or(0);
                    total_cost += stats["costUsd"].as_f64().unwrap_or(0.0);
                }
            }
            let text = format!(
                "Host usage summary: inputTokens={total_in}, outputTokens={total_out}, costUsd=${total_cost:.4}"
            );
            tool_ok(&text, v)
        }
        Err(e) => tool_error(&e.to_string()),
    })
    .await
}

async fn call_host_skills(ctx: &CallCtx<'_>, act: &ActionDef, args: &Value) -> Value {
    let Some(agent_id) = parse_agent_arg(args) else {
        return fq_schema_error(
            NAME,
            act,
            "Missing or invalid `agent` (e.g. `claude`, `codex`, `kiro`, `antigravity`).",
        );
    };
    let cwd: PathBuf = match ctx.caller.resolve_and_check_path(ctx.hub, args["cwd"].as_str()) {
        Ok(p) => p,
        Err(msg) => return tool_error(&msg),
    };
    let hub = ctx.hub.clone();
    let settings = ctx.settings.clone();
    blocking_val(move || {
        let Some(agent) = hub.agents.resolve(&agent_id, &settings) else {
            return tool_error(&format!("Unknown AI agent `{}`", agent_id.as_str()));
        };
        let Some(sk) = agent.skills() else {
            return tool_ok(
                &format!("Agent `{}` has no local SKILL.md discovery.", agent_id.as_str()),
                json!({"agent": agent_id.as_str(), "skills": []}),
            );
        };
        let host_home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let eff_acc = hub.accounts.resolve_id(&agent_id, None);
        let cfg_dir = sk.skill_config_dir(&hub.accounts, eff_acc.as_deref());
        let found = sk.scan_local_skills(&cwd, cfg_dir.as_deref(), &host_home);
        let mut text = format!(
            "Local skills for {} in {} ({} found):\n",
            agent_id.as_str(),
            cwd.display(),
            found.len()
        );
        let rows: Vec<Value> = found
            .iter()
            .map(|s| {
                text.push_str(&format!("- /{} [{}]: {}\n", s.name, s.scope, s.description));
                json!({
                    "name": s.name,
                    "description": s.description,
                    "scope": s.scope,
                    "path": s.path.to_string_lossy(),
                })
            })
            .collect();
        tool_ok(
            &text,
            json!({
                "agent": agent_id.as_str(),
                "cwd": cwd.to_string_lossy(),
                "skills": rows,
            }),
        )
    })
    .await
}

pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "info",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Inspect host daemon version, OS, session counts, desktop clients, and active MCP caller context.",
        notes: "Takes no arguments. Never returns credentials or secrets.",
        input_schema: || json!({"type": "object", "properties": {}}),
        example: || json!({}),
    },
    ActionDef {
        name: "agents",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List installed built-in and custom ACP AI agents with their Protocol v2 capabilities and supported permission modes.",
        notes: "Pass `onlyAvailable: true` to filter to ready agents, or `refresh: true` to re-probe binaries.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "onlyAvailable": {"type": "boolean", "description": "Return only enabled and available agents (default false)"},
                "refresh": {"type": "boolean", "description": "Force fresh binary detection (default false)"}
            }
        }),
        example: || json!({"onlyAvailable": true}),
    },
    ActionDef {
        name: "models",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List cached or freshly probed model options for a specific AI agent (`claude`, `codex`, `pi`, `acp:<slug>`, etc.).",
        notes: "Defaults to returning cached models (`refresh: false`); pass `refresh: true` to probe live (may take several seconds).",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "description": "Canonical AI agent ID (e.g. `claude`, `codex`, `acp:<slug>`)"},
                "tool": {"type": "string", "description": "Legacy alias for `agent`"},
                "acpAgentId": {"type": "string", "description": "Custom ACP agent ID when `tool` is `acp`"},
                "accountId": {"type": "string", "description": "Optional account ID to scope cached/probed models"},
                "refresh": {"type": "boolean", "description": "Force live model probe instead of returning cache (default false)"}
            },
            "required": ["agent"]
        }),
        example: || json!({"agent": "claude"}),
    },
    ActionDef {
        name: "quotas",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Inspect redacted account quota status across installed AI agents (never reveals API keys or tokens).",
        notes: "Optional `agent` filter and `refresh` flag (`refresh: true` probes live and may take several seconds).",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "description": "Optional canonical AI agent ID filter"},
                "refresh": {"type": "boolean", "description": "Force fresh quota probe instead of cache (default false)"}
            }
        }),
        example: || json!({}),
    },
    ActionDef {
        name: "usage",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Read aggregated token and cost usage statistics on this host.",
        notes: "Range precedence: `all: true` > `from`/`to` (inclusive `YYYY-MM-DD`) > `days` (default 30). `tzOffset` is minutes EAST of UTC (e.g. `480` for UTC+8, `-300` for UTC-5—opposite sign from JS `Date.getTimezoneOffset()`). External callers restricted by `allowedRoots` are scoped to their authorized `cwd`.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "days": {"type": "integer", "minimum": 1, "maximum": 365, "description": "Trailing calendar days including today (default 30; ignored when `all` or `from`/`to` is set)"},
                "from": {"type": "string", "description": "Inclusive start date `YYYY-MM-DD`"},
                "to": {"type": "string", "description": "Inclusive end date `YYYY-MM-DD`"},
                "cwd": {"type": "string", "description": "Optional project directory filter"},
                "all": {"type": "boolean", "description": "Query all recorded history regardless of `days`/`from`/`to` (default false)"},
                "tzOffset": {"type": "integer", "description": "Timezone offset in minutes EAST of UTC (default 0; e.g. `480` for UTC+8, `-300` for UTC-5)"}
            }
        }),
        example: || json!({"days": 7}),
    },
    ActionDef {
        name: "skills",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Discover local `SKILL.md` skills for a given AI agent and project directory.",
        notes: "Defaults `cwd` to the caller's current workspace directory.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "description": "Canonical AI agent ID"},
                "cwd": {"type": "string", "description": "Optional directory path to scan"}
            },
            "required": ["agent"]
        }),
        example: || json!({"agent": "claude"}),
    },
];
