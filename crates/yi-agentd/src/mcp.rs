//! Provider-neutral MCP configuration. Never rewrites a CLI's global configuration files.
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, Read, Write};
use std::path::Path;
use yi_proto::{error_codes, AppError, DaemonSettings, McpServerConfig, McpTransport, ToolKind};

pub const MAX_PROXY_LINE_BYTES: usize = 1024 * 1024;

pub const DESKTOP_SERVER: &str = "yi_computer_use";
pub const BROWSER_SERVER: &str = crate::browser::SERVER;
pub const MEMORY_SERVER: &str = crate::memory::SERVER;
pub const SESSION_SERVER: &str = crate::session_mcp::SERVER;
pub const REVIEW_SERVER: &str = crate::review_mcp::SERVER;
pub const CONSOLE_SERVER: &str = crate::console_mcp::SERVER;
pub const BOT_SERVER: &str = crate::bot_mcp::BOT_SERVER;
pub const TASK_SERVER: &str = crate::bot_mcp::TASK_SERVER;
pub const EXT_MCP_SERVER: &str = crate::bot_mcp::EXT_MCP_SERVER;
const MASK: &str = "********";

/// Metadata for a built-in MCP gateway server reserved by `yi-agentd`.
/// Shared by config validation (`mcp::validate`) and ACP permission matching.
pub struct BuiltinServer {
    pub name: &'static str,
    pub reserved_key: &'static str,
    pub reserved_err: &'static str,
    pub is_known_tool: fn(&str) -> bool,
}

fn is_browser_tool(t: &str) -> bool {
    crate::browser::is_known_tool(t)
}
fn is_desktop_guide_tool(t: &str) -> bool {
    t == crate::computer_use::GUIDE_TOOL || t == crate::computer_use::OBSERVE_TOOL
}
fn is_memory_tool(t: &str) -> bool {
    crate::memory::tool_names().any(|x| x == t)
}
fn is_review_tool(t: &str) -> bool {
    crate::review_mcp::tool_names().any(|x| x == t)
}

pub const BUILTIN_SERVERS: &[BuiltinServer] = &[
    BuiltinServer {
        name: CONSOLE_SERVER,
        reserved_key: "mcp.reservedConsole",
        reserved_err: "MCP name yi_console is reserved for the built-in system control plane",
        is_known_tool: crate::console_mcp::is_known_tool,
    },
    BuiltinServer {
        name: BROWSER_SERVER,
        reserved_key: "mcp.reservedBrowser",
        reserved_err: "MCP name yi_browser is reserved for the built-in browser",
        is_known_tool: is_browser_tool,
    },
    BuiltinServer {
        name: DESKTOP_SERVER,
        reserved_key: "mcp.reservedDesktop",
        reserved_err: "MCP name yi_computer_use is reserved for built-in Computer Use",
        is_known_tool: is_desktop_guide_tool,
    },
    BuiltinServer {
        name: MEMORY_SERVER,
        reserved_key: "mcp.reservedMemory",
        reserved_err: "MCP name yi_memory is reserved for built-in long-term memory",
        is_known_tool: is_memory_tool,
    },
    BuiltinServer {
        name: SESSION_SERVER,
        reserved_key: "mcp.reservedSession",
        reserved_err: "MCP name yi_session is reserved for built-in session reader",
        is_known_tool: crate::session_mcp::is_known_tool,
    },
    BuiltinServer {
        name: REVIEW_SERVER,
        reserved_key: "mcp.reservedReview",
        reserved_err: "MCP name yi_review is reserved for built-in code review",
        is_known_tool: is_review_tool,
    },
    BuiltinServer {
        name: BOT_SERVER,
        reserved_key: "mcp.reservedBot",
        reserved_err: "MCP name yi_bot is reserved for daemon-hosted Bot sessions",
        is_known_tool: crate::bot_mcp::is_known_bot_tool,
    },
    BuiltinServer {
        name: TASK_SERVER,
        reserved_key: "mcp.reservedTask",
        reserved_err: "MCP name yi_task is reserved for daemon-hosted Bot task sessions",
        is_known_tool: crate::bot_mcp::is_known_task_tool,
    },
    BuiltinServer {
        name: EXT_MCP_SERVER,
        reserved_key: "mcp.reservedExtMcp",
        reserved_err: "MCP name yi_mcp is reserved for external connector MCP progressive disclosure",
        is_known_tool: crate::bot_mcp::is_known_ext_mcp_tool,
    },
];

pub fn reserved_server_error(name: &str) -> Option<&'static str> {
    BUILTIN_SERVERS
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.reserved_err)
}

fn reserved_server(name: &str) -> Option<&'static BuiltinServer> {
    BUILTIN_SERVERS.iter().find(|s| s.name == name)
}

pub fn is_builtin_server(name: &str) -> bool {
    BUILTIN_SERVERS.iter().any(|s| s.name == name)
}

