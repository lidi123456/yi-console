//! Provider-neutral MCP configuration. Never rewrites a CLI's global configuration files.
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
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
    t == crate::computer_use::GUIDE_TOOL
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
        for (values, previous) in [
            (&mut server.env, previous.map(|s| &s.env)),
            (&mut server.headers, previous.map(|s| &s.headers)),
        ] {
            for (key, value) in values {
                if value == MASK {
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

/// Cache identity only; the digest is not used as an authorization credential.
pub fn fingerprint(servers: &[McpServerConfig]) -> String {
    format!(
        "{:x}",
        md5::compute(serde_json::to_vec(servers).unwrap_or_default())
    )
}

pub(crate) fn cli_config_entry(server: &McpServerConfig, codex: bool) -> Value {
    cli_config(server, codex)
}

fn cli_config(server: &McpServerConfig, codex: bool) -> Value {
    match server.transport {
        McpTransport::Stdio => {
            json!({"command":server.command,"args":server.args,"env":server.env})
        }
        McpTransport::Http if codex => json!({"url":server.url,"http_headers":server.headers}),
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

/// CLI adapters receive process arguments; all ACP adapters receive the same session definitions.
pub fn inject(tool: ToolKind, servers: &[McpServerConfig], args: &mut Vec<String>) -> Vec<Value> {
    if servers.is_empty() {
        return vec![];
    }
    match tool {
        ToolKind::Claude => {
            let servers: BTreeMap<_, _> = servers.iter().map(|s| (&s.name, cli_config(s, false))).collect();
            let config = json!({"mcpServers":servers}).to_string();
            if let Some(index) = args.iter().rposition(|arg| arg == "--mcp-config") { args.insert(index + 1, config); }
            else { args.extend(["--mcp-config".into(), config]); }
            vec![]
        }
        ToolKind::Codex => {
            for server in servers { args.extend(["-c".into(), format!("mcp_servers.{}={}", server.name, toml(&cli_config(server, true)))]); }
            vec![]
        }
        ToolKind::Cursor
        | ToolKind::Kiro
        | ToolKind::Qoder
        | ToolKind::Codebuddy
        | ToolKind::Antigravity
        | ToolKind::Opencode
        | ToolKind::Pi
        | ToolKind::Acp => servers.iter().map(|server| match server.transport {
            McpTransport::Stdio => json!({"name":server.name,"command":server.command,"args":server.args,"env":server.env.iter().map(|(name,value)|json!({"name":name,"value":value})).collect::<Vec<_>>()}),
            McpTransport::Http => json!({"name":server.name,"type":"http","url":server.url,"headers":server.headers.iter().map(|(name,value)|json!({"name":name,"value":value})).collect::<Vec<_>>()}),
        }).collect(),
        _ => vec![],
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
        for tool in [
            ToolKind::Claude,
            ToolKind::Codex,
            ToolKind::Cursor,
            ToolKind::Kiro,
            ToolKind::Qoder,
            ToolKind::Codebuddy,
            ToolKind::Antigravity,
            ToolKind::Opencode,
            ToolKind::Pi,
            ToolKind::Acp,
        ] {
            let mut args = vec!["--existing".into()];
            let servers = inject(tool, &[fixture()], &mut args);
            assert_eq!(args[0], "--existing");
            if matches!(tool, ToolKind::Claude | ToolKind::Codex) {
                assert!(args.join(" ").contains("probe"));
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
}
