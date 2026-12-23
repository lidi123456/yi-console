//! Daemon-local MCP gateway for Bot (`yi_bot`) and Task (`yi_task`) sessions, plus
//! the `DaemonBackend` implementation that connects `yi-bots` in-process to `Hub`.
//!
//! Security boundary:
//! - Mounted automatically on structured AI sessions that have `info.bot.is_some()`
//!   (`role == "bot"` -> `yi_bot`, `role == "task"` -> `yi_task`).
//! - Uses local IPC (`bot.mcp`) guarded by a per-session ticket file bound to the first
//!   proxy PID + parent AI tool (`proxy_access`), preventing shell tools from spoofing calls.
//! - `spawned_by_daemon(pid)` prevents AI tools and their child processes from invoking
//!   privileged control-plane RPCs (`bots.*`, `tasks.*`, `interactions.*`, `connectors.*`,
//!   memory/browser/session admin methods) directly over local IPC.

use crate::computer_use::{process, proxy_access, ProxyAccess};
use crate::hub::{Hub, Outbound};
use crate::mcp::{run_stdio_proxy, write_ticket_file, StdioProxyConfig};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use yi_bots::backend::{BoxFuture, DaemonBackend, HostInfo};
use yi_proto::{error_codes, methods, AppError, McpServerConfig};

pub const BOT_SERVER: &str = yi_bots::tools::BOT_SERVER;
pub const TASK_SERVER: &str = yi_bots::tools::TASK_SERVER;
pub const EXT_MCP_SERVER: &str = yi_bots::tools::EXT_MCP_SERVER;
pub const BOT_TOOLS: &[&str] = &["bot_guide", "bot_call"];
pub const TASK_TOOLS: &[&str] = &["task_guide", "task_call"];
pub const EXT_MCP_TOOLS: &[&str] = &["mcp_guide", "mcp_call"];

const CALL_TIMEOUT_SECS: u64 = 180;

pub fn is_known_bot_tool(tool: &str) -> bool {
    BOT_TOOLS.contains(&tool)
}

pub fn is_known_task_tool(tool: &str) -> bool {
    TASK_TOOLS.contains(&tool)
}

pub fn is_known_ext_mcp_tool(tool: &str) -> bool {
    EXT_MCP_TOOLS.contains(&tool)
}

/// Whether process `pid` was started (directly or further down) by this daemon, i.e. it belongs
/// to an AI tool or something the tool ran.
pub fn spawned_by_daemon(pid: u32) -> bool {
    descends_from(pid, std::process::id(), process::parent)
}

/// Enable Linux `PR_SET_CHILD_SUBREAPER` so orphaned/double-forked descendants of daemon-spawned
/// AI tools reparent directly to `yi-agentd` instead of PID 1, keeping `spawned_by_daemon` intact.
#[cfg(target_os = "linux")]
pub(crate) fn enable_child_subreaper() -> bool {
    // Safety: `PR_SET_CHILD_SUBREAPER` takes a single non-zero flag argument and zeroed unused args.
    unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) == 0
    }
}

fn descends_from(pid: u32, ancestor: u32, parent: impl Fn(u32) -> Option<u32>) -> bool {
    let mut cur = pid;
    let mut seen = [0u32; 64];
    for i in 0..seen.len() {
        seen[i] = cur;
        match parent(cur) {
            Some(p) if p == ancestor => return true,
            Some(p) if p != cur && !seen[..=i].contains(&p) => cur = p,
            _ => return false,
        }
    }
    // Fail closed if the process ancestry exceeds 64 distinct hops so deeply nested tool subshells cannot bypass `is_tool`.
    true
}

struct Ticket {
    ticket: String,
    proxy: Option<(u32, Option<u32>)>,
}

#[derive(Default)]
pub struct BotMcp {
    /// `(session_id, server_name)` -> ticket + bound proxy PID
    tickets: Mutex<HashMap<(String, String), Ticket>>,
}

impl BotMcp {
    fn ticket_path(sid: &str, server: &str) -> PathBuf {
        crate::paths::base_dir()
            .join("bot-mcp-tickets")
            .join(format!("{sid}-{server}.json"))
    }