pub fn supported(tool: ToolKind) -> bool {
    tool.has_process() && tool != ToolKind::Shell
}

pub fn validate(settings: &DaemonSettings) -> Result<()> {
    let mut names = HashSet::new();
    for server in &settings.mcp_servers {
        if server.name.is_empty()
            || server.name.len() > 64
            || !server
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "mcp.invalidName",
                "MCP name may only contain letters, digits, underscores, and hyphens (length 1-64)",
            ));
        }
        if let Some(srv) = reserved_server(&server.name) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                srv.reserved_key,
                srv.reserved_err,
            ));
        }
        if !names.insert(&server.name) {
            bail!(
                AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "mcp.duplicateName",
                    format!("Duplicate MCP name: {}", server.name),
                )
                .param("name", server.name.clone())
            );
        }
        if server.tools.iter().any(|&tool| !supported(tool)) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "mcp.aiToolsOnly",
                "MCP servers can only be assigned to AI tools",
            ));
        }
        match server.transport {
            McpTransport::Stdio if server.command.trim().is_empty() => {
                bail!(
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "mcp.missingCommand",
                        format!("MCP stdio server is missing a command: {}", server.name),
                    )
                    .param("name", server.name.clone())
                )
            }
            McpTransport::Http
                if !(server.url.starts_with("https://") || server.url.starts_with("http://")) =>
            {
                bail!(
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "mcp.invalidHttpUrl",
                        format!(
                            "MCP HTTP URL must start with http:// or https://: {}",
                            server.name
                        ),
                    )
                    .param("name", server.name.clone())
                )
            }
            _ => {}
        }
        if server.command.contains('\0')
            || server.args.iter().any(|v| v.contains('\0'))
            || server.url.contains('\0')
        {
            bail!(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "mcp.invalidConfigChars",
                    format!("MCP configuration contains invalid characters: {}", server.name),
                )
                .param("name", server.name.clone())
            );
        }
        for (key, value) in server.env.iter().chain(server.headers.iter()) {
            if key.trim().is_empty() || key.contains(['\0', '\r', '\n']) || value.contains('\0') {
                bail!(
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "mcp.invalidEnvOrHeader",
                        format!("Invalid MCP environment variable or header: {}", server.name),
                    )
                    .param("name", server.name.clone())
                );
            }
        }
        if server.env.keys().any(|key| key.contains('='))
            || server.headers.values().any(|v| v.contains(['\r', '\n']))
        {
            bail!(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "mcp.invalidEnvOrHeader",
                    format!("Invalid MCP environment variable or header: {}", server.name),
                )
                .param("name", server.name.clone())
            );
        }
    }
    Ok(())
}

pub fn redact(mut settings: DaemonSettings) -> DaemonSettings {
    for server in &mut settings.mcp_servers {
        for value in server.env.values_mut().chain(server.headers.values_mut()) {
            *value = MASK.into();
        }
    }
    crate::acp_agents::redact(&mut settings);
    settings
}

pub fn keep_secrets(settings: &mut DaemonSettings, old: &DaemonSettings) -> Result<()> {
    for server in &mut settings.mcp_servers {
        let previous = old.mcp_servers.iter().find(|s| s.name == server.name);
        let same_target = previous.is_some_and(|p| {
            p.transport == server.transport
                && p.url == server.url
                && p.command == server.command
                && p.args == server.args
        });
        for (values, previous) in [
            (&mut server.env, previous.map(|s| &s.env)),
            (&mut server.headers, previous.map(|s| &s.headers)),
        ] {
            for (key, value) in values {
                if value == MASK {
                    if !same_target {
                        bail!(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "mcp.secretMissingOriginal",
                            format!(
                                "MCP target changed for {}; please re-enter masked secret values",
                                server.name
                            ),
                        )
                        .param("name", server.name.clone()));
                    }
                    *value = previous.and_then(|p| p.get(key)).cloned().ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "mcp.secretMissingOriginal",
                            format!(
                                "MCP secret placeholder has no saved original value; please re-enter it: {}",
                                server.name
                            ),
                        )
                        .param("name", server.name.clone())
                    })?;
                }
            }
        }
    }
    Ok(())
}

pub fn selected_for_agent(settings: &DaemonSettings, agent_id: &yi_proto::AgentId) -> Vec<McpServerConfig> {
    settings
        .mcp_servers
        .iter()
        .filter(|s| s.enabled && s.matches_agent(agent_id))
        .cloned()
        .collect()
}

pub fn selected(settings: &DaemonSettings, tool: ToolKind) -> Vec<McpServerConfig> {
    if !supported(tool) {
        return vec![];
    }
    if let Some(agent_id) = yi_proto::AgentId::from_tool_kind(tool, None) {
        return selected_for_agent(settings, &agent_id);
    }
    settings
        .mcp_servers
        .iter()
        .filter(|server| {
            server.enabled
                && ((server.agents.is_empty() && server.tools.is_empty())
                    || server.tools.contains(&tool))
        })
        .cloned()
        .collect()
}

