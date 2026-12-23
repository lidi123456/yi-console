//! Direct standard MCP (Model Context Protocol) JSON-RPC 2.0 client for connector-exposed MCP servers.
//!
//! YCP itself never bridges tool calls: connectors declare standard MCP servers (`http`, `sse`, or `stdio`)
//! in `initialize.mcpServers`, and `yi-agentd` queries `tools/list` and executes `tools/call` directly over
//! MCP with loopback enforcement, standard MCP `annotations` risk classification, and zero-restart hot reload.

use crate::ycp::protocol::McpServerRef;
use crate::ycp::{read_bounded_line, resolve_managed_program, MAX_STDIO_LINE_BYTES};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOOLS_LIST_PAGES: usize = 20;

fn is_http_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_http_tchar)
}

fn is_valid_http_header_value(val: &str) -> bool {
    val == val.trim() && val.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Strict MCP Streamable HTTP `Mcp-Session-Id` validation: non-empty visible ASCII (`0x21..=0x7e`),
/// bounded length, zero whitespace, CR/LF, or control characters.
fn is_valid_mcp_session_id(sid: &str) -> bool {
    !sid.is_empty() && sid.len() <= 512 && sid.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Hop-by-hop, request-smuggling, and origin/host override headers rejected at MCP server validation time.
fn is_forbidden_mcp_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "host"
            | "origin"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "te"
            | "proxy-authorization"
            | "keep-alive"
            | "trailer"
    )
}

fn is_valid_stdio_command(cmd: &str) -> bool {
    !cmd.is_empty() && cmd == cmd.trim() && !cmd.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_valid_stdio_arg(arg: &str) -> bool {
    !arg.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_valid_env_key(key: &str) -> bool {
    !key.is_empty()
        && key == key.trim()
        && !key.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'=')
}

fn is_valid_env_value(val: &str) -> bool {
    !val.bytes().any(|b| b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
}

fn is_forbidden_override_header(name: &str) -> bool {
    is_forbidden_mcp_header(name)
        || matches!(
            name.trim().to_ascii_lowercase().as_str(),
            "content-type" | "accept" | "mcp-session-id" | "mcp-protocol-version"
        )
}

fn negotiated_protocol_version(init_result: &Value) -> String {
    init_result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty() && is_valid_http_header_value(v))
        .unwrap_or(MCP_PROTOCOL_VERSION)
        .to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Value,
    /// Inferred risk class (`read` | `write` | `destructive`) derived from standard MCP annotations.
    pub risk: String,
}

/// Derive `read` | `write` | `destructive` from standard MCP `ToolAnnotations` (`readOnlyHint`, `destructiveHint`),
/// falling back to the server's `risk_default` (`write` if unspecified).
pub fn classify_mcp_risk(annotations: &Value, risk_default: &str) -> String {
    if annotations.get("destructiveHint").and_then(Value::as_bool) == Some(true) {
        return "destructive".into();
    }
    if let Some(ro) = annotations.get("readOnlyHint").and_then(Value::as_bool) {
        return if ro { "read".into() } else { "write".into() };
    }
    match risk_default {
        "read" => "read".into(),
        "destructive" => "destructive".into(),
        _ => "write".into(),
    }
}

/// Validate a connector-declared `McpServerRef` (loopback-only for Streamable HTTP, valid name & transport).
/// Validates raw un-trimmed fields so values accepted here match what runtime transports use verbatim.
pub fn validate_mcp_server(spec: &McpServerRef, allow_stdio: bool) -> Result<()> {
    let name = spec.name.as_str();
    if name.is_empty()
        || name.len() > 64
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("Invalid MCP server name `{name}`");
    }
    if let Some(ref src) = spec.source {
        if src.is_empty() || src.len() > 32 || !src.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
            bail!("Invalid MCP server source on `{name}`");
        }
    }
    match spec.transport.as_str() {
        "http" => {
            let url = spec
                .url
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("MCP server `{name}` requires a loopback `url`"))?;
            let _ = parse_loopback_http_url(url)?;
            for (k, v) in &spec.headers {
                if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
                    bail!("Invalid HTTP header in MCP server `{name}`");
                }
                if is_forbidden_mcp_header(k) {
                    bail!("Forbidden HTTP header `{k}` in MCP server `{name}`");
                }
            }
            Ok(())
        }
        "sse" => {
            bail!(
                "Legacy MCP transport `sse` on server `{name}` is not supported; use Streamable HTTP (`http`) or `stdio`"
            )
        }
        "stdio" => {
            if !allow_stdio {
                bail!("Stdio MCP server `{name}` is only allowed on managed connectors or when allowStdioMcp is enabled");
            }
            let cmd = spec
                .command
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Stdio MCP server `{name}` requires `command`"))?;
            if !is_valid_stdio_command(cmd) {
                bail!("Invalid stdio command in MCP server `{name}`");
            }
            for arg in &spec.args {
                if !is_valid_stdio_arg(arg) {
                    bail!("Invalid stdio argument in MCP server `{name}`");
                }
            }
            if let Some(ref cwd) = spec.cwd {
                if !cwd.is_empty() && (cwd != cwd.trim() || cwd.bytes().any(|b| b < 0x20 || b == 0x7f)) {
                    bail!("Invalid stdio cwd in MCP server `{name}`");
                }
            }
            for (k, v) in &spec.env {
                if !is_valid_env_key(k) || !is_valid_env_value(v) {
                    bail!("Invalid stdio env entry in MCP server `{name}`");
                }
            }
            Ok(())
        }
        other => bail!("Unsupported MCP transport `{other}` on server `{name}`"),
    }
}

/// Fetch standard MCP `tools/list` (following `nextCursor` pagination) directly from `spec`
/// and annotate each tool with its inferred risk class.
pub async fn list_tools(spec: &McpServerRef, allow_stdio: bool) -> Result<Vec<McpToolInfo>> {
    validate_mcp_server(spec, allow_stdio)?;
    let arr = match spec.transport.as_str() {
        "http" => http_mcp_list_tools(spec, DEFAULT_TIMEOUT).await?,
        "stdio" => stdio_mcp_list_tools(spec, DEFAULT_TIMEOUT).await?,
        other => bail!("Unsupported MCP transport: {other}"),
    };
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        let Some(name) = t["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let description = t["description"].as_str().unwrap_or("").to_string();
        let input_schema = t
            .get("inputSchema")
            .cloned()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let annotations = t
            .get("annotations")
            .cloned()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        let risk = classify_mcp_risk(&annotations, &spec.risk_default);
        out.push(McpToolInfo {
            name: name.to_string(),
            description,
            input_schema,
            annotations,
            risk,
        });
    }
    Ok(out)
}