    pub fn server_config(&self, sid: &str, server: &str) -> Result<McpServerConfig> {
        if !crate::hub::is_safe_ticket_sid(sid) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.invalidId",
                "Invalid session ID",
            ));
        }
        let path = Self::ticket_path(sid, server);
        {
            let mut tickets = self.tickets.lock().unwrap();
            let key = (sid.to_string(), server.to_string());
            if !tickets.contains_key(&key) || !path.is_file() {
                let ticket = uuid::Uuid::new_v4().to_string();
                write_ticket_file(&path, &ticket)?;
                tickets.insert(key, Ticket { ticket, proxy: None });
            }
        }
        let exe = std::env::current_exe()?.to_string_lossy().into_owned();
        Ok(serde_json::from_value(json!({
            "name": server,
            "command": exe,
            "args": crate::mcp::proxy_args(
                std::env::var_os("YI_CONSOLE_HOME"),
                "bot-mcp",
                sid,
                &[("--server", server)],
                &path,
            ),
        }))?)
    }

    pub fn release_proxy(&self, sid: &str) {
        for ((s, _), t) in self.tickets.lock().unwrap().iter_mut() {
            if s == sid {
                t.proxy = None;
            }
        }
    }

    pub fn remove_session(&self, sid: &str) {
        let mut tickets = self.tickets.lock().unwrap();
        let keys: Vec<_> = tickets.keys().filter(|(s, _)| s == sid).cloned().collect();
        for k in keys {
            let _ = std::fs::remove_file(Self::ticket_path(&k.0, &k.1));
            tickets.remove(&k);
        }
    }

    /// True if `name` is an authorized `mcp__yi_bot__*`, `mcp__yi_task__*`, or `mcp__yi_mcp__*` tool for `sid`.
    pub fn authorizes(&self, sid: &str, name: &str) -> bool {
        let (server, known) = if let Some(tool) = name.strip_prefix("mcp__yi_bot__") {
            (BOT_SERVER, is_known_bot_tool(tool))
        } else if let Some(tool) = name.strip_prefix("mcp__yi_task__") {
            (TASK_SERVER, is_known_task_tool(tool))
        } else if let Some(tool) = name.strip_prefix("mcp__yi_mcp__") {
            (EXT_MCP_SERVER, is_known_ext_mcp_tool(tool))
        } else {
            return false;
        };
        known && self.tickets.lock().unwrap().contains_key(&(sid.to_string(), server.to_string()))
    }

    fn check_ticket(&self, sid: &str, server: &str, ticket: &str, pid: Option<u32>) -> Result<()> {
        let pid = pid.ok_or_else(|| {
            AppError::unauthorized("botMcp.unverifiedProxy", "Unable to verify Bot MCP proxy process")
        })?;
        let mut tickets = self.tickets.lock().unwrap();
        let t = tickets
            .get_mut(&(sid.to_string(), server.to_string()))
            .filter(|t| t.ticket == ticket)
            .ok_or_else(|| AppError::unauthorized("botMcp.invalidTicket", "Bot MCP credential has expired"))?;
        let parent = process::parent(pid);
        match proxy_access(t.proxy, pid, parent, process::alive) {
            ProxyAccess::Deny => bail!(
                AppError::forbidden(
                    "botMcp.proxyDenied",
                    format!("{server} only accepts the MCP proxy started by the AI tool itself"),
                )
                .param("server", server)
            ),
            ProxyAccess::Bind => t.proxy = Some((pid, parent)),
            ProxyAccess::Allow => {}
        }
        Ok(())
    }

    pub async fn proxy_call(&self, hub: &Arc<Hub>, p: &Value, pid: Option<u32>) -> Result<Value> {
        let sid = p["sessionId"].as_str().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                "Missing parameter: sessionId",
            )
            .param("param", "sessionId")
        })?;
        let server = p["server"].as_str().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                "Missing parameter: server",
            )
            .param("param", "server")
        })?;
        let ticket = p["ticket"].as_str().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                "Missing parameter: ticket",
            )
            .param("param", "ticket")
        })?;
        self.check_ticket(sid, server, ticket, pid)?;

        let info = hub.info(sid)?;
        let expected_server = match info.bot.as_ref().map(|b| b.role.as_str()) {
            Some("bot") => BOT_SERVER,
            Some("task") => TASK_SERVER,
            _ => {
                bail!(AppError::forbidden(
                    "botMcp.notBotSession",
                    "This session is not a Bot or Task session",
                ));
            }
        };
        if server != expected_server && server != EXT_MCP_SERVER {
            bail!(AppError::forbidden(
                "botMcp.serverMismatch",
                format!("Session {sid} is not allowed to access {server}"),
            )
            .param("server", server));
        }

        let packet = &p["packet"];
        match packet["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": packet["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": server, "version": yi_proto::DAEMON_VERSION },
            })),
            "ping" => Ok(json!({})),
            "tools/list" => {
                let tools = match server {
                    BOT_SERVER => yi_bots::tools::bot_tools(),
                    TASK_SERVER => yi_bots::tools::task_tools(),
                    EXT_MCP_SERVER => yi_bots::tools::ext_mcp_tools(),
                    _ => vec![],
                };
                Ok(json!({ "tools": tools }))
            }
            "tools/call" => {
                let tool = packet["params"]["name"].as_str().unwrap_or("");
                let mut arguments = packet["params"]["arguments"].clone();
                if let Some(obj) = arguments.as_object_mut() {
                    obj.remove("__tool_use_purpose");
                    obj.remove("toolSummary");
                }
                let engine = hub.bots()?;
                engine.mcp_call(sid, server, tool, arguments).await
            }
            "resources/list" => Ok(json!({ "resources": [] })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            other => bail!(AppError::unsupported(
                "botMcp.unsupportedMethod",
                format!("Unsupported MCP method: {other}"),
            )
            .param("method", other)),
        }
    }
}