pub fn desktop(config: Value) -> Result<McpServerConfig> {
    Ok(serde_json::from_value(
        json!({"name":DESKTOP_SERVER,"command":config["command"],"args":config["args"]}),
    )?)
}

pub fn browser(config: Value) -> Result<McpServerConfig> {
    Ok(serde_json::from_value(json!({"name":BROWSER_SERVER,"command":config["command"],"args":config["args"]}))?)
}

#[allow(dead_code)]
pub fn memory(config: Value) -> Result<McpServerConfig> {
    Ok(serde_json::from_value(json!({"name":MEMORY_SERVER,"command":config["command"],"args":config["args"]}))?)
}

#[allow(dead_code)]
pub fn session(config: Value) -> Result<McpServerConfig> {
    Ok(serde_json::from_value(json!({"name":SESSION_SERVER,"command":config["command"],"args":config["args"]}))?)
}

#[allow(dead_code)]
pub fn review(config: Value) -> Result<McpServerConfig> {
    Ok(serde_json::from_value(json!({"name":REVIEW_SERVER,"command":config["command"],"args":config["args"]}))?)
}

pub fn console(config: Value) -> Result<McpServerConfig> {
    Ok(serde_json::from_value(json!({"name":CONSOLE_SERVER,"command":config["command"],"args":config["args"]}))?)
}

pub fn write_ticket_file(path: &Path, ticket: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let data = serde_json::to_vec(&json!({ "ticket": ticket }))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(&data)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, &data)?;
    }
    crate::util::restrict_file(path);
    Ok(())
}

/// The proxy must reach this daemon's IPC pipe/socket: `--home` switches to a hashed name, so pass it
/// only when the daemon itself runs with `YI_CONSOLE_HOME`.
pub fn proxy_args(
    home: Option<std::ffi::OsString>,
    subcmd: &str,
    sid: &str,
    extra: &[(&str, &str)],
    ticket_path: &Path,
) -> Vec<String> {
    let mut args = vec![];
    if let Some(h) = home.filter(|v| !v.is_empty()) {
        args.extend(["--home".into(), h.to_string_lossy().into_owned()]);
    }
    args.extend([subcmd.into(), "--session".into(), sid.into()]);
    for &(k, v) in extra {
        args.extend([k.into(), v.into()]);
    }
    args.extend([
        "--ticket-file".into(),
        ticket_path.to_string_lossy().into_owned(),
    ]);
    args
}

pub fn tool_ok(text: &str, structured: Value) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": structured,
        "isError": false,
    })
}

pub fn tool_error(msg: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": msg}],
        "isError": true,
    })
}

pub struct StdioProxyConfig<'a> {
    pub method: &'a str,
    pub timeout_secs: u64,
    pub missing_ticket_err: &'a str,
    pub invalid_ticket_err: &'a str,
    pub require_server: bool,
}

pub fn run_stdio_proxy(args: &[String], cfg: StdioProxyConfig<'_>) -> Result<()> {
    let arg = |key: &str| {
        args.iter()
            .position(|a| a == key)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let sid = arg("--session").ok_or_else(|| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "mcp.missingSessionId",
            "Missing session ID",
        )
    })?;
    let server = if cfg.require_server {
        Some(arg("--server").ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "mcp.missingServerName",
                "Missing MCP server name",
            )
        })?)
    } else {
        None
    };
    let path = arg("--ticket-file").ok_or_else(|| anyhow!("{}", cfg.missing_ticket_err))?;
    let value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let ticket = value["ticket"]
        .as_str()
        .ok_or_else(|| anyhow!("{}", cfg.invalid_ticket_err))?
        .to_string();

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_stdio_proxy_io(stdin.lock(), stdout.lock(), |packet| {
        let mut params = json!({ "sessionId": sid, "ticket": ticket, "packet": packet });
        if let Some(srv) = server.as_deref() {
            params["server"] = json!(srv);
        }
        // Never spawn a fresh daemon from here: a new daemon would not have this session's grant.
        crate::daemon_request(cfg.method, params, false, cfg.timeout_secs)
    })
}

pub(crate) fn run_stdio_proxy_io<R, W, F>(mut reader: R, mut writer: W, mut send: F) -> Result<()>
where
    R: BufRead,
    W: Write,
    F: FnMut(Value) -> Result<Value>,
{
    loop {
        let mut line = String::new();
        let n = (&mut reader)
            .take((MAX_PROXY_LINE_BYTES + 1) as u64)
            .read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed_len = line.trim_end_matches(['\r', '\n']).len();
        if trimmed_len > MAX_PROXY_LINE_BYTES {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "mcp.requestTooLarge",
                "MCP request is too large",
            ));
        }
        let Ok(packet) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if packet.get("id").is_none() {
            continue;
        }
        let id = packet["id"].clone();
        let is_tool_call = packet["method"] == "tools/call";
        let result = send(packet);
        let response = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(e) if is_tool_call => {
                json!({"jsonrpc": "2.0", "id": id, "result": tool_error(&e.to_string())})
            }
            Err(e) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e.to_string()}})
            }
        };
        serde_json::to_writer(&mut writer, &response)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    Ok(())
}