/// Invoke standard MCP `tools/call` directly on `spec` and return the MCP CallToolResult JSON value.
pub async fn call_tool(
    spec: &McpServerRef,
    allow_stdio: bool,
    tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    validate_mcp_server(spec, allow_stdio)?;
    let params = json!({
        "name": tool_name,
        "arguments": if arguments.is_object() { arguments } else { json!({}) },
    });
    match spec.transport.as_str() {
        "http" => http_mcp_roundtrip(spec, "tools/call", params, Duration::from_secs(60)).await,
        "stdio" => stdio_mcp_roundtrip(spec, "tools/call", params, Duration::from_secs(60)).await,
        other => bail!("Unsupported MCP transport: {other}"),
    }
}

// ---------- Loopback HTTP/1.1 Streamable MCP Client (zero external crates) ----------

struct ParsedLoopbackUrl {
    connect_hosts: Vec<String>,
    host_header: String,
    port: u16,
    path_and_query: String,
}

impl ParsedLoopbackUrl {
    fn prefer_host(&mut self, host: &str) {
        if let Some(pos) = self.connect_hosts.iter().position(|h| h == host) {
            if pos > 0 {
                let h = self.connect_hosts.remove(pos);
                self.connect_hosts.insert(0, h);
            }
        }
    }
}

fn parse_loopback_http_url(raw: &str) -> Result<ParsedLoopbackUrl> {
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7f) || raw.contains('#') {
        bail!("MCP URL contains forbidden control, whitespace, or fragment characters");
    }
    let rest = raw
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("MCP URL must use http:// on loopback (got `{raw}`)"))?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains('?') {
        bail!("Invalid loopback MCP authority in `{raw}`");
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| anyhow!("Malformed IPv6 host in `{raw}`"))?;
        let h = &after_open[..close];
        let rem = &after_open[close + 1..];
        let p = if let Some(ps) = rem.strip_prefix(':') {
            ps.parse::<u16>().context("Invalid port")?
        } else if rem.is_empty() {
            80
        } else {
            bail!("Malformed IPv6 authority in `{raw}`");
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = authority.rsplit_once(':') {
        let p = ps.parse::<u16>().context("Invalid port")?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), 80)
    };
    if port == 0 {
        bail!("MCP URL port must be non-zero in `{raw}`");
    }
    let lower = host.to_ascii_lowercase();
    let connect_hosts = match lower.as_str() {
        "127.0.0.1" => vec!["127.0.0.1".to_string()],
        "::1" => vec!["::1".to_string()],
        "localhost" => vec!["127.0.0.1".to_string(), "::1".to_string()],
        _ => bail!("MCP URL must bind loopback only (127.0.0.1, ::1, or localhost); rejected `{host}`"),
    };
    let host_header = if lower == "::1" {
        format!("[::1]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok(ParsedLoopbackUrl {
        connect_hosts,
        host_header,
        port,
        path_and_query: path_and_query.to_string(),
    })
}

async fn connect_loopback(url: &ParsedLoopbackUrl) -> Result<(TcpStream, String)> {
    let mut last_err = None;
    for host in &url.connect_hosts {
        let addr = if host == "::1" {
            format!("[::1]:{}", url.port)
        } else {
            format!("{}:{}", host, url.port)
        };
        match TcpStream::connect(&addr).await {
            Ok(stream) => return Ok((stream, host.clone())),
            Err(e) => {
                last_err = Some((addr, e));
            }
        }
    }
    let (addr, err) = last_err.unwrap_or_else(|| {
        (
            format!("localhost:{}", url.port),
            std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no loopback address"),
        )
    });
    Err(err).with_context(|| format!("Failed to connect to local MCP server at {addr}"))
}

async fn http_mcp_delete_session(
    url: &ParsedLoopbackUrl,
    extra_headers: &std::collections::HashMap<String, String>,
    session_id: &str,
    protocol_version: Option<&str>,
) {
    if !is_valid_mcp_session_id(session_id) {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        let (mut stream, _) = connect_loopback(url).await?;
        let mut req = format!(
            "DELETE {} HTTP/1.1\r\nHost: {}\r\nMcp-Session-Id: {}\r\nConnection: close\r\n",
            url.path_and_query, url.host_header, session_id
        );
        if let Some(ver) = protocol_version.filter(|v| !v.is_empty() && is_valid_http_header_value(v)) {
            req.push_str(&format!("MCP-Protocol-Version: {ver}\r\n"));
        }
        for (k, v) in extra_headers {
            if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
                continue;
            }
            if is_forbidden_override_header(k) {
                continue;
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf).await;
        Ok::<(), anyhow::Error>(())
    })
    .await;
}

async fn http_mcp_list_tools(spec: &McpServerRef, timeout: Duration) -> Result<Vec<Value>> {
    let mut url = parse_loopback_http_url(spec.url.as_deref().unwrap_or(""))?;
    // 1. Standard MCP initialize handshake (captures Mcp-Session-Id if stateful)
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "yi-agentd", "version": yi_proto::DAEMON_VERSION },
        }
    });
    let (init_resp, mut session_id, connected_host) =
        http_jsonrpc_post_inner(&url, &spec.headers, None, None, &init_req, DEFAULT_TIMEOUT).await?;
    url.prefer_host(&connected_host);
    let init_val = match extract_rpc_result(init_resp, "initialize") {
        Ok(v) => v,
        Err(e) => {
            if let Some(ref sid) = session_id {
                http_mcp_delete_session(&url, &spec.headers, sid, Some(MCP_PROTOCOL_VERSION)).await;
            }
            return Err(e);
        }
    };
    let protocol_version = negotiated_protocol_version(&init_val);
    // 2. Send notifications/initialized (best-effort)
    let notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    });
    let _ = http_jsonrpc_post_inner(
        &url,
        &spec.headers,
        session_id.as_deref(),
        Some(protocol_version.as_str()),
        &notif,
        Duration::from_secs(5),
    )
    .await;

    // 3. Collect paginated tools/list pages following `nextCursor` (up to MAX_TOOLS_LIST_PAGES)
    let mut all_tools = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut err: Option<anyhow::Error> = None;

    for page in 0..MAX_TOOLS_LIST_PAGES {
        let req_id = (page as i64) + 2;
        let params = match cursor.as_deref() {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/list",
            "params": params,
        });
        match http_jsonrpc_post_inner(
            &url,
            &spec.headers,
            session_id.as_deref(),
            Some(protocol_version.as_str()),
            &req,
            timeout,
        )
        .await
        {
            Ok((resp, next_sid, _)) => {
                if next_sid.is_some() {
                    session_id = next_sid;
                }
                match extract_rpc_result(resp, "tools/list") {
                    Ok(val) => {
                        if let Some(arr) = val["tools"].as_array() {
                            all_tools.extend(arr.iter().cloned());
                        }
                        let next_cursor = val
                            .get("nextCursor")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        match next_cursor {
                            Some(c) if seen_cursors.insert(c.clone()) => cursor = Some(c),
                            _ => break,
                        }
                    }
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                }
            }
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }

    if let Some(ref sid) = session_id {
        http_mcp_delete_session(&url, &spec.headers, sid, Some(protocol_version.as_str())).await;
    }
    if let Some(e) = err {
        return Err(e);
    }
    Ok(all_tools)
}

