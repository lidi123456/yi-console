//! Custom ACP agent handshake, diagnostics, and model probing.

use crate::adapters::{self, JsonProc};
use crate::adapters::acp::AcpDialect;
use crate::probe::{probe_dir, rpc_error_message};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;
use yi_proto::*;

fn capture_available_commands(v: &Value, commands: &mut Vec<SlashCommand>) {
    if v["method"].as_str() == Some("session/update") {
        let u = &v["params"]["update"];
        if u["sessionUpdate"].as_str() == Some("available_commands_update") {
            let parsed = adapters::acp::parse_available_commands(u, |_| None);
            if !parsed.is_empty() {
                *commands = parsed;
            }
        }
    }
}

/// Probe a user-configured custom ACP agent (`agents.custom.test` / `acp.test` and `agents.models`).
/// Always snapshots stderr and non-JSON stdout before killing the child and scrubs configured env secrets.
pub(crate) async fn test_acp_agent_with_commands(
    agent: &AcpAgentConfig,
) -> (AcpTestResult, Vec<SlashCommand>) {
    let mut commands: Vec<SlashCommand> = Vec::new();
    let mut res = AcpTestResult {
        ok: false,
        resolved_path: None,
        protocol_version: None,
        agent_name: None,
        agent_version: None,
        capabilities: AcpCapabilitiesSummary::default(),
        auth_methods: vec![],
        models: vec![],
        error: None,
        error_detail: None,
        diagnostics: None,
    };
    let Some(program) = crate::acp_agents::resolve_program(agent) else {
        let cmd = agent.command.trim().to_string();
        res.error = Some(format!("Executable not found on PATH: {cmd}"));
        res.error_detail = Some(ErrorDetail::new("acp.commandNotFound").param("command", cmd));
        return (res, commands);
    };
    res.resolved_path = Some(program.display().to_string());
    let cwd = probe_dir();
    let mut p = match JsonProc::spawn_with_env(&program, &agent.args, &cwd, &agent.env, &[]) {
        Ok(p) => p,
        Err(e) => {
            let cause = crate::acp_agents::scrub_secrets(&e.to_string(), &agent.env);
            res.error = Some(format!("Failed to start {}: {cause}", agent.name));
            res.error_detail = Some(
                ErrorDetail::new("process.spawnFailed")
                    .param("program", agent.name.clone())
                    .param("cause", cause),
            );
            return (res, commands);
        }
    };

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": crate::adapters::acp::GenericAcpDialect::new().client_capabilities(),
            "clientInfo": {"name": "yi-console", "version": DAEMON_VERSION}
        }
    });
    if let Err(e) = p.send(&init).await {
        let stderr = p.stderr_tail_snapshot();
        let _ = p.finish(true).await;
        res.diagnostics = format_probe_diagnostics(&stderr, &VecDeque::new(), &agent.env);
        res.error = Some(crate::acp_agents::scrub_secrets(&e.to_string(), &agent.env));
        return (res, commands);
    }

    let cwd_s = cwd.display().to_string();
    let explicit_auth = agent
        .auth_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut non_json_stdout: VecDeque<String> = VecDeque::new();
    let mut sid = String::new();
    let mut saw_eof = false;

    let run = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match p.stdout.next_line().await {
                Ok(Some(line)) => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            if non_json_stdout.len() >= adapters::acp::generic::STARTUP_STDOUT_CAP {
                                non_json_stdout.pop_front();
                            }
                            non_json_stdout.push_back(trimmed.to_string());
                        }
                        continue;
                    };
                    capture_available_commands(&v, &mut commands);
                    let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                        continue;
                    };
                    let r = &v["result"];
                    match id {
                        1 => {
                            if let Some(err) = rpc_error_message(&v) {
                                res.error =
                                    Some(crate::acp_agents::scrub_secrets(&err, &agent.env));
                                break;
                            }
                            res.protocol_version = r["protocolVersion"].as_u64();
                            res.agent_name = r["agentInfo"]["name"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            res.agent_version = r["agentInfo"]["version"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let caps = &r["agentCapabilities"];
                            res.capabilities.image =
                                caps["promptCapabilities"]["image"].as_bool().unwrap_or(false);
                            res.capabilities.load_session =
                                caps["loadSession"].as_bool().unwrap_or(false);
                            res.capabilities.resume =
                                caps["sessionCapabilities"]["resume"].is_object();
                            res.capabilities.list =
                                caps["sessionCapabilities"]["list"].is_object();
                            res.capabilities.http_mcp =
                                caps["mcpCapabilities"]["http"].as_bool().unwrap_or(false);
                            res.auth_methods = r["authMethods"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|m| {
                                    m["id"]
                                        .as_str()
                                        .or_else(|| m["name"].as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                })
                                .collect();
                            let next = if let Some(mid) = explicit_auth.as_deref() {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 99,
                                    "method": "authenticate",
                                    "params": {"methodId": mid}
                                })
                            } else {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 2,
                                    "method": "session/new",
                                    "params": {"cwd": cwd_s, "mcpServers": []}
                                })
                            };
                            if let Err(e) = p.send(&next).await {
                                res.error = Some(crate::acp_agents::scrub_secrets(
                                    &e.to_string(),
                                    &agent.env,
                                ));
                                break;
                            }
                        }
                        99 => {
                            if let Some(err) = rpc_error_message(&v) {
                                res.error =
                                    Some(crate::acp_agents::scrub_secrets(&err, &agent.env));
                                break;
                            }
                            let next = json!({
                                "jsonrpc": "2.0",
                                "id": 2,
                                "method": "session/new",
                                "params": {"cwd": cwd_s, "mcpServers": []}
                            });
                            if let Err(e) = p.send(&next).await {
                                res.error = Some(crate::acp_agents::scrub_secrets(
                                    &e.to_string(),
                                    &agent.env,
                                ));
                                break;
                            }
                        }
                        2 => {
                            if let Some(err) = rpc_error_message(&v) {
                                let mut msg = crate::acp_agents::scrub_secrets(&err, &agent.env);
                                let lower = msg.to_lowercase();
                                if lower.contains("auth")
                                    || lower.contains("login")
                                    || msg.contains("401")
                                    || msg.contains("403")
                                {
                                    if let Some(hint) = agent
                                        .login_hint
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        msg.push_str(&format!(
                                            "\nRun `{hint}` on this machine to sign in first"
                                        ));
                                    }
                                }
                                res.error = Some(msg);
                                break;
                            }
                            sid = r["sessionId"].as_str().unwrap_or("").to_string();
                            let mut models = adapters::acp::parse_models(r);
                            let cur_model = adapters::acp::config_model_option(r)
                                .and_then(|(_, cur)| cur)
                                .or_else(|| {
                                    r["models"]["currentModelId"].as_str().map(str::to_string)
                                });
                            if let Some(eff) = adapters::acp::config_effort_option(r) {
                                if !eff.levels.is_empty() {
                                    res.capabilities.thought_level = true;
                                }
                                if let Some(cur_id) = cur_model.as_deref() {
                                    if let Some(pos) = models.iter().position(|m| m.id == cur_id) {
                                        models[pos].efforts = eff.levels;
                                        if pos > 0 {
                                            let active = models.remove(pos);
                                            models.insert(0, active);
                                        }
                                    }
                                }
                            }
                            let legacy_plan = r["modes"]["availableModes"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|m| m["id"].as_str())
                                .any(|id| id.to_ascii_lowercase().contains("plan"));
                            let config_plan = adapters::acp::config_mode_option(r)
                                .and_then(|(_, plan, _)| plan)
                                .is_some();
                            res.capabilities.plan_mode = legacy_plan || config_plan;
                            res.models = models;
                            res.ok = true;
                            let mut child_eof = false;
                            if commands.is_empty() {
                                let _ = tokio::time::timeout(
                                    crate::probe::ACP_COMMANDS_DRAIN,
                                    async {
                                        loop {
                                            match p.stdout.next_line().await {
                                                Ok(Some(line)) => {
                                                    if let Ok(v) =
                                                        serde_json::from_str::<Value>(&line)
                                                    {
                                                        capture_available_commands(
                                                            &v,
                                                            &mut commands,
                                                        );
                                                        if !commands.is_empty() {
                                                            break;
                                                        }
                                                    }
                                                }
                                                Ok(None) | Err(_) => {
                                                    child_eof = true;
                                                    break;
                                                }
                                            }
                                        }
                                    },
                                )
                                .await;
                            }
                            if !sid.is_empty() && !child_eof {
                                let _ = p
                                    .send(&json!({
                                        "jsonrpc": "2.0",
                                        "id": 4,
                                        "method": "session/delete",
                                        "params": {"sessionId": sid}
                                    }))
                                    .await;
                                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                                    while let Ok(Some(line)) = p.stdout.next_line().await {
                                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                                            capture_available_commands(&v, &mut commands);
                                            if v["id"].as_u64() == Some(4) {
                                                break;
                                            }
                                        }
                                    }
                                })
                                .await;
                            }
                            break;
                        }
                        4 => break,
                        _ => {}
                    }
                }
                Ok(None) | Err(_) => {
                    saw_eof = true;
                    break;
                }
            }
        }
    })
    .await;

    let stderr = p.stderr_tail_snapshot();
    let _ = p.finish(true).await;
    res.diagnostics = format_probe_diagnostics(&stderr, &non_json_stdout, &agent.env);

    if !res.ok && res.error.is_none() {
        if run.is_err() {
            res.error = Some(format!(
                "{} did not complete ACP handshake within 60 seconds",
                agent.name
            ));
            res.error_detail =
                Some(ErrorDetail::new("acp.startupTimeout").param("name", agent.name.clone()));
        } else if saw_eof {
            res.error = Some(format!(
                "{} exited before completing ACP handshake",
                agent.name
            ));
            res.error_detail = Some(
                ErrorDetail::new("quota.toolExitedUnexpectedly").param("tool", agent.name.clone()),
            );
        }
    }
    (res, commands)
}