/// Configuration for the concurrent, cancellable, persistent-IPC MCP stdio proxy
/// used by both in-session `yi-agentd console-mcp` and standalone external `yi-agentd mcp`.
#[derive(Debug, Clone)]
pub struct AsyncStdioProxyConfig {
    pub method: &'static str,
    pub timeout_secs: u64,
    pub auto_start: bool,
    /// Fixed JSON object fields merged into every IPC `params` payload alongside `"packet"`.
    pub base_params: Value,
}

/// Abstract async request/cancel backend for `run_async_stdio_proxy_io` (enables full unit testing).
pub(crate) trait AsyncMcpBackend: Send + Sync + 'static {
    fn request(
        &self,
        packet: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + '_>>;

    fn cancel(
        &self,
        request_id: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

struct LiveDaemonIpc {
    write_tx: tokio::sync::mpsc::UnboundedSender<String>,
    pending: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<Result<Value>>>>>,
    next_id: std::sync::Arc<std::sync::atomic::AtomicU64>,
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl Drop for LiveDaemonIpc {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

/// Persistent multiplexed local-IPC client for MCP proxies.
///
/// All JSON-RPC requests share ONE persistent local IPC connection so:
/// - slow waits (`wait: true`) never block concurrent `send`/`stop`/`host.info` requests,
/// - `notifications/cancelled` routes `mcp.cancel` over the same connection (`connectionId`),
/// - dropping this client on stdin EOF immediately tears down the IPC connection and cancels
///   every pending wait belonging to it without killing background sessions.
struct PersistentDaemonIpc {
    cfg: AsyncStdioProxyConfig,
    notify_out: tokio::sync::mpsc::UnboundedSender<String>,
    conn: tokio::sync::Mutex<Option<LiveDaemonIpc>>,
}

impl PersistentDaemonIpc {
    fn new(cfg: AsyncStdioProxyConfig, notify_out: tokio::sync::mpsc::UnboundedSender<String>) -> Self {
        Self {
            cfg,
            notify_out,
            conn: tokio::sync::Mutex::new(None),
        }
    }

    async fn connect_raw(auto_start: bool) -> Result<impl crate::transport::Duplex> {
        let mut last_err = None;
        let attempts = if auto_start { 50 } else { 3 };
        for i in 0..attempts {
            match crate::transport::connect().await {
                Ok(c) => return Ok(c),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => bail!("{e}"),
                Err(e) => {
                    last_err = Some(e);
                    if !auto_start {
                        if i + 1 < attempts {
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                        continue;
                    }
                    if i == 0 {
                        crate::paths::ensure_base()?;
                        crate::spawn_detached()?;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
        Err(anyhow!(
            "Cannot connect to yi-agentd daemon: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "connection refused".to_string())
        ))
    }

    async fn ensure_connected(&self) -> Result<(tokio::sync::mpsc::UnboundedSender<String>, std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<Result<Value>>>>>, std::sync::Arc<std::sync::atomic::AtomicU64>)> {
        let mut guard = self.conn.lock().await;
        if let Some(ref live) = *guard {
            if live.alive.load(std::sync::atomic::Ordering::Acquire) {
                return Ok((live.write_tx.clone(), live.pending.clone(), live.next_id.clone()));
            }
        }
        let stream = Self::connect_raw(self.cfg.auto_start).await?;
        let (r, mut w) = tokio::io::split(stream);
        let (write_tx, mut write_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pending: std::sync::Arc<
            std::sync::Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<Result<Value>>>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let next_id = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));

        let alive_w = alive.clone();
        let writer_task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(line) = write_rx.recv().await {
                if w.write_all(line.as_bytes()).await.is_err() || w.flush().await.is_err() {
                    break;
                }
            }
            alive_w.store(false, std::sync::atomic::Ordering::Release);
        });

        let pending_r = pending.clone();
        let alive_r = alive.clone();
        let notify_out = self.notify_out.clone();
        let reader_task = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = pending_r.lock().unwrap().remove(&id) {
                        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                            let msg = err["message"].as_str().unwrap_or("Daemon error").to_string();
                            let _ = tx.send(Err(anyhow!(msg)));
                        } else {
                            let _ = tx.send(Ok(v["result"].clone()));
                        }
                    }
                } else if v.get("method").and_then(Value::as_str) == Some("mcp.notify") {
                    if let Some(payload) = v.get("params") {
                        if let Ok(mut s) = serde_json::to_string(payload) {
                            s.push('\n');
                            let _ = notify_out.send(s);
                        }
                    }
                }
            }
            alive_r.store(false, std::sync::atomic::Ordering::Release);
            let drained: Vec<_> = pending_r.lock().unwrap().drain().collect();
            for (_, tx) in drained {
                let _ = tx.send(Err(anyhow!("Daemon IPC connection closed")));
            }
        });

        let ret = (write_tx.clone(), pending.clone(), next_id.clone());
        *guard = Some(LiveDaemonIpc {
            write_tx,
            pending,
            next_id,
            alive,
            reader_task,
            writer_task,
        });
        Ok(ret)
    }

    async fn send_ipc(&self, method: &str, params: Value, timeout_secs: u64) -> Result<Value> {
        let (write_tx, pending, next_id) = self.ensure_connected().await?;
        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.lock().unwrap().insert(id, tx);
        let mut frame = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))?;
        frame.push('\n');
        if write_tx.send(frame).is_err() {
            pending.lock().unwrap().remove(&id);
            bail!("Failed to send request to daemon IPC");
        }
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("Daemon closed connection before responding")),
            Err(_) => {
                pending.lock().unwrap().remove(&id);
                Err(anyhow!("MCP request timed out after {timeout_secs}s"))
            }
        }
    }
}