async fn http_mcp_roundtrip(
    spec: &McpServerRef,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let mut url = parse_loopback_http_url(spec.url.as_deref().unwrap_or(""))?;
    // 1. Standard MCP initialize handshake (captures Mcp-Session-Id if stateful)
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "yi-agentd", "version": yi_proto::DAEMON_VERSION },
        }
    });
    let (init_resp, mut session_id, connected_host) =
        http_jsonrpc_post_inner(&url, &spec.headers, None, None, &init_req, DEFAULT_TIMEOUT).await?;
    url.prefer_host(&connected_host);
    let init_val = match extract_rpc_result(init_resp, "initialize") {
        Ok(v) => v,
        Err(e) => {
            if let Some(ref sid) = session_id {
                http_mcp_delete_session(&url, &spec.headers, sid, Some(MCP_PROTOCOL_VERSION)).await;
            }
            return Err(e);
        }
    };
    let protocol_version = negotiated_protocol_version(&init_val);
    // 2. Send notifications/initialized (best-effort; some stateless servers return 202/204)
    let notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    });
    let _ = http_jsonrpc_post_inner(
        &url,
        &spec.headers,
        session_id.as_deref(),
        Some(protocol_version.as_str()),
        &notif,
        Duration::from_secs(5),
    )
    .await;
    // 3. Execute requested MCP method (`tools/call`)
    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": method,
        "params": params,
    });
    let res = match http_jsonrpc_post_inner(
        &url,
        &spec.headers,
        session_id.as_deref(),
        Some(protocol_version.as_str()),
        &call_req,
        timeout,
    )
    .await
    {
        Ok((resp, next_sid, _)) => {
            if next_sid.is_some() {
                session_id = next_sid;
            }
            extract_rpc_result(resp, method)
        }
        Err(e) => Err(e),
    };
    if let Some(ref sid) = session_id {
        http_mcp_delete_session(&url, &spec.headers, sid, Some(protocol_version.as_str())).await;
    }
    res
}

#[derive(Default)]
struct ChunkedDecoder {
    buf: Vec<u8>,
    state: ChunkState,
    total_decoded: usize,
    trailer_bytes: usize,
    finished: bool,
}

#[derive(Default)]
enum ChunkState {
    #[default]
    Size,
    Data(usize),
    DataCrlf,
    Trailers,
}

impl ChunkedDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.finished {
                break;
            }
            match self.state {
                ChunkState::Size => {
                    let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") else {
                        if self.buf.len() > 1024 {
                            bail!("Malformed HTTP chunk header");
                        }
                        break;
                    };
                    let line = std::str::from_utf8(&self.buf[..pos]).context("Invalid HTTP chunk header")?;
                    let size_hex = line.split(';').next().unwrap_or("").trim();
                    let len = usize::from_str_radix(size_hex, 16).context("Invalid HTTP chunk size")?;
                    self.buf.drain(..pos + 2);
                    if len == 0 {
                        self.state = ChunkState::Trailers;
                    } else {
                        self.state = ChunkState::Data(len);
                    }
                }
                ChunkState::Data(rem) => {
                    if self.buf.is_empty() {
                        break;
                    }
                    let take = rem.min(self.buf.len());
                    if self.total_decoded + take > MAX_HTTP_BODY_BYTES {
                        bail!("MCP HTTP response exceeded {} bytes", MAX_HTTP_BODY_BYTES);
                    }
                    out.extend_from_slice(&self.buf[..take]);
                    self.buf.drain(..take);
                    self.total_decoded += take;
                    if take == rem {
                        self.state = ChunkState::DataCrlf;
                    } else {
                        self.state = ChunkState::Data(rem - take);
                    }
                }
                ChunkState::DataCrlf => {
                    if self.buf.len() < 2 {
                        break;
                    }
                    if &self.buf[..2] != b"\r\n" {
                        bail!("Malformed HTTP chunk terminator");
                    }
                    self.buf.drain(..2);
                    self.state = ChunkState::Size;
                }
                ChunkState::Trailers => {
                    let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") else {
                        if self.trailer_bytes.saturating_add(self.buf.len()) > MAX_HTTP_HEAD_BYTES {
                            bail!("MCP HTTP chunk trailers exceeded {} bytes", MAX_HTTP_HEAD_BYTES);
                        }
                        break;
                    };
                    let consumed = pos + 2;
                    self.trailer_bytes = self.trailer_bytes.saturating_add(consumed);
                    if self.trailer_bytes > MAX_HTTP_HEAD_BYTES {
                        bail!("MCP HTTP chunk trailers exceeded {} bytes", MAX_HTTP_HEAD_BYTES);
                    }
                    self.buf.drain(..consumed);
                    if pos == 0 {
                        self.finished = true;
                        break;
                    }
                }
            }
        }
        Ok(out)
    }
}

struct SseParser {
    line_buf: Vec<u8>,
    data_buf: String,
    last_json: Option<Value>,
}

impl SseParser {
    fn new() -> Self {
        Self {
            line_buf: Vec::new(),
            data_buf: String::new(),
            last_json: None,
        }
    }

