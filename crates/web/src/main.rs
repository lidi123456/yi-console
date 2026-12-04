//! yi-web: use Yi Console from a browser.
//!
//!   yi-web [--listen 127.0.0.1:3001] [--dist app/dist] [--data <data dir>] [--yi-agentd-dir <dir>] [--token <token>]
//!          [--bots [--bundled-connectors <dir>]]  (feature `bots`, testing only: run the Bot engine here, see docs/internals/bots.md)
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
    /// Run the Bot engine here (feature `bots`, testing only)
    bots: bool,
    /// WASM connectors to treat as shipped with the app (e.g. connectors/dist)
    bundled_connectors: Option<PathBuf>,
}

fn args() -> Result<Args> {
    let mut a = Args {
        listen: "127.0.0.1:3001".into(),
        dist: PathBuf::from("app/dist"),
        data: dirs::home_dir().unwrap_or_default().join(".yi-console-web"),
        yi_agentd_dir: None,
        token: yi_link::random_id(),
        bots: false,
        bundled_connectors: None,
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
            "--bots" if cfg!(feature = "bots") => a.bots = true,
            "--bundled-connectors" | "--bundled-plugins" if cfg!(feature = "bots") => a.bundled_connectors = Some(PathBuf::from(v()?)),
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
    #[cfg(feature = "bots")]
    let _bots = if a.bots {
        std::fs::create_dir_all(&a.data)?;
        Some(yi_bots::start(&hub, &a.data, "yi-web", a.bundled_connectors.as_deref())?)
    } else {
        None
    };
    #[cfg(not(feature = "bots"))]
    let _ = a.bots;
    std::fs::create_dir_all(&a.data)?;
    let _notes = yi_notes::start(&hub, &a.data, "yi-web")?;
    let listener = TcpListener::bind(&a.listen).await?;
    println!("Yi Console Web: http://{}/?token={}", a.listen, a.token);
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
    if path.starts_with("/ws") {
        let ok = path
            .split_once('?')
            .map(|(_, q)| q.split('&').any(|kv| kv == format!("token={token}")))
            .unwrap_or(false);
        if !ok {
            return http(s, 403, "text/plain", b"bad token".to_vec()).await;
        }
        return ws(s, hub, tx).await;
    }
    // Browser tabs previewing web pages on the host (the token is the credential, see yi_client::preview)
    if let Some(rest) = path.strip_prefix("/fsv/") {
        let mut s = s;
        let mut buf = vec![0u8; 8192];
        let _ = s.read(&mut buf).await?;
        let (code, ctype, body) = match hub.serve_preview(rest).await {
            Ok((b, m)) => (200, m, b),
            Err(e) => (404, "text/plain; charset=utf-8", format!("{e:#}").into_bytes()),
        };
        let head = format!(
            "HTTP/1.1 {code} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
            if code == 200 { "OK" } else { "Not Found" },
            body.len()
        );
        s.write_all(head.as_bytes()).await?;
        s.write_all(&body).await?;
        s.flush().await?;
        return Ok(());
    }
    serve_file(s, dist, &path).await
}

async fn ws(s: TcpStream, hub: Arc<ClientHub>, tx: broadcast::Sender<Value>) -> Result<()> {
    let ws = tokio_tungstenite::accept_async(s).await?;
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
            let resp = match hub.call(&cmd, req["args"].clone()).await {
                Ok(r) => json!({ "id": id, "result": r }),
                Err(e) => {
                    let mut obj = json!({ "id": id, "error": format!("{e:#}") });
                    if let Some(code) = yi_client::error_code(&e) {
                        obj["errorCode"] = json!(code);
                    }
                    if let Some(detail) = yi_client::error_detail(&e) {
                        obj["errorDetail"] = json!(detail);
                    }
                    obj
                }
            };
            let line = if matches!(
                cmd.as_str(),
                "rpc"
            ) {
                tokio::task::spawn_blocking(move || resp.to_string())
                    .await
                    .unwrap_or_default()
            } else {
                resp.to_string()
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

async fn serve_file(mut s: TcpStream, dist: &Path, path: &str) -> Result<()> {
    // Consume the request headers
    let mut buf = vec![0u8; 8192];
    let _ = s.read(&mut buf).await?;
    let clean = path.split('?').next().unwrap_or("/");
    let rel = clean.trim_start_matches('/');
    if rel.split('/').any(|seg| seg == "..") {
        return http(s, 400, "text/plain", b"bad path".to_vec()).await;
    }
    let mut file = dist.join(if rel.is_empty() { "index.html" } else { rel });
    if !tokio::fs::metadata(&file).await.is_ok_and(|m| m.is_file()) {
        // The frontend is a single-page app; unknown paths all return index.html
        file = dist.join("index.html");
    }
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
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\n{extra}Connection: close\r\n\r\n",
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
}