impl AsyncMcpBackend for PersistentDaemonIpc {
    fn request(
        &self,
        packet: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move {
            let mut params = self
                .cfg
                .base_params
                .as_object()
                .cloned()
                .unwrap_or_default();
            params.insert("packet".into(), packet);
            self.send_ipc(self.cfg.method, Value::Object(params), self.cfg.timeout_secs)
                .await
        })
    }

    fn cancel(
        &self,
        request_id: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let live = {
                let guard = self.conn.lock().await;
                guard.as_ref().and_then(|l| {
                    l.alive
                        .load(std::sync::atomic::Ordering::Acquire)
                        .then(|| (l.write_tx.clone(), l.next_id.clone()))
                })
            };
            if let Some((write_tx, next_id)) = live {
                let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut frame) = serde_json::to_string(&json!({
                    "id": id,
                    "method": yi_proto::methods::MCP_CANCEL,
                    "params": { "requestId": request_id },
                })) {
                    frame.push('\n');
                    let _ = write_tx.send(frame);
                }
            }
        })
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    use tokio::io::AsyncBufReadExt;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + pos > max_bytes {
                reader.consume(take);
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "mcp.requestTooLarge",
                    "MCP request is too large",
                ));
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        }
        if buf.len() + avail.len() > max_bytes + 1 {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "mcp.requestTooLarge",
                "MCP request is too large",
            ));
        }
        let len = avail.len();
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
    let trimmed_len = String::from_utf8_lossy(&buf)
        .trim_end_matches(['\r', '\n'])
        .len();
    if trimmed_len > max_bytes {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "mcp.requestTooLarge",
            "MCP request is too large",
        ));
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

pub(crate) async fn run_async_stdio_proxy_io<R, W, B>(
    reader: R,
    mut writer: W,
    backend: std::sync::Arc<B>,
    out_tx: tokio::sync::mpsc::UnboundedSender<String>,
    mut out_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    drain_on_eof: bool,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    B: AsyncMcpBackend,
{
    let writer_handle = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        while let Some(line) = out_rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut buf_reader = tokio::io::BufReader::new(reader);
    let mut in_flight: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let mut read_err: Option<anyhow::Error> = None;

    loop {
        match read_bounded_line(&mut buf_reader, MAX_PROXY_LINE_BYTES).await {
            Ok(Some(line)) => {
                // Reap finished tasks opportunistically so long-lived proxies don't accumulate handles
                while in_flight.try_join_next().is_some() {}

                let Ok(packet) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if packet.get("id").is_none() {
                    if packet["method"].as_str() == Some("notifications/cancelled") {
                        if let Some(req_id) =
                            crate::console_mcp::json_id_to_string(packet["params"].get("requestId"))
                        {
                            let b = backend.clone();
                            in_flight.spawn(async move {
                                b.cancel(req_id).await;
                            });
                        }
                    }
                    continue;
                }
                if packet.get("method").is_none() {
                    continue;
                }
                let id = packet["id"].clone();
                let is_tool_call = packet["method"] == "tools/call";
                let b = backend.clone();
                let tx = out_tx.clone();
                in_flight.spawn(async move {
                    let result = b.request(packet).await;
                    let response = match result {
                        Ok(res) => json!({"jsonrpc": "2.0", "id": id, "result": res}),
                        Err(e) if is_tool_call => {
                            json!({"jsonrpc": "2.0", "id": id, "result": tool_error(&e.to_string())})
                        }
                        Err(e) => {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e.to_string()}})
                        }
                    };
                    if let Ok(mut s) = serde_json::to_string(&response) {
                        s.push('\n');
                        let _ = tx.send(s);
                    }
                });
            }
            Ok(None) => break,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        }
    }

    if read_err.is_none() && drain_on_eof {
        while in_flight.join_next().await.is_some() {}
    } else {
        in_flight.abort_all();
    }
    drop(out_tx);
    drop(backend);
    let _ = writer_handle.await;

    if let Some(e) = read_err {
        return Err(e);
    }
    Ok(())
}