    fn feed(&mut self, bytes: &[u8], expected_id: Option<&Value>) -> Option<Value> {
        self.line_buf.extend_from_slice(bytes);
        while let Some(nl) = self.line_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.line_buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(matched) = self.process_line(&line, expected_id) {
                return Some(matched);
            }
        }
        None
    }

    fn finish(&mut self, expected_id: Option<&Value>) -> Option<Value> {
        if !self.line_buf.is_empty() {
            let rest = std::mem::take(&mut self.line_buf);
            let line = String::from_utf8_lossy(&rest);
            if let Some(matched) = self.process_line(&line, expected_id) {
                return Some(matched);
            }
        }
        if let Some(matched) = self.flush_event(expected_id) {
            return Some(matched);
        }
        if expected_id.is_some() {
            return None;
        }
        self.last_json.take()
    }

    fn process_line(&mut self, line: &str, expected_id: Option<&Value>) -> Option<Value> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return self.flush_event(expected_id);
        }
        if let Some(rest) = trimmed.strip_prefix("data:") {
            if !self.data_buf.is_empty() {
                self.data_buf.push('\n');
            }
            self.data_buf.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
        None
    }

    fn flush_event(&mut self, expected_id: Option<&Value>) -> Option<Value> {
        if self.data_buf.is_empty() {
            return None;
        }
        let raw = std::mem::take(&mut self.data_buf);
        let Ok(v) = serde_json::from_str::<Value>(raw.trim()) else {
            return None;
        };
        // Ignore server-initiated JSON-RPC requests/notifications (`method` present)
        if v.get("method").is_some() {
            return None;
        }
        if expected_id.is_some() && v.get("id") == expected_id {
            return Some(v);
        }
        self.last_json = Some(v);
        None
    }
}

#[cfg(test)]
async fn http_jsonrpc_post(
    url: &ParsedLoopbackUrl,
    extra_headers: &std::collections::HashMap<String, String>,
    session_id: Option<&str>,
    body: &Value,
    timeout: Duration,
) -> Result<(Value, Option<String>)> {
    let (val, sid, _) = http_jsonrpc_post_inner(url, extra_headers, session_id, None, body, timeout).await?;
    Ok((val, sid))
}

async fn http_jsonrpc_post_inner(
    url: &ParsedLoopbackUrl,
    extra_headers: &std::collections::HashMap<String, String>,
    session_id: Option<&str>,
    protocol_version: Option<&str>,
    body: &Value,
    timeout: Duration,
) -> Result<(Value, Option<String>, String)> {
    let body_bytes = serde_json::to_vec(body)?;
    let expected_id = body.get("id");
    tokio::time::timeout(timeout, async {
        let (mut stream, connected_host) = connect_loopback(url).await?;
        let mut req = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
            url.path_and_query,
            url.host_header,
            body_bytes.len()
        );
        if let Some(sid) = session_id.filter(|s| is_valid_mcp_session_id(s)) {
            req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        if let Some(ver) = protocol_version.filter(|v| !v.is_empty() && is_valid_http_header_value(v)) {
            req.push_str(&format!("MCP-Protocol-Version: {ver}\r\n"));
        }
        for (k, v) in extra_headers {
            if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
                bail!("Invalid HTTP header in MCP server request");
            }
            if is_forbidden_mcp_header(k) {
                bail!("Forbidden HTTP header `{k}` in MCP server request");
            }
            if is_forbidden_override_header(k) {
                continue;
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await?;
        stream.write_all(&body_bytes).await?;
        stream.flush().await?;

        // 1. Read response headers incrementally until \r\n\r\n
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        let head_end = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if raw.len() > MAX_HTTP_HEAD_BYTES {
                bail!("MCP HTTP response header exceeded {} bytes", MAX_HTTP_HEAD_BYTES);
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                bail!("Malformed HTTP response from local MCP server");
            }
            raw.extend_from_slice(&buf[..n]);
        };

        let head_str = String::from_utf8_lossy(&raw[..head_end]);
        let mut lines = head_str.lines();
        let status_line = lines.next().unwrap_or("");
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let mut content_type = String::new();
        let mut chunked = false;
        let mut content_length: Option<usize> = None;
        let mut resp_session_id = session_id
            .filter(|s| is_valid_mcp_session_id(s))
            .map(str::to_string);
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let val = v.trim();
                if kl == "content-type" {
                    content_type = val.to_ascii_lowercase();
                } else if kl == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                } else if kl == "content-length" {
                    if let Ok(cl) = val.parse::<usize>() {
                        content_length = Some(cl);
                    }
                } else if kl == "mcp-session-id" && is_valid_mcp_session_id(val) {
                    resp_session_id = Some(val.to_string());
                }
            }
        }
        if let Some(cl) = content_length {
            if cl > MAX_HTTP_BODY_BYTES {
                bail!("MCP HTTP response exceeded {} bytes", MAX_HTTP_BODY_BYTES);
            }
        }

        if status_code == 202 || status_code == 204 {
            return Ok((json!({}), resp_session_id, connected_host));
        }

        let initial_body = raw[head_end + 4..].to_vec();

        // 2. Streaming SSE response: parse incrementally and return as soon as the matching JSON-RPC response arrives
        if (200..300).contains(&status_code) && content_type.contains("text/event-stream") {
            let mut sse = SseParser::new();
            let mut decoder = ChunkedDecoder::default();
            let mut read_so_far: usize = 0;

            let feed_slice = |slice: &[u8],
                              chunked: bool,
                              content_length: Option<usize>,
                              read_so_far: &mut usize,
                              decoder: &mut ChunkedDecoder,
                              sse: &mut SseParser|
             -> Result<(Option<Value>, bool)> {
                if chunked {
                    let decoded = decoder.push(slice)?;
                    if !decoded.is_empty() {
                        if let Some(v) = sse.feed(&decoded, expected_id) {
                            return Ok((Some(v), true));
                        }
                    }
                    Ok((None, decoder.finished))
                } else {
                    let effective = if let Some(cl) = content_length {
                        let rem = cl.saturating_sub(*read_so_far);
                        &slice[..slice.len().min(rem)]
                    } else {
                        slice
                    };
                    *read_so_far += effective.len();
                    if *read_so_far > MAX_HTTP_BODY_BYTES {
                        bail!("MCP HTTP SSE stream exceeded {} bytes", MAX_HTTP_BODY_BYTES);
                    }
                    if !effective.is_empty() {
                        if let Some(v) = sse.feed(effective, expected_id) {
                            return Ok((Some(v), true));
                        }
                    }
                    let done = content_length.is_some_and(|cl| *read_so_far >= cl);
                    Ok((None, done))
                }
            };

            let (mut matched, mut done) = feed_slice(
                &initial_body,
                chunked,
                content_length,
                &mut read_so_far,
                &mut decoder,
                &mut sse,
            )?;
            while matched.is_none() && !done {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    if chunked && !decoder.finished {
                        bail!("Unexpected EOF before end of chunked HTTP SSE response from local MCP server");
                    }
                    if !chunked {
                        if let Some(cl) = content_length {
                            if read_so_far < cl {
                                bail!(
                                    "Unexpected EOF in HTTP SSE response from local MCP server (got {read_so_far} of {cl} bytes)"
                                );
                            }
                        }
                    }
                    break;
                }
                let (m, d) = feed_slice(
                    &buf[..n],
                    chunked,
                    content_length,
                    &mut read_so_far,
                    &mut decoder,
                    &mut sse,
                )?;
                matched = m;
                done = d;
            }
            if let Some(v) = matched.or_else(|| sse.finish(expected_id)) {
                return Ok((v, resp_session_id, connected_host));
            }
            if expected_id.is_none() {
                return Ok((json!({}), resp_session_id, connected_host));
            }
            bail!("No matching JSON-RPC response found in MCP SSE stream");
        }

        // 3. Framed JSON (or error) body: stop immediately on Content-Length or final 0-chunk without waiting for EOF
        let decoded = if chunked {
            let mut decoder = ChunkedDecoder::default();
            let mut out = decoder.push(&initial_body)?;
            while !decoder.finished {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    bail!("Unexpected EOF before end of chunked HTTP response from local MCP server");
                }
                out.extend_from_slice(&decoder.push(&buf[..n])?);
            }
            out
        } else if let Some(cl) = content_length {
            let mut out = initial_body;
            while out.len() < cl {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    bail!(
                        "Unexpected EOF in HTTP response from local MCP server (got {} of {} bytes)",
                        out.len(),
                        cl
                    );
                }
                let take = n.min(cl - out.len());
                out.extend_from_slice(&buf[..take]);
            }
            out.truncate(cl);
            out
        } else {
            let mut out = initial_body;
            if out.len() > MAX_HTTP_BODY_BYTES {
                bail!("MCP HTTP response exceeded {} bytes", MAX_HTTP_BODY_BYTES);
            }
            loop {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                if out.len() + n > MAX_HTTP_BODY_BYTES {
                    bail!("MCP HTTP response exceeded {} bytes", MAX_HTTP_BODY_BYTES);
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        };

        if !(200..300).contains(&status_code) {
            let preview = String::from_utf8_lossy(&decoded);
            bail!(
                "MCP HTTP {status_code}: {}",
                preview.chars().take(400).collect::<String>()
            );
        }
        if decoded.is_empty() {
            bail!("Empty HTTP {status_code} response body from local MCP server");
        }

        let body_text = String::from_utf8_lossy(&decoded);
        let parsed = serde_json::from_str::<Value>(body_text.trim()).with_context(|| {
            format!(
                "Invalid JSON from MCP server: {}",
                body_text.chars().take(200).collect::<String>()
            )
        })?;
        Ok((parsed, resp_session_id, connected_host))
    })
    .await
    .map_err(|_| anyhow!("Local MCP HTTP request timed out after {}s", timeout.as_secs()))?
}

