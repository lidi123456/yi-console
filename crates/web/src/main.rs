//! yi-web: use Yi Console from a browser.
//!
//!   yi-web [--listen 127.0.0.1:3001] [--dist app/dist] [--data <data dir>] [--yi-agentd-dir <dir>] [--token <token>]
//!
//! Static files are served directly; `/ws?token=` is the channel between the frontend and ClientHub:
//!   frontend -> {"id":1,"cmd":"hosts.list","args":{}}
//!   backend -> {"id":1,"result":...} / {"id":1,"error":"..."} / {"event":{...}}
//! Only listening on 127.0.0.1 is recommended; the token keeps other web pages on the same machine from connecting.

use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use yi_client::ClientHub;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

const WEB_CHAN_CAP: usize = 256;
const WEB_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

async fn wait_web_closed(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow_and_update() {
            return;
        }
    }
}

struct Args {
    listen: String,
    dist: PathBuf,
    data: PathBuf,
    yi_agentd_dir: Option<PathBuf>,
    token: String,
}

fn args() -> Result<Args> {
    let mut a = Args {
        listen: "127.0.0.1:3001".into(),
        dist: PathBuf::from("app/dist"),
        data: dirs::home_dir().unwrap_or_default().join(".yi-console-web"),
        yi_agentd_dir: None,
        token: yi_link::random_id(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or_else(|| anyhow!("missing value for {k}"));
        match k.as_str() {
            "--listen" => a.listen = v()?,
            "--dist" => a.dist = PathBuf::from(v()?),
            "--data" => a.data = PathBuf::from(v()?),
            "--yi-agentd-dir" => a.yi_agentd_dir = Some(PathBuf::from(v()?)),
            "--token" => a.token = v()?,
            _ => return Err(anyhow!("unknown argument {k}")),
        }
    }
    Ok(a)
}

#[tokio::main]
async fn main() -> Result<()> {
    let a = args()?;
    let (tx, _) = broadcast::channel::<Value>(4096);
    let tx2 = tx.clone();
    let hub = ClientHub::new(
        a.data.clone(),
        a.yi_agentd_dir.clone(),
        true,
        Arc::new(move |v| {
            let _ = tx2.send(v);
        }),
    );
    std::fs::create_dir_all(&a.data)?;
    let _notes = yi_notes::start(&hub, &a.data, "yi-web")?;
    let listener = TcpListener::bind(&a.listen).await?;
    println!("Yi Console Web: http://{}/?token={}", a.listen, pct_encode_query(&a.token));
    let dist = Arc::new(a.dist);
    let token = Arc::new(a.token);
    loop {
        let (s, _) = listener.accept().await?;
        let (hub, tx, dist, token) = (hub.clone(), tx.clone(), dist.clone(), token.clone());
        tokio::spawn(async move {
            let _ = handle(s, hub, tx, &dist, &token).await;
        });
    }
}

fn pct_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn strip_default_port<'a>(authority: &'a str, default_port: &str) -> &'a str {
    let suffix = format!(":{default_port}");
    if let Some(rest) = authority.strip_suffix(suffix.as_str()) {
        // Ensure we only strip a real `:port` (not part of an unbracketed IPv6 literal)
        if rest.starts_with('[') && rest.ends_with(']') || !rest.contains(':') {
            return rest;
        }
    }
    authority
}

/// Validate parsed WebSocket `Host` and `Origin` headers: reject opaque (`null`), malformed, and cross-origin
/// browser requests while permitting same-origin requests (normalizing default `:80`/`:443` ports and case)
/// and non-browser WS clients that omit `Origin`.
fn ws_origin_allowed_headers(host: Option<&str>, origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let origin = origin.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some(host) = host.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    let default_port = if scheme.eq_ignore_ascii_case("http") {
        "80"
    } else if scheme.eq_ignore_ascii_case("https") {
        "443"
    } else {
        return false;
    };
    let origin_auth = rest.trim_end_matches('/');
    if origin_auth.is_empty() || origin_auth.contains(['/', '?', '#', '@']) {
        return false;
    }
    let norm_origin = strip_default_port(origin_auth, default_port);
    let norm_host = strip_default_port(host, default_port);
    norm_origin.eq_ignore_ascii_case(norm_host)
}

