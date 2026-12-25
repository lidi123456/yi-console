//! Client MCP bridge: MCP servers whose tools are implemented by a connected client (the desktop app's Bots).
//!
//! The AI tool starts `yi-agentd client-mcp --session <sid> --server <name> --ticket-file <f>` as a stdio MCP server.
//! That proxy forwards each request to the daemon over local IPC (`clientMcp.proxy`). The daemon answers `initialize`
//! and `tools/list` itself from the session's `ClientMcp` entry, and relays `tools/call` to the client that registered
//! with `client.hello` under the entry's `clientId` (`clientMcp.call` notification, answered by `clientMcp.result`).
//! While that client is offline, calls get the entry's offline text or fail.
//!
//! The ticket file guards the proxy like `yi_computer_use`: the ticket is bound to the first proxy process (and the AI
//! tool that started it), so the model's own shell can't open a second MCP client with it.

use crate::computer_use::{process, proxy_access, ProxyAccess};
use crate::mcp::{run_stdio_proxy, tool_error, write_ticket_file, StdioProxyConfig};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use yi_proto::{error_codes, methods, AppError, ClientMcp, ErrorDetail, Notification};

/// How long a tool call may wait for the client. Bot tools may create sessions and worktrees on other hosts
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

struct ClientConn {
    conn: u64,
    tx: mpsc::Sender<String>,
    kind: String,
    name: String,
    /// Came in over local IPC (`bridge --local` or the app itself), not SSH or the relay
    local: bool,
}

struct Ticket {
    ticket: String,
    proxy: Option<(u32, Option<u32>)>,
}

type Reply = oneshot::Sender<Result<Value, AppError>>;

#[derive(Default)]
pub struct Clients {
    conns: Mutex<HashMap<String, ClientConn>>,
    calls: Mutex<HashMap<String, (u64, Reply)>>,
    /// (session id, server name) -> ticket
    tickets: Mutex<HashMap<(String, String), Ticket>>,
    /// Cached `cwd -> resolved projectName` (git main repo basename or non-generic folder basename)
    project_names: Mutex<HashMap<PathBuf, Option<String>>>,
}

/// Whether process `pid` was started (directly or further down) by this daemon, i.e. it belongs to an AI tool or
/// something the tool ran. Such processes may not register as a client or remote-control the desktop app, so the
/// model can't reach the Bot engine around its tools
#[allow(dead_code)]
pub fn spawned_by_daemon(pid: u32) -> bool {
    descends_from(pid, std::process::id(), process::parent)
}

fn descends_from(pid: u32, ancestor: u32, parent: impl Fn(u32) -> Option<u32>) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        match parent(cur) {
            Some(p) if p == ancestor => return true,
            Some(p) if p != cur => cur = p,
            _ => return false,
        }
    }
    false
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Checks a session's client MCP list against the host's own MCP servers
pub fn validate(list: &[ClientMcp], settings: &yi_proto::DaemonSettings) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for m in list {
        if !valid_name(&m.name) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "mcp.invalidName",
                "MCP name may only contain letters, digits, underscores, and hyphens (length 1-64)",
            ));
        }
        if crate::mcp::is_builtin_server(&m.name)
            || settings.mcp_servers.iter().any(|s| s.name == m.name)
        {
            bail!(
                AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "clientMcp.nameConflictHost",
                    format!(
                        "MCP name conflicts with an existing host MCP server: {}",
                        m.name
                    ),
                )
                .param("name", m.name.clone())
            );
        }
        if !seen.insert(&m.name) {
            bail!(
                AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "mcp.duplicateName",
                    format!("Duplicate MCP name: {}", m.name),
                )
                .param("name", m.name.clone())
            );
        }
        if m.client_id.is_empty() {
            bail!(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "clientMcp.missingClientId",
                    format!("Missing client ID for MCP server: {}", m.name),
                )
                .param("name", m.name.clone())
            );
        }
    }
    Ok(())
}