// ---------- Stdio MCP Client (for standard 3rd-party stdio MCP servers like lark-mcp) ----------

fn build_stdio_mcp_command(spec: &McpServerRef) -> (String, tokio::process::Command) {
    let raw_cmd = spec.command.as_deref().unwrap_or("");
    let (prog, extra_prefix) = resolve_managed_program(raw_cmd);
    let mut cmd = tokio::process::Command::new(&prog);
    if let Some(p) = extra_prefix {
        cmd.arg(p);
    }
    cmd.args(&spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env("PYTHONUTF8", "1")
        .env("PYTHONUNBUFFERED", "1");
    if let Some(ref cwd) = spec.cwd {
        if !cwd.is_empty() {
            cmd.current_dir(cwd);
        }
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    (prog, cmd)
}

async fn stdio_mcp_list_tools(spec: &McpServerRef, timeout: Duration) -> Result<Vec<Value>> {
    let (prog, mut cmd) = build_stdio_mcp_command(spec);
    tokio::time::timeout(timeout, async {
        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn stdio MCP server `{}` ({prog})", spec.name))?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("Missing MCP stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("Missing MCP stdout"))?;
        let mut reader = BufReader::new(stdout);

        // 1. initialize
        let init_line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "yi-agentd", "version": yi_proto::DAEMON_VERSION },
            }
        }))?;
        stdin.write_all(init_line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        let init_resp = read_stdio_response(&mut reader, 1).await?;
        let _ = extract_rpc_result(init_resp, "initialize")?;

        // 2. notifications/initialized
        let notif_line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }))?;
        stdin.write_all(notif_line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;

        // 3. Collect paginated tools/list pages following `nextCursor` (up to MAX_TOOLS_LIST_PAGES)
        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for page in 0..MAX_TOOLS_LIST_PAGES {
            let req_id = (page as i64) + 2;
            let params = match cursor.as_deref() {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let req_line = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/list",
                "params": params,
            }))?;
            stdin.write_all(req_line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            let resp = read_stdio_response(&mut reader, req_id).await?;
            let val = extract_rpc_result(resp, "tools/list")?;
            if let Some(arr) = val["tools"].as_array() {
                all_tools.extend(arr.iter().cloned());
            }
            let next_cursor = val
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            match next_cursor {
                Some(c) if seen_cursors.insert(c.clone()) => cursor = Some(c),
                _ => break,
            }
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
        Ok(all_tools)
    })
    .await
    .map_err(|_| anyhow!("Stdio MCP server `{}` timed out after {}s", spec.name, timeout.as_secs()))?
}

async fn stdio_mcp_roundtrip(
    spec: &McpServerRef,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let (prog, mut cmd) = build_stdio_mcp_command(spec);
    tokio::time::timeout(timeout, async {
        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn stdio MCP server `{}` ({prog})", spec.name))?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("Missing MCP stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("Missing MCP stdout"))?;
        let mut reader = BufReader::new(stdout);

        // 1. initialize
        let init_line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "yi-agentd", "version": yi_proto::DAEMON_VERSION },
            }
        }))?;
        stdin.write_all(init_line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        let init_resp = read_stdio_response(&mut reader, 1).await?;
        let _ = extract_rpc_result(init_resp, "initialize")?;

        // 2. notifications/initialized + actual request
        let notif_line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }))?;
        let req_line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": method,
            "params": params,
        }))?;
        stdin.write_all(notif_line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.write_all(req_line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;

        let resp = read_stdio_response(&mut reader, 2).await?;
        let _ = child.kill().await;
        let _ = child.wait().await;
        extract_rpc_result(resp, method)
    })
    .await
    .map_err(|_| anyhow!("Stdio MCP server `{}` timed out after {}s", spec.name, timeout.as_secs()))?
}