fn ws_token_matches(query: Option<&str>, expected_token: &str) -> bool {
    query
        .map(|q| {
            q.split('&').any(|kv| {
                kv.split_once('=').is_some_and(|(k, v)| {
                    k == "token" && ct_eq(yi_client::preview::pct_decode(v).as_bytes(), expected_token.as_bytes())
                })
            })
        })
        .unwrap_or(false)
}

async fn handle(
    s: TcpStream,
    hub: Arc<ClientHub>,
    tx: broadcast::Sender<Value>,
    dist: &Path,
    token: &str,
) -> Result<()> {
    let mut peek = [0u8; 4096];
    let n = s.peek(&mut peek).await?;
    let head = String::from_utf8_lossy(&peek[..n]).to_string();
    let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
    if path == "/ws" || path.starts_with("/ws?") || path.starts_with("/ws/") {
        return ws(s, hub, tx, token).await;
    }
    // Browser tabs, media streams, and sandboxed chat embeds (the token is the credential, see yi_client::preview)
    if let Some(rest) = path.strip_prefix("/fsv/") {
        let mut s = s;
        let raw_head = read_http_request_head(&mut s).await?;
        let head_str = String::from_utf8_lossy(&raw_head);
        let mut lines = head_str.split("\r\n");
        let req_line = lines.next().unwrap_or("");
        let method = req_line.split_whitespace().next().unwrap_or("GET");
        let head_only = method.eq_ignore_ascii_case("HEAD");
        let range = lines.find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case("range").then(|| v.trim().to_string())
        });
        let (code, reason, ctype, content_len, accept_ranges, content_range, csp, body) =
            match hub.serve_preview_range(rest, range.as_deref(), head_only).await {
                Ok(pr) => {
                    let reason = match pr.status {
                        200 => "OK",
                        206 => "Partial Content",
                        416 => "Range Not Satisfiable",
                        _ => "OK",
                    };
                    (
                        pr.status,
                        reason,
                        pr.content_type,
                        pr.content_length,
                        pr.accept_ranges,
                        pr.content_range,
                        pr.csp,
                        pr.body,
                    )
                }
                Err(e) => {
                    let msg = format!("{e:#}").into_bytes();
                    let len = msg.len() as u64;
                    (
                        404,
                        "Not Found",
                        "text/plain; charset=utf-8".to_string(),
                        len,
                        false,
                        None,
                        None,
                        if head_only { Vec::new() } else { msg },
                    )
                }
            };
        let mut head = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {content_len}\r\nCache-Control: no-cache\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n"
        );
        if accept_ranges {
            head.push_str("Accept-Ranges: bytes\r\n");
        }
        if let Some(cr) = content_range {
            head.push_str(&format!("Content-Range: {cr}\r\n"));
        }
        if let Some(csp) = csp {
            head.push_str(&format!("Content-Security-Policy: {csp}\r\n"));
        }
        head.push_str("Connection: close\r\n\r\n");
        s.write_all(head.as_bytes()).await?;
        if !head_only && !body.is_empty() {
            s.write_all(&body).await?;
        }
        s.flush().await?;
        return Ok(());
    }
    serve_file(s, dist, &path).await
}

/// Read complete HTTP request headers up to `\r\n\r\n` (capped at 16 KiB) so TCP fragmentation never truncates `Range:`.
async fn read_http_request_head(s: &mut TcpStream) -> Result<Vec<u8>> {
    const MAX_HEAD: usize = 16 * 1024;
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    while buf.len() < MAX_HEAD {
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut tmp))
            .await
            .map_err(|_| anyhow!("HTTP header read timeout"))??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    Ok(buf)
}