/// `yi-agentd bot-mcp --session <sid> --server <yi_bot|yi_task> --ticket-file <path>`
pub fn proxy_main(args: &[String]) -> Result<()> {
    run_stdio_proxy(
        args,
        StdioProxyConfig {
            method: methods::BOT_MCP,
            timeout_secs: CALL_TIMEOUT_SECS + 30,
            missing_ticket_err: "Missing Bot MCP credential",
            invalid_ticket_err: "Invalid Bot MCP credential",
            require_server: true,
        },
    )
}

/// In-process `DaemonBackend` wiring `yi-bots` directly to `yi-agentd`'s `Hub` and `server::dispatch`.
pub struct HubBotBackend(pub Arc<Hub>);

impl DaemonBackend for HubBotBackend {
    fn host_info(&self) -> HostInfo {
        let agents = crate::server::agents(&self.0, false)
            .into_iter()
            .filter_map(|a| serde_json::to_value(a).ok())
            .collect();
        let tools = crate::server::tools(&self.0, false)
            .into_iter()
            .filter_map(|t| serde_json::to_value(t).ok())
            .collect();
        let name = gethostname::gethostname().to_string_lossy().into_owned();
        HostInfo {
            id: "local".into(),
            name,
            home: crate::paths::home().display().to_string(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            computer_use: crate::computer_use::supported(),
            browser_use: true,
            agents,
            tools,
        }
    }

    fn data_dir(&self) -> PathBuf {
        crate::paths::base_dir()
    }

    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value>> {
        let hub = self.0.clone();
        let method = method.to_string();
        Box::pin(async move {
            let subs = std::sync::Mutex::new(std::collections::HashSet::new());
            crate::server::dispatch(&hub, &subs, &method, params).await
        })
    }

    fn emit_bot_event(&self, event: Value) {
        let _ = self.0.bus.send(Arc::new(Outbound {
            session_id: None,
            method: methods::EV_BOTS_EVENT,
            params: event,
        }));
    }

    fn emit_session_event(&self, session_id: &str, body: yi_proto::EventBody) -> Result<()> {
        self.0.emit(session_id, 0, body);
        Ok(())
    }

    fn mcp_supported_agents(&self) -> Vec<String> {
        let settings = self.0.settings.read().unwrap().clone();
        self.0.agents.mcp_supported_ids(&settings)
    }

    fn is_bot_slash_bypass(&self, agent_id: &str, text: &str) -> bool {
        let trimmed = text.trim_start();
        if !trimmed.starts_with('/') {
            return false;
        }
        let settings = self.0.settings.read().unwrap().clone();
        let skill_at_zero = yi_proto::AgentId::try_new(agent_id)
            .ok()
            .and_then(|id| self.0.agents.resolve(&id, &settings))
            .map(|a| a.capabilities(&settings).slash_commands.skill_at_zero)
            .unwrap_or(true);
        if skill_at_zero {
            true
        } else {
            matches!(
                trimmed.split_whitespace().next(),
                Some("/compact" | "/review" | "/init")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestry_detects_daemon_descendants_and_handles_cycles() {
        let tree = |p: u32| match p {
            30 => Some(20),
            20 => Some(10),
            10 => Some(1),
            _ => None,
        };
        assert!(descends_from(30, 10, tree));
        assert!(descends_from(20, 10, tree));
        assert!(!descends_from(10, 10, tree));
        assert!(!descends_from(30, 99, tree));
        assert!(!descends_from(5, 99, |p| Some(if p == 5 { 6 } else { 5 })));
        // Deeply nested ancestry (>64 distinct hops) must fail closed
        assert!(descends_from(200, 1, |p| if p > 1 { Some(p - 1) } else { None }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_subreaper_catches_double_fork_reparented_grandchild() {
        assert!(enable_child_subreaper(), "PR_SET_CHILD_SUBREAPER must succeed on Linux");
        let mut flag: libc::c_int = 0;
        let rc = unsafe {
            libc::prctl(
                libc::PR_GET_CHILD_SUBREAPER,
                (&mut flag as *mut libc::c_int) as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(flag, 1);

        // Spawn an intermediate shell that forks a background grandchild and exits immediately.
        // With `PR_SET_CHILD_SUBREAPER`, the orphaned grandchild reparents to this process, not PID 1.
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
            .output()
            .expect("spawn double-fork helper");
        assert!(out.status.success());
        let grandchild_pid: u32 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("grandchild pid");
        let mut reparented = false;
        for _ in 0..50 {
            if process::parent(grandchild_pid) == Some(std::process::id()) {
                reparented = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let detected = spawned_by_daemon(grandchild_pid);
        unsafe {
            libc::kill(grandchild_pid as libc::pid_t, libc::SIGKILL);
            let mut status: libc::c_int = 0;
            libc::waitpid(grandchild_pid as libc::pid_t, &mut status, 0);
        }
        assert!(reparented, "orphaned grandchild must reparent to subreaper daemon");
        assert!(detected, "spawned_by_daemon must detect double-forked descendant");
    }
}