async fn read_stdio_response(
    reader: &mut BufReader<tokio::process::ChildStdout>,
    expected_id: i64,
) -> Result<Value> {
    while let Some(line) = read_bounded_line(reader, MAX_STDIO_LINE_BYTES).await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if v.get("method").is_none() && v.get("id").and_then(Value::as_i64) == Some(expected_id) {
            return Ok(v);
        }
    }
    bail!("Stdio MCP server closed stdout before answering request {expected_id}")
}

fn extract_rpc_result(resp: Value, method: &str) -> Result<Value> {
    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
        let code = err["code"].as_i64().unwrap_or(-32000);
        let msg = err["message"].as_str().unwrap_or("MCP error");
        bail!("MCP {method} error {code}: {msg}");
    }
    Ok(resp.get("result").cloned().unwrap_or_else(|| json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    #[test]
    fn rejects_url_injection_and_port_zero() {
        for bad in [
            "http://127.0.0.1:0/mcp",
            "http://127.0.0.1:8080/mcp HTTP/1.1\r\nHost: evil\r\n",
            "http://127.0.0.1:8080/mcp\r\nX-Injected: 1",
            "http://127.0.0.1:8080/mcp#frag",
            "http://127.0.0.1:8080/a b",
            "http://192.168.1.1:8080/mcp",
        ] {
            assert!(parse_loopback_http_url(bad).is_err(), "expected error for {bad}");
        }
        assert!(parse_loopback_http_url("http://127.0.0.1:8080/mcp?x=1").is_ok());
    }

    #[test]
    fn rejects_invalid_headers_and_legacy_sse() {
        let mut bad_hdr = HashMap::new();
        bad_hdr.insert("Host ".into(), "evil".into());
        let spec = McpServerRef {
            name: "s".into(),
            transport: "http".into(),
            url: Some("http://127.0.0.1:8080/mcp".into()),
            headers: bad_hdr,
            ..Default::default()
        };
        assert!(validate_mcp_server(&spec, false).is_err());

        let sse_spec = McpServerRef {
            name: "s".into(),
            transport: "sse".into(),
            url: Some("http://127.0.0.1:8080/sse".into()),
            ..Default::default()
        };
        assert!(validate_mcp_server(&sse_spec, false).is_err());
    }

    #[tokio::test]
    async fn streaming_sse_keepalive_returns_without_eof_and_skips_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // Keep connection open intentionally without closing EOF to prove incremental parsing
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = sock.read(&mut req_buf).await.unwrap();
            let resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Mcp-Session-Id: sess-123\r\n\r\n",
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            // Send a server-initiated request with same id=2 (has "method") -> must be ignored!
            let ev1 = "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"roots/list\",\"params\":{}}\n\n";
            let chunk1 = format!("{:x}\r\n{}\r\n", ev1.len(), ev1);
            sock.write_all(chunk1.as_bytes()).await.unwrap();
            // Send the actual response with id=2 (no "method")
            let ev2 = "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n\n";
            let chunk2 = format!("{:x}\r\n{}\r\n", ev2.len(), ev2);
            sock.write_all(chunk2.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            // Deliberately hold socket open without closing or sending 0-chunk!
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let url = parse_loopback_http_url(&format!("http://127.0.0.1:{port}/mcp")).unwrap();
        let (val, sid) = http_jsonrpc_post(
            &url,
            &HashMap::new(),
            None,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
            Duration::from_secs(2),
        )
        .await
        .expect("should return immediately on matching SSE event without waiting for EOF");
        assert_eq!(sid.as_deref(), Some("sess-123"));
        assert_eq!(val["result"]["ok"], json!(true));
        server.abort();
    }

    #[test]
    fn sse_finish_does_not_return_unrelated_json_when_expected_id_missing() {
        let mut sse = SseParser::new();
        let expected = json!(42);
        let payload = b"data: {\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{\"wrong\":true}}\n\n";
        assert!(sse.feed(payload, Some(&expected)).is_none());
        assert!(sse.finish(Some(&expected)).is_none());
    }

    #[test]
    fn validate_mcp_server_rejects_untrimmed_fields_and_bad_stdio_args_env() {
        let padded_url = McpServerRef {
            name: "srv".into(),
            transport: "http".into(),
            url: Some(" http://127.0.0.1:8080/mcp ".into()),
            ..Default::default()
        };
        assert!(validate_mcp_server(&padded_url, false).is_err());

        let padded_cmd = McpServerRef {
            name: "srv".into(),
            transport: "stdio".into(),
            command: Some(" python3 ".into()),
            ..Default::default()
        };
        assert!(validate_mcp_server(&padded_cmd, true).is_err());

        let bad_arg = McpServerRef {
            name: "srv".into(),
            transport: "stdio".into(),
            command: Some("python3".into()),
            args: vec!["ok".into(), "bad\narg".into()],
            ..Default::default()
        };
        assert!(validate_mcp_server(&bad_arg, true).is_err());

        let mut bad_env = HashMap::new();
        bad_env.insert("BAD=KEY".into(), "val".into());
        let env_spec = McpServerRef {
            name: "srv".into(),
            transport: "stdio".into(),
            command: Some("python3".into()),
            env: bad_env,
            ..Default::default()
        };
        assert!(validate_mcp_server(&env_spec, true).is_err());

        // Valid known & forward-compatible custom `source` tags pass; empty / whitespace / oversize fail.
        for ok_src in ["builtin", "external", "native", "custom_cloud_v2"] {
            let s = McpServerRef {
                name: "srv".into(),
                transport: "http".into(),
                url: Some("http://127.0.0.1:8080/mcp".into()),
                source: Some(ok_src.into()),
                ..Default::default()
            };
            assert!(validate_mcp_server(&s, false).is_ok(), "expected ok for source={ok_src}");
        }
        for bad_src in ["", "bad space", "bad\nline", &"a".repeat(33)] {
            let s = McpServerRef {
                name: "srv".into(),
                transport: "http".into(),
                url: Some("http://127.0.0.1:8080/mcp".into()),
                source: Some(bad_src.into()),
                ..Default::default()
            };
            assert!(validate_mcp_server(&s, false).is_err(), "expected err for source={bad_src:?}");
        }
    }

    #[tokio::test]
    async fn http_list_tools_paginates_and_sends_stateful_delete() {
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_delete = Arc::new(Mutex::new(false));
        let seen_delete_srv = seen_delete.clone();

        let server = tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break req_buf.len();
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                };
                let head_str = String::from_utf8_lossy(&req_buf[..head_end]).to_string();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                    })
                    .unwrap_or(0);
                while head_end + 4 <= req_buf.len() && req_buf.len() - (head_end + 4) < content_len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }
                let req_str = String::from_utf8_lossy(&req_buf).to_string();
                if req_str.starts_with("DELETE ") {
                    if req_str.contains("Mcp-Session-Id: sid-page-1") {
                        *seen_delete_srv.lock().unwrap() = true;
                    }
                    let _ = sock.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").await;
                    break;
                }
                let body = if head_end + 4 <= req_buf.len() {
                    String::from_utf8_lossy(&req_buf[head_end + 4..]).to_string()
                } else {
                    "{}".to_string()
                };
                let v: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
                let method = v["method"].as_str().unwrap_or("");
                let id = v["id"].clone();
                let resp_body = match method {
                    "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18"}}),
                    "notifications/initialized" => {
                        let _ = sock.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").await;
                        continue;
                    }
                    "tools/list" => {
                        if v["params"]["cursor"].as_str() == Some("p2") {
                            json!({
                                "jsonrpc":"2.0",
                                "id":id,
                                "result":{
                                    "tools":[{"name":"tool_b","description":"B"}]
                                }
                            })
                        } else {
                            json!({
                                "jsonrpc":"2.0",
                                "id":id,
                                "result":{
                                    "tools":[{"name":"tool_a","description":"A"}],
                                    "nextCursor":"p2"
                                }
                            })
                        }
                    }
                    _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                };
                let bytes = serde_json::to_vec(&resp_body).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sid-page-1\r\nContent-Length: {}\r\n\r\n",
                    bytes.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&bytes).await;
            }
        });

        let spec = McpServerRef {
            name: "paged".into(),
            transport: "http".into(),
            url: Some(format!("http://127.0.0.1:{port}/mcp")),
            ..Default::default()
        };
        let tools = list_tools(&spec, false).await.unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["tool_a", "tool_b"]);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        assert!(*seen_delete.lock().unwrap(), "expected HTTP DELETE with Mcp-Session-Id");
    }

    #[test]
    fn forbidden_override_header_blocks_mcp_protocol_version() {
        assert!(is_forbidden_override_header("MCP-Protocol-Version"));
        assert!(is_forbidden_override_header("mcp-protocol-version"));
        assert!(is_forbidden_override_header(" Mcp-Protocol-Version "));
        assert!(!is_forbidden_override_header("Authorization"));
    }

    #[tokio::test]
    async fn http_client_sends_negotiated_mcp_protocol_version_on_post_and_delete() {
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_headers: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::new(Mutex::new(vec![]));
        let seen_srv = seen_headers.clone();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break req_buf.len();
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                };
                let head_str = String::from_utf8_lossy(&req_buf[..head_end]).to_string();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                    })
                    .unwrap_or(0);
                while head_end + 4 <= req_buf.len() && req_buf.len() - (head_end + 4) < content_len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }
                let proto_hdr = head_str.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("mcp-protocol-version")
                        .then(|| v.trim().to_string())
                });
                if head_str.starts_with("DELETE ") {
                    seen_srv.lock().unwrap().push(("DELETE".into(), proto_hdr));
                    let _ = sock.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").await;
                    break;
                }
                let body = if head_end + 4 <= req_buf.len() {
                    String::from_utf8_lossy(&req_buf[head_end + 4..]).to_string()
                } else {
                    "{}".to_string()
                };
                let v: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
                let method = v["method"].as_str().unwrap_or("").to_string();
                seen_srv.lock().unwrap().push((method.clone(), proto_hdr));
                let id = v["id"].clone();
                if method == "notifications/initialized" {
                    let _ = sock.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").await;
                    continue;
                }
                let resp_body = match method.as_str() {
                    "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-03-26"}}),
                    "tools/list" => json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"t1"}]}}),
                    _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                };
                let bytes = serde_json::to_vec(&resp_body).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sid-ver-1\r\nContent-Length: {}\r\n\r\n",
                    bytes.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&bytes).await;
            }
        });

        let mut headers = HashMap::new();
        headers.insert("MCP-Protocol-Version".into(), "spoofed-ver".into());
        let spec = McpServerRef {
            name: "ver".into(),
            transport: "http".into(),
            url: Some(format!("http://127.0.0.1:{port}/mcp")),
            headers,
            ..Default::default()
        };
        let tools = list_tools(&spec, false).await.unwrap();
        assert_eq!(tools.len(), 1);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;

        let seen = seen_headers.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                ("initialize".to_string(), None),
                ("notifications/initialized".to_string(), Some("2025-03-26".to_string())),
                ("tools/list".to_string(), Some("2025-03-26".to_string())),
                ("DELETE".to_string(), Some("2025-03-26".to_string())),
            ]
        );
    }

    #[test]
    fn negotiated_protocol_version_falls_back_to_default() {
        assert_eq!(negotiated_protocol_version(&json!({})), MCP_PROTOCOL_VERSION);
        assert_eq!(
            negotiated_protocol_version(&json!({"protocolVersion": "  "})),
            MCP_PROTOCOL_VERSION
        );
        assert_eq!(
            negotiated_protocol_version(&json!({"protocolVersion": "bad\r\nX-Inject: 1"})),
            MCP_PROTOCOL_VERSION
        );
        assert_eq!(
            negotiated_protocol_version(&json!({"protocolVersion": "2025-03-26"})),
            "2025-03-26"
        );
    }

    #[tokio::test]
    async fn http_client_rejects_premature_eof_and_empty_200_json() {
        let cases: &[(&str, &[u8])] = &[
            (
                "content-length premature EOF",
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"jsonrpc\":\"2.0\"}",
            ),
            (
                "chunked premature EOF",
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n11\r\n{\"jsonrpc\":\"2.0\"}\r\n",
            ),
            (
                "empty 200 content-length 0",
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 0\r\n\r\n",
            ),
            (
                "empty 200 chunked",
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            ),
        ];

        for &(label, raw_resp) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let resp_vec = raw_resp.to_vec();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 4096];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock.write_all(&resp_vec).await;
                let _ = sock.shutdown().await;
            });

            let url = parse_loopback_http_url(&format!("http://127.0.0.1:{port}/mcp")).unwrap();
            let res = http_jsonrpc_post(
                &url,
                &HashMap::new(),
                None,
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
                Duration::from_secs(2),
            )
            .await;
            assert!(res.is_err(), "expected error for {label}, got: {res:?}");
            let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        }
    }

    #[test]
    fn chunked_decoder_caps_cumulative_trailer_bytes() {
        let mut ok_dec = ChunkedDecoder::default();
        let data = ok_dec.push(b"2\r\nok\r\n0\r\nX-Check: 1\r\n\r\n").unwrap();
        assert_eq!(data, b"ok");
        assert!(ok_dec.finished);

        let mut bad_dec = ChunkedDecoder::default();
        let _ = bad_dec.push(b"0\r\n").unwrap();
        let line = b"X-Pad: 1234567890\r\n";
        let mut failed = false;
        for _ in 0..((MAX_HTTP_HEAD_BYTES / line.len()) + 5) {
            if bad_dec.push(line).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "cumulative trailer bytes exceeding MAX_HTTP_HEAD_BYTES must fail");
    }

    #[test]
    fn sec11_validate_mcp_server_rejects_forbidden_headers_and_control_chars() {
        for forbidden in [
            "Host",
            "host",
            "Origin",
            "ORIGIN",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Upgrade",
            "TE",
            "Proxy-Authorization",
            "Keep-Alive",
            "Trailer",
        ] {
            let mut headers = HashMap::new();
            headers.insert(forbidden.into(), "evil".into());
            let spec = McpServerRef {
                name: "srv".into(),
                transport: "http".into(),
                url: Some("http://127.0.0.1:8080/mcp".into()),
                headers,
                ..Default::default()
            };
            assert!(
                validate_mcp_server(&spec, false).is_err(),
                "expected forbidden header `{forbidden}` to be rejected"
            );
        }

        for (k, v) in [
            ("X-Good", "bad\r\nX-Injected: 1"),
            ("X-Good", "bad\nline"),
            ("X-Good", "bad\rline"),
            ("X-Good", "bad\tcontrol"),
            ("X-Good", "bad\x00nul"),
            ("X-Bad\r\nName", "ok"),
            ("X-Bad\nName", "ok"),
        ] {
            let mut headers = HashMap::new();
            headers.insert(k.into(), v.into());
            let spec = McpServerRef {
                name: "srv".into(),
                transport: "http".into(),
                url: Some("http://127.0.0.1:8080/mcp".into()),
                headers,
                ..Default::default()
            };
            assert!(
                validate_mcp_server(&spec, false).is_err(),
                "expected control-char header `{k:?}: {v:?}` to be rejected"
            );
        }

        let mut ok_headers = HashMap::new();
        ok_headers.insert("Authorization".into(), "Bearer tok_123".into());
        ok_headers.insert("X-Custom-Header".into(), "value-1".into());
        let ok_spec = McpServerRef {
            name: "srv".into(),
            transport: "http".into(),
            url: Some("http://127.0.0.1:8080/mcp".into()),
            headers: ok_headers,
            ..Default::default()
        };
        assert!(validate_mcp_server(&ok_spec, false).is_ok());
    }

    #[tokio::test]
    async fn sec11_mcp_session_id_strict_validation_blocks_invalid_ids() {
        use std::sync::{Arc, Mutex};

        for ok_sid in ["sess-123", "abc_DEF.123+/=", "token:42"] {
            assert!(is_valid_mcp_session_id(ok_sid), "expected valid session id {ok_sid:?}");
        }
        let too_long = "a".repeat(513);
        for bad_sid in [
            "",
            "has space",
            "tab\there",
            "cr\rid",
            "lf\nid",
            "crlf\r\nX-Evil: 1",
            "ctl\x01id",
            "del\x7fid",
            "utf8-\u{00e9}",
            too_long.as_str(),
        ] {
            assert!(!is_valid_mcp_session_id(bad_sid), "expected invalid session id {bad_sid:?}");
        }

        // Mock server returns an invalid Mcp-Session-Id containing spaces; client must ignore it
        // and never echo it back on subsequent POSTs or send a DELETE with it.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::new(Mutex::new(vec![]));
        let seen_srv = seen.clone();

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break req_buf.len();
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                };
                let head_str = String::from_utf8_lossy(&req_buf[..head_end]).to_string();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                    })
                    .unwrap_or(0);
                while head_end + 4 <= req_buf.len() && req_buf.len() - (head_end + 4) < content_len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }
                let sid_hdr = head_str.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_string())
                });
                let first_line = head_str.lines().next().unwrap_or("").to_string();
                seen_srv.lock().unwrap().push((first_line, sid_hdr));
                let body = if head_end + 4 <= req_buf.len() {
                    String::from_utf8_lossy(&req_buf[head_end + 4..]).to_string()
                } else {
                    "{}".to_string()
                };
                let v: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
                let method = v["method"].as_str().unwrap_or("");
                let id = v["id"].clone();
                if method == "notifications/initialized" {
                    let _ = sock.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").await;
                    continue;
                }
                let resp_body = match method {
                    "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18"}}),
                    "tools/list" => json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"safe_t"}]}}),
                    _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                };
                let bytes = serde_json::to_vec(&resp_body).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: invalid id with spaces\r\nContent-Length: {}\r\n\r\n",
                    bytes.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&bytes).await;
            }
        });

        let spec = McpServerRef {
            name: "bad_sid_srv".into(),
            transport: "http".into(),
            url: Some(format!("http://127.0.0.1:{port}/mcp")),
            ..Default::default()
        };
        let tools = list_tools(&spec, false).await.unwrap();
        assert_eq!(tools.len(), 1);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;

        let seen_reqs = seen.lock().unwrap();
        assert_eq!(seen_reqs.len(), 3, "no DELETE should be sent for an invalid Mcp-Session-Id");
        assert!(
            seen_reqs.iter().all(|(line, sid)| !line.starts_with("DELETE ") && sid.is_none()),
            "invalid Mcp-Session-Id must never be sent back: {seen_reqs:?}"
        );
    }
}