fn format_probe_diagnostics(
    stderr: &[String],
    stdout: &VecDeque<String>,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if !stderr.is_empty() {
        let s = crate::acp_agents::scrub_secrets(&stderr.join("\n"), env);
        parts.push(format!("stderr:\n{}", crate::util::truncate(&s, 2000)));
    }
    if !stdout.is_empty() {
        let lines: Vec<&str> = stdout.iter().map(String::as_str).collect();
        let s = crate::acp_agents::scrub_secrets(&lines.join("\n"), env);
        parts.push(format!(
            "non-JSON stdout:\n{}",
            crate::util::truncate(&s, 2000)
        ));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

pub(crate) async fn acp_agent_models_and_commands(
    agent: &AcpAgentConfig,
) -> Result<(Vec<ModelOption>, Vec<SlashCommand>)> {
    let (res, commands) = test_acp_agent_with_commands(agent).await;
    if res.ok {
        return Ok((res.models, commands));
    }
    if let Some(detail) = res.error_detail {
        let msg = res
            .error
            .unwrap_or_else(|| format!("Failed to probe {}", agent.name));
        bail!(AppError {
            code: error_codes::INTERNAL,
            message: msg,
            detail: Some(detail),
        });
    }
    bail!(res
        .error
        .unwrap_or_else(|| format!("Failed to probe {}", agent.name)))
}