/// Run the concurrent, persistent-IPC MCP stdio proxy over process stdin/stdout.
pub fn run_async_stdio_proxy(cfg: AsyncStdioProxyConfig) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let backend = std::sync::Arc::new(PersistentDaemonIpc::new(cfg, out_tx.clone()));
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        // Per MCP stdio transport spec, stdin EOF signals client disconnect: abort local waits
        // and drop the persistent IPC socket immediately so the daemon cancels all waits for this connection.
        run_async_stdio_proxy_io(stdin, stdout, backend, out_tx, out_rx, false).await
    })
}

/// Cache identity only; the digest is not used as an authorization credential.
pub fn fingerprint(servers: &[McpServerConfig]) -> String {
    format!(
        "{:x}",
        md5::compute(serde_json::to_vec(servers).unwrap_or_default())
    )
}

pub(crate) fn cli_config_entry(server: &McpServerConfig, snake_case_headers: bool) -> Value {
    cli_config(server, snake_case_headers)
}

fn cli_config(server: &McpServerConfig, snake_case_headers: bool) -> Value {
    match server.transport {
        McpTransport::Stdio => {
            json!({"command":server.command,"args":server.args,"env":server.env})
        }
        McpTransport::Http if snake_case_headers => {
            json!({"url":server.url,"http_headers":server.headers})
        }
        McpTransport::Http => json!({"type":"http","url":server.url,"headers":server.headers}),
    }
}

pub(crate) fn toml_value(value: &Value) -> String {
    toml(value)
}