impl Clients {
    /// `client.hello` on connection `conn`. Returns whether the set of desktop apps on this machine changed
    pub fn hello(&self, conn: u64, tx: mpsc::Sender<String>, local: bool, p: &Value) -> Result<bool> {
        let id = p["clientId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.missingParam",
                    "Missing parameter: clientId",
                )
                .param("param", "clientId")
            })?;
        let kind = p["kind"].as_str().unwrap_or("desktop").to_string();
        let name = p["name"].as_str().unwrap_or("").chars().take(128).collect();
        let desktop = local && kind == "desktop";
        let mut conns = self.conns.lock().unwrap();
        if let Some(existing) = conns.get(id) {
            if existing.conn != conn && !existing.tx.is_closed() {
                bail!(AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "rpc.alreadyExists",
                    format!("Client ID is already active on another connection: {id}"),
                ));
            }
        }
        conns.insert(id.to_string(), ClientConn { conn, tx, kind, name, local });
        Ok(desktop)
    }

    /// A connection closed: forget the clients on it and fail their calls. Returns whether a desktop app on this
    /// machine went away
    pub fn disconnected(&self, conn: u64) -> bool {
        let mut desktop_gone = false;
        self.conns.lock().unwrap().retain(|_, c| {
            let keep = c.conn != conn;
            if !keep && c.local && c.kind == "desktop" {
                desktop_gone = true;
            }
            keep
        });
        let gone: Vec<Reply> = {
            let mut calls = self.calls.lock().unwrap();
            let ids: Vec<String> = calls.iter().filter(|(_, (c, _))| *c == conn).map(|(k, _)| k.clone()).collect();
            ids.into_iter().filter_map(|k| calls.remove(&k)).map(|(_, r)| r).collect()
        };
        for r in gone {
            let _ = r.send(Err(AppError::disconnected(
                "clientMcp.clientDisconnected",
                "Client disconnected",
            )));
        }
        desktop_gone
    }

    /// `clientMcp.result` / `client.result` from a client. Only the connection the call went to may answer it
    pub fn result(&self, conn: u64, p: &Value) -> Result<Value> {
        let id = p["callId"].as_str().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                "Missing parameter: callId",
            )
            .param("param", "callId")
        })?;
        let mut calls = self.calls.lock().unwrap();
        match calls.get(id) {
            Some((c, _)) if *c == conn => {}
            _ => bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "clientMcp.callNotFoundOrExpired",
                "Call does not exist or has timed out",
            )),
        }
        let (_, reply) = calls.remove(id).unwrap();
        let r = match p["error"].as_str() {
            Some(e) => {
                let code = p["errorCode"]
                    .as_i64()
                    .and_then(|c| i32::try_from(c).ok())
                    .unwrap_or(error_codes::INTERNAL);
                let detail = p
                    .get("errorDetail")
                    .filter(|v| !v.is_null())
                    .and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok());
                Err(AppError {
                    code,
                    message: e.to_string(),
                    detail,
                })
            }
            None => Ok(p["result"].clone()),
        };
        let _ = reply.send(r);
        Ok(Value::Null)
    }

    #[allow(dead_code)]
    pub fn online(&self, client_id: &str) -> bool {
        self.conns.lock().unwrap().get(client_id).is_some_and(|c| !c.tx.is_closed())
    }

    /// `clients.list`: desktop apps registered over local IPC (only these can be remote-controlled)
    pub fn desktops(&self) -> Value {
        let conns = self.conns.lock().unwrap();
        let mut list: Vec<Value> = conns
            .iter()
            .filter(|(_, c)| c.local && c.kind == "desktop" && !c.tx.is_closed())
            .map(|(id, c)| json!({"clientId": id, "name": c.name}))
            .collect();
        list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        json!(list)
    }

    /// `client.call`: relay a remote-control command to a desktop app on this machine
    pub async fn remote_call(&self, p: &Value) -> Result<Value> {
        let client = p["clientId"].as_str().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                "Missing parameter: clientId",
            )
            .param("param", "clientId")
        })?;
        let cmd = p["cmd"].as_str().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                "Missing parameter: cmd",
            )
            .param("param", "cmd")
        })?;
        if !["notes."].iter().any(|x| cmd.starts_with(x)) {
            bail!(
                AppError::forbidden(
                    "clientMcp.commandNotAllowed",
                    format!("Command cannot be remote-controlled: {cmd}"),
                )
                .param("cmd", cmd)
            );
        }
        let target = {
            let conns = self.conns.lock().unwrap();
            conns.get(client).is_some_and(|c| c.local && c.kind == "desktop")
        };
        if !target {
            bail!(AppError::disconnected(
                "clientMcp.desktopOffline",
                "Desktop app is offline",
            ));
        }
        let args = if p["args"].is_null() { json!({}) } else { p["args"].clone() };
        match self.call(client, methods::EV_CLIENT_CALL, json!({"cmd": cmd, "args": args})).await {
            Ok(v) => Ok(v),
            Err(Some(e)) => Err(e.into()),
            Err(None) => bail!(AppError::disconnected(
                "clientMcp.desktopOffline",
                "Desktop app is offline",
            )),
        }
    }

    /// `client.event` from connection `conn`: only a desktop app registered on this machine may push events.
    /// Returns the notification params for every connected client
    pub fn event(&self, conn: u64, p: &Value) -> Result<Value> {
        let conns = self.conns.lock().unwrap();
        let (id, _) = conns
            .iter()
            .find(|(_, c)| c.conn == conn && c.local && c.kind == "desktop")
            .ok_or_else(|| {
                AppError::forbidden(
                    "clientMcp.localDesktopOnly",
                    "Only a desktop app registered on this machine may push events",
                )
            })?;
        Ok(json!({"clientId": id, "event": p["event"].clone()}))
    }

    /// Send a call (`method`: clientMcp.call / client.call) to a client and wait for its answer. Err(None): the
    /// client is not connected
    async fn call(&self, client_id: &str, method: &str, params: Value) -> std::result::Result<Value, Option<AppError>> {
        let call_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let (conn_tx, payload) = {
            let conns = self.conns.lock().unwrap();
            let c = conns.get(client_id).filter(|c| !c.tx.is_closed()).ok_or(None)?;
            let mut params = params;
            params["callId"] = json!(call_id);
            let n = Notification { method: method.into(), params };
            self.calls.lock().unwrap().insert(call_id.clone(), (c.conn, tx));
            (c.tx.clone(), serde_json::to_string(&n).unwrap())
        };
        if !matches!(tokio::time::timeout(Duration::from_secs(5), conn_tx.send(payload)).await, Ok(Ok(()))) {
            self.calls.lock().unwrap().remove(&call_id);
            return Err(None);
        }
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(Some(e)),
            Ok(Err(_)) => Err(Some(AppError::disconnected(
                "clientMcp.clientDisconnected",
                "Client disconnected",
            ))),
            Err(_) => {
                self.calls.lock().unwrap().remove(&call_id);
                Err(Some(AppError::timeout(
                    "clientMcp.clientTimeout",
                    "Client request timed out",
                )))
            }
        }
    }

    fn ticket_path(sid: &str, server: &str) -> PathBuf {
        crate::paths::base_dir().join("client-mcp").join(format!("{sid}-{server}.json"))
    }

    /// The MCP server entry for a launch: writes a ticket for (session, server) unless one is already issued
    pub fn server_config(&self, sid: &str, server: &str) -> Result<yi_proto::McpServerConfig> {
        let path = Self::ticket_path(sid, server);
        {
            let mut tickets = self.tickets.lock().unwrap();
            let key = (sid.to_string(), server.to_string());
            let fresh = !tickets.contains_key(&key) || !path.exists();
            if fresh {
                let t = uuid::Uuid::new_v4().to_string();
                write_ticket_file(&path, &t)?;
                tickets.insert(key, Ticket { ticket: t, proxy: None });
            }
        }
        let exe = std::env::current_exe()?.to_string_lossy().into_owned();
        Ok(serde_json::from_value(json!({
            "name": server,
            "command": exe,
            "args": proxy_args(std::env::var_os("YI_CONSOLE_HOME"), sid, server, &path),
        }))?)
    }

    /// A new tool process starts its own proxies
    pub fn release_proxies(&self, sid: &str) {
        for ((s, _), t) in self.tickets.lock().unwrap().iter_mut() {
            if s == sid {
                t.proxy = None;
            }
        }
    }

    /// The session is gone: drop its tickets
    pub fn forget(&self, sid: &str) {
        let mut tickets = self.tickets.lock().unwrap();
        let keys: Vec<_> = tickets.keys().filter(|(s, _)| s == sid).cloned().collect();
        for k in keys {
            let _ = std::fs::remove_file(Self::ticket_path(&k.0, &k.1));
            tickets.remove(&k);
        }
    }

    fn check_ticket(&self, sid: &str, server: &str, ticket: &str, pid: Option<u32>) -> Result<()> {
        let pid = pid.ok_or_else(|| {
            AppError::unauthorized(
                "clientMcp.unverifiedProxy",
                "Unable to verify MCP proxy process",
            )
        })?;
        let mut tickets = self.tickets.lock().unwrap();
        let t = tickets
            .get_mut(&(sid.to_string(), server.to_string()))
            .filter(|t| t.ticket == ticket)
            .ok_or_else(|| {
                AppError::unauthorized("clientMcp.invalidTicket", "MCP credential has expired")
            })?;
        let parent = process::parent(pid);
        match proxy_access(t.proxy, pid, parent, process::alive) {
            ProxyAccess::Deny => bail!(
                AppError::forbidden(
                    "clientMcp.proxyDenied",
                    format!(
                        "{server} only accepts the MCP proxy started by the AI tool itself; call its tools directly"
                    ),
                )
                .param("server", server)
            ),
            ProxyAccess::Bind => t.proxy = Some((pid, parent)),
            ProxyAccess::Allow => {}
        }
        Ok(())
    }

    async fn resolve_project_name(&self, cwd: &str) -> Option<String> {
        let trimmed = cwd.trim();
        if trimmed.is_empty() || trimmed == "~" || trimmed == "/" || trimmed == "\\" {
            return None;
        }
        let path = crate::paths::expand(trimmed);
        if let Some(cached) = self.project_names.lock().unwrap().get(&path).cloned() {
            return cached;
        }
        let lookup_path = path.clone();
        let resolved =
            tokio::task::spawn_blocking(move || resolve_project_name_blocking(&lookup_path))
                .await
                .ok()
                .flatten();
        let mut cache = self.project_names.lock().unwrap();
        if cache.len() >= 512 {
            cache.clear();
        }
        cache.insert(path, resolved.clone());
        resolved
    }

    /// One MCP request from a proxy process
    pub async fn proxy(&self, hub: &crate::hub::Hub, p: &Value, pid: Option<u32>) -> Result<Value> {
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
        let entry = info
            .client_mcp
            .iter()
            .find(|m| m.name == server)
            .cloned()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "clientMcp.serverNotMounted",
                    format!("This session does not have {server} mounted"),
                )
                .param("server", server)
            })?;
        let packet = &p["packet"];
        Ok(match packet["method"].as_str().unwrap_or("") {
            "initialize" => {
                let mut res = json!({
                    "protocolVersion": packet["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": server, "version": yi_proto::DAEMON_VERSION},
                });
                if crate::hub::allows_client_mcp_instructions(&info) {
                    if let Some(trimmed) = entry
                        .instructions
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        res["instructions"] = json!(trimmed);
                    }
                }
                res
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": entry.tools}),
            "tools/call" => {
                let tool = packet["params"]["name"].as_str().unwrap_or("").to_string();
                let has_progressive_call = entry
                    .tools
                    .iter()
                    .any(|t| matches!(t["name"].as_str(), Some("bot_call" | "task_call")));
                if !entry.tools.iter().any(|t| t["name"] == tool.as_str()) && !has_progressive_call {
                    bail!(
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "clientMcp.unknownTool",
                            format!("Unknown tool: {tool}"),
                        )
                        .param("tool", tool)
                    );
                }
                let arguments = packet["params"]["arguments"].clone();
                let project_name = self.resolve_project_name(&info.cwd).await;
                let read_only_session = info.review.is_some()
                    || info.collab.as_ref().is_some_and(|c| c.read_only);
                let params = json!({
                    "sessionId": sid,
                    "server": server,
                    "tool": tool,
                    "arguments": arguments,
                    "permissionMode": info.permission_mode,
                    "readOnlyReview": read_only_session,
                    "cwd": info.cwd,
                    "sessionTitle": info.title,
                    "projectName": project_name,
                });
                match self.call(&entry.client_id, methods::EV_CLIENT_MCP_CALL, params).await {
                    Ok(v) => call_result(v),
                    Err(Some(e)) => tool_error(&e.to_string()),
                    Err(None) => {
                        let action_key = arguments["action"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|a| format!("{tool}:{a}"));
                        let offline_text = action_key
                            .as_deref()
                            .and_then(|k| entry.offline.get(k))
                            .or_else(|| entry.offline.get(&tool));
                        match offline_text {
                            Some(text) => json!({"content": [{"type": "text", "text": text}]}),
                            None => tool_error(
                                "The client (desktop app) providing this tool is offline; try again later",
                            ),
                        }
                    }
                }
            }
            "resources/list" => json!({"resources": []}),
            "prompts/list" => json!({"prompts": []}),
            m => bail!(
                AppError::unsupported(
                    "clientMcp.unsupportedMethod",
                    format!("Unsupported MCP method: {m}"),
                )
                .param("method", m)
            ),
        })
    }
}