async fn ws(s: TcpStream, hub: Arc<ClientHub>, tx: broadcast::Sender<Value>, token: &str) -> Result<()> {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::StatusCode;

    let expected = token.to_string();
    let reject = |msg: &str| -> ErrorResponse {
        let mut r = ErrorResponse::new(Some(msg.to_string()));
        *r.status_mut() = StatusCode::FORBIDDEN;
        r
    };
    // Validate Origin, Host, and query token on the COMPLETE parsed HTTP upgrade request
    // (immune to >4KB query padding pushing `Origin:` past a fixed-size peek buffer).
    let ws = match tokio_tungstenite::accept_hdr_async(s, move |req: &Request, resp: Response| {
        if req.headers().get_all("host").iter().count() > 1
            || req.headers().get_all("origin").iter().count() > 1
        {
            return Err(reject("ambiguous headers"));
        }
        let host = req.headers().get("host").and_then(|v| v.to_str().ok());
        let origin = match req.headers().get("origin") {
            None => None,
            Some(v) => match v.to_str() {
                Ok(s) => Some(s),
                Err(_) => return Err(reject("forbidden origin")),
            },
        };
        if !ws_origin_allowed_headers(host, origin) {
            return Err(reject("forbidden origin"));
        }
        if !ws_token_matches(req.uri().query(), &expected) {
            return Err(reject("bad token"));
        }
        Ok(resp)
    })
    .await
    {
        Ok(ws) => ws,
        Err(_) => return Ok(()),
    };
    let (mut sink, mut stream) = ws.split();
    let (resp_tx, mut resp_rx) = mpsc::channel::<String>(WEB_CHAN_CAP);
    let (ev_tx, mut ev_rx) = mpsc::channel::<String>(WEB_CHAN_CAP);
    let (close_tx, mut close_rx) = watch::channel(false);
    let mut events = tx.subscribe();
    let close_tx_f = close_tx.clone();
    let mut close_rx_f = close_rx.clone();
    let fwd = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = wait_web_closed(&mut close_rx_f) => break,
                res = events.recv() => match res {
                    Ok(v) => {
                        match ev_tx.try_send(json!({ "event": v }).to_string()) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_))
                            | Err(mpsc::error::TrySendError::Closed(_)) => {
                                let _ = close_tx_f.send(true);
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = close_tx_f.send(true);
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
    });
    let close_tx_w = close_tx.clone();
    let mut close_rx_w = close_rx.clone();
    let writer = tokio::spawn(async move {
        let mut resp_open = true;
        let mut ev_open = true;
        while resp_open || ev_open {
            let m = tokio::select! {
                biased;
                _ = wait_web_closed(&mut close_rx_w) => break,
                r = resp_rx.recv(), if resp_open => match r {
                    Some(m) => m,
                    None => {
                        resp_open = false;
                        continue;
                    }
                },
                e = ev_rx.recv(), if ev_open => match e {
                    Some(m) => m,
                    None => {
                        ev_open = false;
                        continue;
                    }
                },
            };
            if !matches!(tokio::time::timeout(WEB_WRITE_TIMEOUT, sink.send(Message::Text(m.into()))).await, Ok(Ok(()))) {
                let _ = close_tx_w.send(true);
                break;
            }
        }
    });
    loop {
        let msg = tokio::select! {
            biased;
            _ = wait_web_closed(&mut close_rx) => break,
            m = stream.next() => match m {
                Some(Ok(msg)) => msg,
                Some(Err(_)) | None => break,
            },
        };
        let Message::Text(t) = msg else { continue };
        let Ok(req) = serde_json::from_str::<Value>(&t) else {
            continue;
        };
        let (hub, out) = (hub.clone(), resp_tx.clone());
        tokio::spawn(async move {
            let id = req["id"].clone();
            let cmd = req["cmd"].as_str().unwrap_or("").to_string();
            let line = match hub.call_raw(&cmd, req["args"].clone()).await {
                Ok(raw) => {
                    // Stitch the pre-serialized JSON response directly without building a `Value` DOM.
                    let id_str = serde_json::to_string(&id).unwrap_or_else(|_| "null".into());
                    let mut s = String::with_capacity(id_str.len() + raw.len() + 24);
                    s.push_str(r#"{"id":"#);
                    s.push_str(&id_str);
                    s.push_str(r#","result":"#);
                    s.push_str(&raw);
                    s.push('}');
                    s
                }
                Err(e) => {
                    let mut obj = json!({ "id": id, "error": format!("{e:#}") });
                    if let Some(code) = yi_client::error_code(&e) {
                        obj["errorCode"] = json!(code);
                    }
                    if let Some(detail) = yi_client::error_detail(&e) {
                        obj["errorDetail"] = json!(detail);
                    }
                    obj.to_string()
                }
            };
            if !line.is_empty() {
                let _ = out.send(line).await;
            }
        });
    }
    let _ = close_tx.send(true);
    fwd.abort();
    writer.abort();
    Ok(())
}

fn mime(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "json" | "webmanifest" => "application/json",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// The app's Content-Security-Policy, the same one Tauri sends (`app.security.csp` in tauri.conf.json), plus
/// `frame-ancestors`, which only a header can carry: other sites must not frame the page that holds the token.
/// Sent on the app's HTML only; host files under /fsv/ are previewed in a sandboxed frame and keep their own rules.
fn csp() -> &'static str {
    static CSP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CSP.get_or_init(|| {
        let conf: Value = serde_json::from_str(include_str!("../../../app/src-tauri/tauri.conf.json")).expect("tauri.conf.json");
        let map = conf["app"]["security"]["csp"].as_object().expect("app.security.csp is a directive map");
        let mut parts: Vec<String> = map
            .iter()
            .map(|(k, v)| match v {
                Value::Array(a) => format!("{k} {}", a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")),
                v => format!("{k} {}", v.as_str().unwrap_or_default()),
            })
            .collect();
        // tauri.conf.json carries it too now (the desktop app's native web tabs must not frame the app)
        if !map.contains_key("frame-ancestors") {
            parts.push("frame-ancestors 'none'".into());
        }
        parts.join("; ")
    })
}

/// Resolve a URL request path strictly inside `dist`, rejecting traversal (`..`),
/// Windows separators (`\`), drive prefixes (`C:`), NUL bytes, and symlink escapes.
fn resolve_dist_path(dist: &Path, path: &str) -> std::result::Result<PathBuf, ()> {
    let clean = path.split(['?', '#']).next().unwrap_or("/");
    let rel = clean.trim_start_matches('/');
    if rel.is_empty() {
        return Ok(dist.join("index.html"));
    }
    let mut out = dist.to_path_buf();
    for raw_seg in rel.split('/') {
        let seg = yi_client::preview::pct_decode(raw_seg);
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".."
            || seg.contains(['\\', '/', ':', '\0'])
            || !matches!(
                Path::new(&seg).components().collect::<Vec<_>>().as_slice(),
                [std::path::Component::Normal(_)]
            )
        {
            return Err(());
        }
        out.push(&seg);
    }
    if out == dist {
        return Ok(dist.join("index.html"));
    }
    Ok(out)
}

async fn serve_file(mut s: TcpStream, dist: &Path, path: &str) -> Result<()> {
    // Consume the request headers
    let mut buf = vec![0u8; 8192];
    let _ = s.read(&mut buf).await?;
    let Ok(mut file) = resolve_dist_path(dist, path) else {
        return http(s, 400, "text/plain", b"bad path".to_vec()).await;
    };
    let dist_canon = tokio::fs::canonicalize(dist).await.unwrap_or_else(|_| dist.to_path_buf());
    let resolved = match tokio::fs::metadata(&file).await {
        Ok(m) if m.is_file() => tokio::fs::canonicalize(&file)
            .await
            .ok()
            .filter(|c| c.starts_with(&dist_canon)),
        _ => None,
    };
    file = match resolved {
        Some(c) => c,
        // Never serve SPA `index.html` (`200 OK text/html`) for missing static asset subtrees
        None if path.starts_with("/pdfjs-assets/")
            || path.starts_with("/excalidraw-assets/")
            || path.starts_with("/assets/") =>
        {
            return http(s, 404, "text/plain", b"asset not found".to_vec()).await;
        }
        // The frontend is a single-page app; unknown safe routes return canonical index.html inside dist
        None => match tokio::fs::canonicalize(dist.join("index.html"))
            .await
            .ok()
            .filter(|c| c.starts_with(&dist_canon))
        {
            Some(c) => c,
            None => return http(s, 404, "text/plain", b"not found (build the frontend first)".to_vec()).await,
        },
    };
    match tokio::fs::read(&file).await {
        Ok(body) => {
            let ctype = mime(&file);
            let extra = if ctype.starts_with("text/html") { format!("Content-Security-Policy: {}\r\n", csp()) } else { String::new() };
            respond(s, 200, ctype, &extra, body).await
        }
        Err(_) => http(s, 404, "text/plain", b"not found (build the frontend first)".to_vec()).await,
    }
}

async fn http(s: TcpStream, code: u16, ctype: &str, body: Vec<u8>) -> Result<()> {
    respond(s, code, ctype, "", body).await
}

/// `extra`: additional header lines, each ending in \r\n
async fn respond(mut s: TcpStream, code: u16, ctype: &str, extra: &str, body: Vec<u8>) -> Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Not Found",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(&body).await?;
    s.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn csp_comes_from_tauri_conf() {
        let p = super::csp();
        assert!(p.starts_with("default-src 'self'") || p.contains("default-src 'self'"));
        assert!(p.contains("script-src 'self'"));
        assert_eq!(p.matches("frame-ancestors 'none'").count(), 1);
        assert!(!p.contains("unsafe-eval"));
    }

    #[test]
    fn resolve_dist_path_blocks_traversal_and_drive_prefixes() {
        let dist = std::path::Path::new("/srv/dist");
        assert!(super::resolve_dist_path(dist, "/C:/Windows/win.ini").is_err());
        assert!(super::resolve_dist_path(dist, r"/..\..\Cargo.toml").is_err());
        assert!(super::resolve_dist_path(dist, "/%2e%2e/Cargo.toml").is_err());
        assert!(super::resolve_dist_path(dist, "/%5c..%5cCargo.toml").is_err());
        assert_eq!(super::resolve_dist_path(dist, "/").unwrap(), dist.join("index.html"));
        assert_eq!(super::resolve_dist_path(dist, "/assets/app.js?v=1").unwrap(), dist.join("assets").join("app.js"));
    }

    #[test]
    fn ws_origin_policy_query_encoding_and_ct_eq() {
        // Non-browser client (no Origin header) is allowed
        assert!(super::ws_origin_allowed_headers(Some("127.0.0.1:3001"), None));
        // Same-origin browser request is allowed, including default port normalization and uppercase scheme
        assert!(super::ws_origin_allowed_headers(Some("127.0.0.1:3001"), Some("http://127.0.0.1:3001")));
        assert!(super::ws_origin_allowed_headers(Some("example.com:443"), Some("HTTPS://EXAMPLE.COM")));
        assert!(super::ws_origin_allowed_headers(Some("example.com"), Some("HTTP://example.com:80")));
        // Sandboxed iframe (`Origin: null`), cross-origin, and missing Host are rejected
        assert!(!super::ws_origin_allowed_headers(Some("127.0.0.1:3001"), Some("null")));
        assert!(!super::ws_origin_allowed_headers(Some("127.0.0.1:3001"), Some("https://evil.example")));
        assert!(!super::ws_origin_allowed_headers(None, Some("http://127.0.0.1:3001")));
        assert!(super::ws_token_matches(Some("foo=1&token=a%2Bb"), "a+b"));
        assert!(!super::ws_token_matches(Some("token=wrong"), "a+b"));
        assert_eq!(super::pct_encode_query("a+b&c=d#e f"), "a%2Bb%26c%3Dd%23e%20f");
        assert!(super::ct_eq(b"secret-token", b"secret-token"));
        assert!(!super::ct_eq(b"secret-token", b"secret-tokeN"));
        assert!(!super::ct_eq(b"short", b"longer"));
        assert_eq!(super::mime(std::path::Path::new("assets/owl.webp")), "image/webp");
        assert_eq!(super::mime(std::path::Path::new("assets/photo.jpg")), "image/jpeg");
    }

    #[tokio::test]
    async fn ws_rejects_null_origin_past_4kb_query_padding() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = std::env::temp_dir().join(format!("yi-web-ws-origin-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let hub = yi_client::ClientHub::new(
            dir.clone(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
        );
        let (tx, _) = tokio::sync::broadcast::channel::<serde_json::Value>(8);
        let dist = dir.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (s, _) = listener.accept().await.unwrap();
                let _ = super::handle(s, hub.clone(), tx.clone(), &dist, "sec+tok").await;
            }
        });

        // 1) Pad query string past 4096 bytes so `Origin: null` sits beyond the initial `peek` buffer
        let pad = "a".repeat(4200);
        let req = format!(
            "GET /ws?token=sec%2Btok&pad={pad} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: null\r\n\r\n"
        );
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let _ = client.read_to_end(&mut resp).await;
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            resp_str.starts_with("HTTP/1.1 403"),
            "expected 403 Forbidden for Origin: null after >4KB query padding, got: {resp_str}"
        );

        // 2) Duplicate Origin headers must also be rejected with 403
        let req2 = format!(
            "GET /ws?token=sec%2Btok HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: http://{addr}\r\nOrigin: https://evil.example\r\n\r\n"
        );
        let mut client2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        client2.write_all(req2.as_bytes()).await.unwrap();
        let mut resp2 = Vec::new();
        let _ = client2.read_to_end(&mut resp2).await;
        let resp2_str = String::from_utf8_lossy(&resp2);
        assert!(
            resp2_str.starts_with("HTTP/1.1 403"),
            "expected 403 Forbidden for duplicate Origin headers, got: {resp2_str}"
        );
        srv.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fsv_omits_wildcard_cors_and_emits_sandbox_csp() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = std::env::temp_dir().join(format!("yi-web-fsv-csp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let svg_path = dir.join("diagram.svg");
        std::fs::write(
            &svg_path,
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
        )
        .unwrap();

        let hub = yi_client::ClientHub::new(
            dir.clone(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
        );
        hub.call(
            "hosts.save",
            serde_json::json!({
                "host": {
                    "id": "local",
                    "name": "Local",
                    "kind": "local",
                    "autoConnect": false
                }
            }),
        )
        .await
        .unwrap();
        let issued = hub
            .call(
                "preview.file",
                serde_json::json!({
                    "id": "local",
                    "path": svg_path.display().to_string(),
                    "kind": "image"
                }),
            )
            .await
            .unwrap();
        let token = issued["token"].as_str().unwrap().to_string();

        let (tx, _) = tokio::sync::broadcast::channel::<serde_json::Value>(8);
        let dist = dir.clone();
        let srv = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let _ = super::handle(s, hub, tx, &dist, "tok").await;
        });

        let req = format!(
            "GET /fsv/{token}/diagram.svg HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        );
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let _ = client.read_to_end(&mut resp).await;
        let resp_str = String::from_utf8_lossy(&resp);
        let (headers, _) = resp_str.split_once("\r\n\r\n").expect("valid HTTP response");
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "headers={headers}");
        assert!(
            !headers.to_ascii_lowercase().contains("access-control-allow-origin"),
            "unexpected wildcard CORS header on /fsv/: {headers}"
        );
        assert!(
            headers.contains("Content-Security-Policy: sandbox; default-src 'none'"),
            "expected restrictive sandbox CSP on /fsv/ svg response: {headers}"
        );
        srv.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