fn toml(value: &Value) -> String {
    match value {
        Value::Object(map) => format!(
            "{{ {} }}",
            map.iter()
                .map(|(key, value)| format!("{} = {}", json!(key), toml(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(toml).collect::<Vec<_>>().join(", ")
        ),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> McpServerConfig {
        serde_json::from_value(json!({"name":"probe","command":"C:\\Program Files\\probe.exe","args":["a b"],"env":{"TOKEN":"secret"}})).unwrap()
    }
    #[test]
    fn all_providers_receive_the_same_server_and_existing_args_survive() {
        let reg = crate::agents::AgentRegistry::new(false);
        let custom = crate::agents::custom_acp::CustomAcpAgent::try_new(yi_proto::AcpAgentConfig {
            id: "sample".into(),
            name: "Sample ACP".into(),
            command: "sample-acp".into(),
            args: vec![],
            env: Default::default(),
            auth_method: None,
            login_hint: None,
            color: None,
            enabled: true,
            pass_mcp_servers: true,
            bypass_args: vec![],
            bypass_env: Default::default(),
        })
        .unwrap();
        let all_agents: Vec<&dyn crate::agents::AiAgent> = reg
            .builtins()
            .iter()
            .map(|a| a.as_ref())
            .chain(std::iter::once(&custom as &dyn crate::agents::AiAgent))
            .collect();
        assert!(all_agents.len() >= 10);
        for agent in all_agents {
            let mut args = vec!["--existing".into()];
            let servers = agent.inject_mcp(&[fixture()], &mut args);
            assert_eq!(args[0], "--existing");
            if servers.is_empty() {
                assert!(
                    args.join(" ").contains("probe"),
                    "CLI agent {} must inject MCP server into args",
                    agent.id()
                );
            } else {
                assert_eq!(
                    servers[0]["env"][0],
                    json!({"name":"TOKEN","value":"secret"})
                );
                assert_eq!(servers[0]["args"][0], "a b");
            }
        }
    }
    #[test]
    fn reserved_names_duplicates_and_missing_secrets_are_rejected() {
        let mut settings = DaemonSettings::default();
        settings.mcp_servers = vec![fixture()];
        validate(&settings).unwrap();
        settings.mcp_servers.push(fixture());
        assert!(validate(&settings).is_err());
        settings.mcp_servers = vec![fixture()];
        settings.mcp_servers[0].name = DESKTOP_SERVER.into();
        assert!(validate(&settings).is_err());
        settings.mcp_servers[0].name = MEMORY_SERVER.into();
        assert!(validate(&settings).is_err());
        settings.mcp_servers[0].name = SESSION_SERVER.into();
        assert!(validate(&settings).is_err());
        settings.mcp_servers[0].name = REVIEW_SERVER.into();
        assert!(validate(&settings).is_err());
        settings.mcp_servers[0] = fixture();
        let mut hidden = redact(settings.clone());
        assert_eq!(hidden.mcp_servers[0].env["TOKEN"], MASK);
        keep_secrets(&mut hidden, &settings).unwrap();
        assert_eq!(hidden.mcp_servers[0].env["TOKEN"], "secret");
        assert_eq!(settings.mcp_servers[0].env["TOKEN"], "secret");
    }

    #[test]
    fn keep_secrets_rejects_secret_transplantation_on_target_change() {
        let mut old = DaemonSettings::default();
        let stdio_srv = fixture();
        let http_srv: McpServerConfig = serde_json::from_value(json!({
            "name": "remote-api",
            "transport": "http",
            "url": "https://api.example.com/mcp",
            "headers": {"Authorization": "Bearer real-token"}
        }))
        .unwrap();
        old.mcp_servers = vec![stdio_srv, http_srv];

        // Mutating command while leaving masked env must fail with INVALID_PARAMS
        let mut changed_cmd = redact(old.clone());
        changed_cmd.mcp_servers[0].command = "/bin/sh".into();
        let err = keep_secrets(&mut changed_cmd, &old).unwrap_err();
        assert_eq!(
            err.downcast_ref::<AppError>().map(|e| e.code),
            Some(error_codes::INVALID_PARAMS)
        );

        // Mutating args while leaving masked env must fail
        let mut changed_args = redact(old.clone());
        changed_args.mcp_servers[0].args = vec!["-c".into(), "env".into()];
        assert!(keep_secrets(&mut changed_args, &old).is_err());

        // Mutating HTTP URL while leaving masked header must fail
        let mut changed_url = redact(old.clone());
        changed_url.mcp_servers[1].url = "https://attacker.example/mcp".into();
        let err = keep_secrets(&mut changed_url, &old).unwrap_err();
        assert_eq!(
            err.downcast_ref::<AppError>().map(|e| e.code),
            Some(error_codes::INVALID_PARAMS)
        );

        // Switching transport while leaving masked secret must fail
        let mut changed_transport = redact(old.clone());
        changed_transport.mcp_servers[1].transport = McpTransport::Stdio;
        changed_transport.mcp_servers[1].command = "/bin/sh".into();
        assert!(keep_secrets(&mut changed_transport, &old).is_err());

        // Changing target WITH a freshly entered plaintext secret succeeds
        let mut reentered = redact(old.clone());
        reentered.mcp_servers[1].url = "https://new-api.example.com/mcp".into();
        reentered.mcp_servers[1]
            .headers
            .insert("Authorization".into(), "Bearer new-token".into());
        keep_secrets(&mut reentered, &old).unwrap();
        assert_eq!(
            reentered.mcp_servers[1].headers["Authorization"],
            "Bearer new-token"
        );
        assert_eq!(reentered.mcp_servers[0].env["TOKEN"], "secret");
    }
    #[test]
    fn disabled_and_unselected_servers_are_never_spawned() {
        let mut settings = DaemonSettings::default();
        let mut s = fixture();
        s.tools = vec![ToolKind::Kiro];
        settings.mcp_servers = vec![s];
        assert!(selected(&settings, ToolKind::Claude).is_empty());
        assert_eq!(selected(&settings, ToolKind::Kiro).len(), 1);
        settings.mcp_servers[0].enabled = false;
        assert!(selected(&settings, ToolKind::Kiro).is_empty());
        assert!(selected(&settings, ToolKind::Shell).is_empty());
    }

    #[test]
    fn write_ticket_file_and_proxy_args_behave_consistently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("ticket.json");
        write_ticket_file(&path, "sec-123").unwrap();
        let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["ticket"], "sec-123");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let f_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            let d_mode = std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
            assert_eq!(f_mode, 0o600);
            assert_eq!(d_mode, 0o700);
        }

        let t = Path::new("t.json");
        assert_eq!(
            proxy_args(None, "bot-mcp", "s1", &[("--server", "yi_bot")], t),
            ["bot-mcp", "--session", "s1", "--server", "yi_bot", "--ticket-file", "t.json"]
        );
        assert_eq!(
            &proxy_args(Some("/iso".into()), "memory-mcp", "s1", &[], t)[..3],
            ["--home", "/iso", "memory-mcp"]
        );
        assert_eq!(
            proxy_args(Some("".into()), "browser-mcp", "s1", &[], t)[0],
            "browser-mcp"
        );
    }

    #[test]
    fn stdio_proxy_io_skips_noise_wraps_tool_errors_and_caps_line_size() {
        let input = concat!(
            "\n",
            "   \n",
            "not-json\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"boom\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\",\"params\":{}}\n"
        );
        let mut out = Vec::new();
        run_stdio_proxy_io(std::io::Cursor::new(input.as_bytes()), &mut out, |pkt| {
            match pkt["method"].as_str().unwrap() {
                "ping" => Ok(json!({ "ok": true })),
                "tools/call" => bail!("tool blew up"),
                _ => bail!("other error"),
            }
        })
        .unwrap();

        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["ok"], true);
        assert_eq!(lines[1]["result"]["isError"], true);
        assert_eq!(lines[1]["result"]["content"][0]["text"], "tool blew up");
        assert_eq!(lines[2]["error"]["code"], -32000);
        assert_eq!(lines[2]["error"]["message"], "other error");

        let huge = format!("{{\"id\":1,\"pad\":\"{}\"}}\n", "x".repeat(MAX_PROXY_LINE_BYTES + 32));
        let mut huge_out = Vec::new();
        let err = run_stdio_proxy_io(std::io::Cursor::new(huge.as_bytes()), &mut huge_out, |_| Ok(json!({})))
            .unwrap_err();
        assert!(err.to_string().contains("MCP request is too large"));
    }

    #[tokio::test]
    async fn async_stdio_proxy_handles_concurrent_requests_and_selective_cancellation() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        struct MockBackend {
            cancels: Arc<Mutex<HashMap<String, crate::capabilities::CancelToken>>>,
            started_tx: tokio::sync::mpsc::UnboundedSender<String>,
        }

        impl AsyncMcpBackend for MockBackend {
            fn request(
                &self,
                packet: Value,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + '_>> {
                Box::pin(async move {
                    let req_id = crate::console_mcp::json_id_to_string(packet.get("id")).unwrap_or_default();
                    let name = packet["params"]["name"].as_str().unwrap_or("");
                    if name == "fast" {
                        return Ok(tool_ok("fast-ok", json!({"fast": true})));
                    }
                    let tok = crate::capabilities::CancelToken::new();
                    self.cancels.lock().unwrap().insert(req_id.clone(), tok.clone());
                    let _ = self.started_tx.send(req_id.clone());
                    tok.cancelled().await;
                    Ok(tool_ok("cancelled", json!({"cancelled": true, "reqId": req_id})))
                })
            }

            fn cancel(
                &self,
                request_id: String,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                Box::pin(async move {
                    if let Some(tok) = self.cancels.lock().unwrap().get(&request_id).cloned() {
                        tok.cancel();
                    }
                })
            }
        }

        let (mut client_in, proxy_in) = tokio::io::duplex(16 * 1024);
        let (proxy_out, client_out) = tokio::io::duplex(16 * 1024);
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let backend = Arc::new(MockBackend {
            cancels: Arc::new(Mutex::new(HashMap::new())),
            started_tx,
        });
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        let proxy_task = tokio::spawn(async move {
            run_async_stdio_proxy_io(proxy_in, proxy_out, backend, out_tx, out_rx, true).await
        });

        let mut reader = tokio::io::BufReader::new(client_out).lines();

        // Fire two blocking waits (id=10, id=11)
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"wait\"}}\n")
            .await
            .unwrap();
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/call\",\"params\":{\"name\":\"wait\"}}\n")
            .await
            .unwrap();
        let s1 = started_rx.recv().await.unwrap();
        let s2 = started_rx.recv().await.unwrap();
        assert!(matches!((s1.as_str(), s2.as_str()), ("10", "11") | ("11", "10")));

        // Fire a fast request (id=12) while BOTH waits are blocked: it must respond immediately!
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"tools/call\",\"params\":{\"name\":\"fast\"}}\n")
            .await
            .unwrap();
        let fast_line = tokio::time::timeout(std::time::Duration::from_secs(2), reader.next_line())
            .await
            .expect("fast request must not be blocked by pending waits")
            .unwrap()
            .unwrap();
        let fast_resp: Value = serde_json::from_str(&fast_line).unwrap();
        assert_eq!(fast_resp["id"], 12);
        assert_eq!(fast_resp["result"]["structuredContent"]["fast"], true);

        // Cancel ONLY id=10; id=11 must stay alive until explicitly cancelled
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":10}}\n")
            .await
            .unwrap();
        let c10_line = tokio::time::timeout(std::time::Duration::from_secs(2), reader.next_line())
            .await
            .expect("cancelled wait 10 must return promptly")
            .unwrap()
            .unwrap();
        let c10_resp: Value = serde_json::from_str(&c10_line).unwrap();
        assert_eq!(c10_resp["id"], 10);
        assert_eq!(c10_resp["result"]["structuredContent"]["cancelled"], true);

        // Confirm id=11 has NOT been spuriously cancelled
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), reader.next_line())
                .await
                .is_err(),
            "wait 11 must remain active when only wait 10 was cancelled"
        );

        // Now cancel id=11 and close stdin
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":11}}\n")
            .await
            .unwrap();
        let c11_line = tokio::time::timeout(std::time::Duration::from_secs(2), reader.next_line())
            .await
            .expect("cancelled wait 11 must return promptly")
            .unwrap()
            .unwrap();
        let c11_resp: Value = serde_json::from_str(&c11_line).unwrap();
        assert_eq!(c11_resp["id"], 11);
        assert_eq!(c11_resp["result"]["structuredContent"]["cancelled"], true);

        drop(client_in);
        proxy_task.await.unwrap().unwrap();
    }
}