fn strip_verbatim_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn is_generic_project_dir(path: &Path) -> bool {
    if path.file_name().is_none() {
        return true;
    }
    let norm = strip_verbatim_path(&std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
    let home = crate::paths::home();
    let home_canon = strip_verbatim_path(&std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone()));
    let tmp = std::env::temp_dir();
    let tmp_canon = strip_verbatim_path(&std::fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone()));
    norm == home
        || norm == home_canon
        || norm == tmp
        || norm == tmp_canon
        || norm == Path::new("/tmp")
        || norm == Path::new("/var/tmp")
        || norm == Path::new("/private/tmp")
}

/// Resolve a stable human-readable project name for `cwd` without mutating git state:
/// - Inside a git repository or linked worktree, normalize via `--git-common-dir` to the main repo folder name.
/// - Otherwise fall back to the `cwd` basename unless it is a generic root/home/temp directory.
fn resolve_project_name_blocking(cwd: &Path) -> Option<String> {
    if cwd.is_dir() {
        let git_out = |args: &[&str]| -> Option<String> {
            let mut cmd = std::process::Command::new("git");
            cmd.args(args)
                .current_dir(cwd)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .stdin(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let out = cmd.output().ok()?;
            if !out.status.success() {
                return None;
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!s.is_empty()).then_some(s)
        };

        let common_raw = git_out(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .or_else(|| git_out(&["rev-parse", "--git-common-dir"]));
        if let Some(common_raw) = common_raw {
            let p = PathBuf::from(&common_raw);
            let abs = if p.is_absolute() { p } else { cwd.join(p) };
            let common_path = strip_verbatim_path(&std::fs::canonicalize(&abs).unwrap_or(abs));
            let repo_root = match common_path.file_name().and_then(|s| s.to_str()) {
                Some(".git") => common_path.parent().map(Path::to_path_buf),
                Some(name) if name.ends_with(".git") => Some(common_path),
                _ => git_out(&["rev-parse", "--show-toplevel"])
                    .map(|top| {
                        let tp = PathBuf::from(&top);
                        strip_verbatim_path(&std::fs::canonicalize(&tp).unwrap_or(tp))
                    })
                    .or(Some(common_path)),
            };
            if let Some(root) = repo_root {
                if !is_generic_project_dir(&root) {
                    if let Some(name) = root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|s| s.strip_suffix(".git").unwrap_or(s).trim())
                        .filter(|s| !s.is_empty())
                    {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }
    if is_generic_project_dir(cwd) {
        return None;
    }
    let norm = strip_verbatim_path(&std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()));
    norm.file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// A client may answer with a full CallToolResult or with any value (sent to the model as JSON text)
fn call_result(v: Value) -> Value {
    if v["content"].is_array() {
        return v;
    }
    let text = match &v {
        Value::String(s) => s.clone(),
        Value::Null => "ok".into(),
        other => other.to_string(),
    };
    json!({"content": [{"type": "text", "text": text}]})
}

/// Same rule as the computer-use proxy: pass --home only when the daemon itself runs with YI_CONSOLE_HOME
fn proxy_args(home: Option<std::ffi::OsString>, sid: &str, server: &str, ticket: &std::path::Path) -> Vec<String> {
    crate::mcp::proxy_args(home, "client-mcp", sid, &[("--server", server)], ticket)
}

/// `yi-agentd client-mcp`: the stdio MCP server the AI tool starts
pub fn proxy_main(args: &[String]) -> Result<()> {
    run_stdio_proxy(
        args,
        StdioProxyConfig {
            method: methods::CLIENT_MCP_PROXY,
            timeout_secs: CALL_TIMEOUT.as_secs() + 30,
            missing_ticket_err: "Missing MCP credential",
            invalid_ticket_err: "Invalid MCP credential",
            require_server: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> ClientMcp {
        serde_json::from_value(json!({"name": "yi_notes", "clientId": "c1", "tools": [{"name": "notes_list"}]})).unwrap()
    }

    #[test]
    fn names_must_not_clash_with_host_servers() {
        let mut settings = yi_proto::DaemonSettings::default();
        validate(&[entry()], &settings).unwrap();
        let mut reserved = entry();
        reserved.name = "yi_bot".into();
        assert!(validate(&[reserved], &settings).is_err());
        settings.mcp_servers = vec![serde_json::from_value(json!({"name": "yi_notes", "command": "x"})).unwrap()];
        assert!(validate(&[entry()], &settings).is_err());
        let mut bad = entry();
        bad.name = "a b".into();
        assert!(validate(&[bad], &yi_proto::DaemonSettings::default()).is_err());
        assert!(validate(&[entry(), entry()], &yi_proto::DaemonSettings::default()).is_err());
    }

    #[tokio::test]
    async fn calls_reach_the_registered_client_and_only_it_may_answer() {
        let clients = std::sync::Arc::new(Clients::default());
        let (tx, mut rx) = mpsc::channel(32);
        clients.hello(7, tx, true, &json!({"clientId": "c1", "kind": "desktop"})).unwrap();
        assert!(clients.online("c1"));
        let c2 = clients.clone();
        let task = tokio::spawn(async move { c2.call("c1", methods::EV_CLIENT_MCP_CALL, json!({"tool": "x"})).await });
        let line = rx.recv().await.unwrap();
        let n: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(n["method"], methods::EV_CLIENT_MCP_CALL);
        let call_id = n["params"]["callId"].as_str().unwrap().to_string();
        // Another connection can't answer it
        assert!(clients.result(8, &json!({"callId": call_id, "result": 1})).is_err());
        clients.result(7, &json!({"callId": call_id, "result": {"ok": true}})).unwrap();
        assert_eq!(task.await.unwrap().unwrap(), json!({"ok": true}));
        // Offline clients are reported as such
        assert_eq!(clients.call("nobody", methods::EV_CLIENT_MCP_CALL, json!({})).await, Err(None));
        // Disconnecting fails what is still waiting
        let c3 = clients.clone();
        let task = tokio::spawn(async move { c3.call("c1", methods::EV_CLIENT_MCP_CALL, json!({})).await });
        let _ = rx.recv().await.unwrap();
        clients.disconnected(7);
        assert!(matches!(task.await.unwrap(), Err(Some(_))));
        assert!(!clients.online("c1"));
    }

    #[tokio::test]
    async fn remote_control_reaches_only_local_desktops() {
        let clients = std::sync::Arc::new(Clients::default());
        let (tx, mut rx) = mpsc::channel(32);
        assert!(clients.hello(1, tx, true, &json!({"clientId": "desk", "kind": "desktop", "name": "PC"})).unwrap());
        // A desktop app that registered over SSH (for the client MCP bridge) is not controllable here
        let (tx2, _rx2) = mpsc::channel(32);
        assert!(!clients.hello(2, tx2, false, &json!({"clientId": "far", "kind": "desktop"})).unwrap());
        assert_eq!(clients.desktops(), json!([{"clientId": "desk", "name": "PC"}]));
        assert!(clients.remote_call(&json!({"clientId": "far", "cmd": "notes.bootstrap"})).await.is_err());
        assert!(clients.remote_call(&json!({"clientId": "desk", "cmd": "bots.list"})).await.is_err());
        assert!(clients.remote_call(&json!({"clientId": "desk", "cmd": "session.delete"})).await.is_err());

        let c2 = clients.clone();
        let task = tokio::spawn(async move { c2.remote_call(&json!({"clientId": "desk", "cmd": "notes.bootstrap"})).await });
        let n: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(n["method"], methods::EV_CLIENT_CALL);
        assert_eq!(n["params"]["cmd"], "notes.bootstrap");
        assert_eq!(n["params"]["args"], json!({}));
        clients.result(1, &json!({"callId": n["params"]["callId"], "error": "not allowed"})).unwrap();
        assert_eq!(task.await.unwrap().unwrap_err().to_string(), "not allowed");

        // Only the registered desktop pushes events
        assert_eq!(clients.event(1, &json!({"event": {"type": "notes.changed"}})).unwrap()["clientId"], "desk");
        assert!(clients.event(2, &json!({"event": {}})).is_err());
        assert!(clients.disconnected(1));
        assert!(!clients.disconnected(2));
        assert_eq!(clients.desktops(), json!([]));
    }

    #[test]
    fn plain_values_become_text_results() {
        assert_eq!(call_result(json!("hi"))["content"][0]["text"], "hi");
        assert_eq!(call_result(json!({"content": [], "isError": true}))["isError"], true);
        assert_eq!(call_result(json!({"a": 1}))["content"][0]["text"], "{\"a\":1}");
    }

    #[test]
    fn proxy_args_follow_daemon_home() {
        let t = std::path::Path::new("t.json");
        assert_eq!(proxy_args(None, "s", "yi_bot", t)[0], "client-mcp");
        assert_eq!(&proxy_args(Some("/x".into()), "s", "yi_bot", t)[..3], ["--home", "/x", "client-mcp"]);
    }

    #[test]
    fn ancestry() {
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
        // A loop in stale process data ends
        assert!(!descends_from(5, 99, |p| Some(if p == 5 { 6 } else { 5 })));
    }

    #[tokio::test]
    async fn proxy_initialize_includes_non_empty_instructions_and_omits_blank() {
        let (hub, _em, _rx) = crate::hub::test_emitter();
        let clients = Clients::default();
        let pid = Some(std::process::id());

        let mut info = hub.info("s").unwrap();
        info.id = "s-init".into();
        let mut mcp = entry();
        mcp.instructions = Some("  Save deliverables to yi_notes.  ".into());
        info.client_mcp = vec![mcp];
        let _rx_init = hub.test_insert_session(info);

        clients.tickets.lock().unwrap().insert(
            ("s-init".into(), "yi_notes".into()),
            Ticket { ticket: "tok-1".into(), proxy: None },
        );

        let init_req = json!({
            "sessionId": "s-init",
            "server": "yi_notes",
            "ticket": "tok-1",
            "packet": {"method": "initialize", "params": {"protocolVersion": "2025-06-18"}}
        });
        let res = clients.proxy(&hub, &init_req, pid).await.unwrap();
        assert_eq!(res["instructions"], "Save deliverables to yi_notes.");

        // Non-top-level sessions (side_chat, review, bot, collab, terminal) must omit instructions
        let mut info_side = hub.info("s-init").unwrap();
        info_side.side_chat = true;
        let _rx_side = hub.test_insert_session(info_side);
        assert!(clients.proxy(&hub, &init_req, pid).await.unwrap().get("instructions").is_none());

        let mut info_review = hub.info("s-init").unwrap();
        info_review.side_chat = false;
        info_review.review = Some(yi_proto::ReviewMeta {
            scope: "uncommitted".into(),
            uncommitted_filter: None,
            base: None,
            target: None,
            include_uncommitted: None,
            merge_base: None,
            base_rev: None,
            end_rev: None,
            commits: vec![],
            contiguous: None,
            range_expr: None,
            scope_label: None,
            included_files: vec![],
            excluded_files: vec![],
            total_files_count: None,
        });
        let _rx_review = hub.test_insert_session(info_review);
        assert!(clients.proxy(&hub, &init_req, pid).await.unwrap().get("instructions").is_none());

        let mut info_bot = hub.info("s-init").unwrap();
        info_bot.review = None;
        info_bot.bot = Some(yi_proto::BotLink {
            bot_id: "b1".into(),
            bot_name: "Helper".into(),
            role: "bot".into(),
            task_id: None,
            client_id: String::new(),
        });
        let _rx_bot = hub.test_insert_session(info_bot);
        assert!(clients.proxy(&hub, &init_req, pid).await.unwrap().get("instructions").is_none());

        let mut info_collab = hub.info("s-init").unwrap();
        info_collab.bot = None;
        info_collab.collab = Some(yi_proto::CollabWorkerMeta {
            run_id: "r1".into(),
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            attempt_no: 1,
            coordinator_principal_id: "session:coord".into(),
            read_only: false,
            read_scope: Default::default(),
            snapshot_commit: None,
        });
        let _rx_collab = hub.test_insert_session(info_collab);
        assert!(clients.proxy(&hub, &init_req, pid).await.unwrap().get("instructions").is_none());

        let mut info_term = hub.info("s-init").unwrap();
        info_term.collab = None;
        info_term.mode = yi_proto::SessionMode::Terminal;
        let _rx_term = hub.test_insert_session(info_term);
        assert!(clients.proxy(&hub, &init_req, pid).await.unwrap().get("instructions").is_none());

        // Restore top-level structured chat: whitespace-only instructions must be omitted
        let mut info_blank = hub.info("s-init").unwrap();
        info_blank.mode = yi_proto::SessionMode::Structured;
        info_blank.client_mcp[0].instructions = Some("   \n\t  ".into());
        let _rx_blank = hub.test_insert_session(info_blank);
        let res_blank = clients.proxy(&hub, &init_req, pid).await.unwrap();
        assert!(res_blank.get("instructions").is_none());

        // None instructions must also be omitted
        let mut info_none = hub.info("s-init").unwrap();
        info_none.client_mcp[0].instructions = None;
        let _rx_none = hub.test_insert_session(info_none);
        let res_none = clients.proxy(&hub, &init_req, pid).await.unwrap();
        assert!(res_none.get("instructions").is_none());
    }

    #[tokio::test]
    async fn proxy_tools_call_forwards_context_and_resolves_git_worktree_project_name() {
        let tmp = tempfile::tempdir().unwrap();
        let plain_dir = tmp.path().join("plain-project");
        std::fs::create_dir_all(&plain_dir).unwrap();
        assert_eq!(
            resolve_project_name_blocking(&plain_dir).as_deref(),
            Some("plain-project")
        );

        // Generic directories must resolve to None
        assert_eq!(resolve_project_name_blocking(Path::new("/")), None);
        assert_eq!(resolve_project_name_blocking(&std::env::temp_dir()), None);
        assert_eq!(resolve_project_name_blocking(&crate::paths::home()), None);

        let clients = std::sync::Arc::new(Clients::default());
        assert_eq!(clients.resolve_project_name("~").await, None);
        assert_eq!(clients.resolve_project_name("/").await, None);

        // Create a real git repo and linked worktree to verify normalization via --git-common-dir
        let main_repo = tmp.path().join("my-main-repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        let git_ok = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git_ok(&main_repo, &["init", "-b", "main"]);
        git_ok(&main_repo, &["config", "user.email", "test@example.com"]);
        git_ok(&main_repo, &["config", "user.name", "Test"]);
        git_ok(&main_repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(main_repo.join("README.md"), "# repo\n").unwrap();
        git_ok(&main_repo, &["add", "README.md"]);
        git_ok(&main_repo, &["commit", "-m", "init"]);

        let wt_dir = tmp.path().join("worktrees").join("opal-leaf");
        std::fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
        git_ok(
            &main_repo,
            &["worktree", "add", "-b", "feat-wt", wt_dir.to_str().unwrap()],
        );

        assert_eq!(
            resolve_project_name_blocking(&main_repo).as_deref(),
            Some("my-main-repo")
        );
        assert_eq!(
            resolve_project_name_blocking(&wt_dir).as_deref(),
            Some("my-main-repo")
        );

        // Linked worktree created from a bare repository (`my-bare-repo.git`) normalizes to `my-bare-repo`
        let bare_repo = tmp.path().join("my-bare-repo.git");
        git_ok(
            &main_repo,
            &[
                "clone",
                "--bare",
                main_repo.to_str().unwrap(),
                bare_repo.to_str().unwrap(),
            ],
        );
        let bare_wt = tmp.path().join("bare-worktrees").join("leaf-name");
        std::fs::create_dir_all(bare_wt.parent().unwrap()).unwrap();
        git_ok(
            &bare_repo,
            &["worktree", "add", "-b", "bare-feat", bare_wt.to_str().unwrap()],
        );
        assert_eq!(
            resolve_project_name_blocking(&bare_wt).as_deref(),
            Some("my-bare-repo")
        );

        let (hub, _em, _rx_em) = crate::hub::test_emitter();
        let mut info = hub.info("s").unwrap();
        info.id = "s-call".into();
        info.cwd = wt_dir.display().to_string();
        info.title = "Design Review".into();
        info.permission_mode = Some("plan".into());
        info.client_mcp = vec![entry()];
        let _rx_sess = hub.test_insert_session(info);

        let (tx, mut rx) = mpsc::channel(8);
        clients
            .hello(9, tx, true, &json!({"clientId": "c1", "kind": "desktop"}))
            .unwrap();
        clients.tickets.lock().unwrap().insert(
            ("s-call".into(), "yi_notes".into()),
            Ticket { ticket: "tok-call".into(), proxy: None },
        );

        let c2 = clients.clone();
        let h2 = hub.clone();
        let call_req = json!({
            "sessionId": "s-call",
            "server": "yi_notes",
            "ticket": "tok-call",
            "packet": {
                "method": "tools/call",
                "params": {"name": "notes_list", "arguments": {"limit": 5}}
            }
        });
        let pid = Some(std::process::id());
        let task = tokio::spawn(async move { c2.proxy(&h2, &call_req, pid).await });

        let line = rx.recv().await.unwrap();
        let n: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(n["method"], methods::EV_CLIENT_MCP_CALL);
        assert_eq!(n["params"]["cwd"], wt_dir.display().to_string());
        assert_eq!(n["params"]["sessionTitle"], "Design Review");
        assert_eq!(n["params"]["projectName"], "my-main-repo");
        assert_eq!(n["params"]["permissionMode"], "plan");
        assert_eq!(n["params"]["readOnlyReview"], false);

        let call_id = n["params"]["callId"].as_str().unwrap().to_string();
        clients
            .result(9, &json!({"callId": call_id, "result": "ok"}))
            .unwrap();
        let reply = task.await.unwrap().unwrap();
        assert_eq!(reply["content"][0]["text"], "ok");

        // Second lookup is served from the in-memory cwd cache
        assert_eq!(
            clients
                .project_names
                .lock()
                .unwrap()
                .get(&wt_dir)
                .and_then(|v| v.as_deref()),
            Some("my-main-repo")
        );

        // Read-only collab Worker forwards readOnlyReview = true; writable collab Worker forwards false
        for (sid, read_only, expected) in [
            ("s-collab-ro", true, true),
            ("s-collab-rw", false, false),
        ] {
            let mut cinfo = hub.info("s").unwrap();
            cinfo.id = sid.into();
            cinfo.cwd = wt_dir.display().to_string();
            cinfo.permission_mode = Some(if read_only { "plan" } else { "default" }.into());
            cinfo.side_chat = true;
            cinfo.collab = Some(yi_proto::CollabWorkerMeta {
                run_id: "r1".into(),
                task_id: "t1".into(),
                attempt_id: "a1".into(),
                attempt_no: 1,
                coordinator_principal_id: "session:p1".into(),
                read_only,
                read_scope: Default::default(),
                snapshot_commit: None,
            });
            cinfo.client_mcp = vec![entry()];
            let _rx_c = hub.test_insert_session(cinfo);
            clients.tickets.lock().unwrap().insert(
                (sid.into(), "yi_notes".into()),
                Ticket { ticket: format!("tok-{sid}"), proxy: None },
            );
            let c3 = clients.clone();
            let h3 = hub.clone();
            let req = json!({
                "sessionId": sid,
                "server": "yi_notes",
                "ticket": format!("tok-{sid}"),
                "packet": {
                    "method": "tools/call",
                    "params": {"name": "notes_list", "arguments": {}}
                }
            });
            let t3 = tokio::spawn(async move { c3.proxy(&h3, &req, pid).await });
            let n3: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            assert_eq!(n3["params"]["readOnlyReview"], expected);
            let cid3 = n3["params"]["callId"].as_str().unwrap().to_string();
            clients.result(9, &json!({"callId": cid3, "result": "ok"})).unwrap();
            let _ = t3.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn result_preserves_error_code_and_error_detail() {
        let clients = std::sync::Arc::new(Clients::default());
        let (tx, mut rx) = mpsc::channel(8);
        clients
            .hello(1, tx, true, &json!({"clientId": "desk", "kind": "desktop", "name": "PC"}))
            .unwrap();

        let c2 = clients.clone();
        let task = tokio::spawn(async move {
            c2.remote_call(&json!({"clientId": "desk", "cmd": "notes.save"}))
                .await
        });
        let n: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        let detail = ErrorDetail::new("notes.conflict").param("path", "spec.md");
        clients
            .result(
                1,
                &json!({
                    "callId": n["params"]["callId"],
                    "error": "Conflict",
                    "errorCode": error_codes::CONFLICT,
                    "errorDetail": detail,
                }),
            )
            .unwrap();
        let err = task.await.unwrap().unwrap_err();
        let app_err = err.downcast_ref::<AppError>().expect("expected AppError");
        assert_eq!(app_err.code, error_codes::CONFLICT);
        assert_eq!(app_err.message, "Conflict");
        assert_eq!(app_err.detail, Some(detail));

        // Legacy clients omitting errorCode/errorDetail still default cleanly to INTERNAL + None
        let c3 = clients.clone();
        let task2 = tokio::spawn(async move {
            c3.remote_call(&json!({"clientId": "desk", "cmd": "notes.save"}))
                .await
        });
        let n2: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        clients
            .result(
                1,
                &json!({
                    "callId": n2["params"]["callId"],
                    "error": "legacy error",
                }),
            )
            .unwrap();
        let err2 = task2.await.unwrap().unwrap_err();
        let app_err2 = err2.downcast_ref::<AppError>().expect("expected AppError");
        assert_eq!(app_err2.code, error_codes::INTERNAL);
        assert_eq!(app_err2.message, "legacy error");
        assert_eq!(app_err2.detail, None);
    }

    #[tokio::test]
    async fn hello_rejects_live_cross_connection_client_id_hijack() {
        let clients = std::sync::Arc::new(Clients::default());
        let (tx1, mut rx1) = mpsc::channel(8);
        assert!(clients
            .hello(1, tx1.clone(), true, &json!({"clientId": "desk", "kind": "desktop", "name": "PC"}))
            .unwrap());

        // Another live connection (remote or local) cannot overwrite an active clientId
        let (tx2, _rx2) = mpsc::channel(8);
        let err = clients
            .hello(2, tx2, false, &json!({"clientId": "desk", "kind": "desktop", "name": "Spoof"}))
            .unwrap_err();
        let app_err = err.downcast_ref::<AppError>().expect("expected AppError");
        assert_eq!(app_err.code, error_codes::ALREADY_EXISTS);
        assert_eq!(clients.desktops(), json!([{"clientId": "desk", "name": "PC"}]));

        // Same connection may refresh its own registration
        assert!(clients
            .hello(1, tx1, true, &json!({"clientId": "desk", "kind": "desktop", "name": "PC-2"}))
            .unwrap());
        assert_eq!(clients.desktops(), json!([{"clientId": "desk", "name": "PC-2"}]));

        // Calls still route to the original connection 1
        let c2 = clients.clone();
        let task = tokio::spawn(async move {
            c2.call("desk", methods::EV_CLIENT_MCP_CALL, json!({"tool": "notes_list"}))
                .await
        });
        let line = rx1.recv().await.unwrap();
        let n: Value = serde_json::from_str(&line).unwrap();
        clients
            .result(1, &json!({"callId": n["params"]["callId"], "result": "ok"}))
            .unwrap();
        assert_eq!(task.await.unwrap().unwrap(), json!("ok"));

        // Once connection 1 closes its channel, another connection may take over the clientId
        drop(rx1);
        let (tx3, _rx3) = mpsc::channel(8);
        assert!(!clients
            .hello(3, tx3, false, &json!({"clientId": "desk", "kind": "desktop", "name": "Reconnected"}))
            .unwrap());
    }
}
