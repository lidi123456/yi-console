//! Ephemeral loopback HTTP/1.1 Range server for streaming audio/video previews
//! on platforms whose Tauri custom-scheme `ahfs://` protocol uses a non-HTTP
//! `WKURLSchemeHandler` / `AVFoundation` stack (macOS, Linux WebKitGTK, iOS).
//!
//! Security properties:
//! - Binds strictly to `127.0.0.1:0` (ephemeral OS port on loopback).
//! - Serves ONLY `GET` and `HEAD` requests.
//! - Resolves tokens via `ClientHub::previews` and strictly restricts access to
//!   `PreviewFileKind::Video | PreviewFileKind::Audio` single-file tokens (rejecting
//!   workspace roots, HTML files, inline sandboxes, images, and PDFs with 404).
//! - Validates `Host` against loopback (`127.0.0.1:<port>` / `localhost:<port>`) to
//!   prevent DNS rebinding, and rejects untrusted `Origin` headers with `403`.

use crate::api::ClientHub;
use crate::preview::{PreviewFileKind, PreviewResponse, ResolvedTarget};
use anyhow::Result;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_REQUESTS_PER_CONN: usize = 64;
const READ_TIMEOUT: Duration = Duration::from_secs(15);

pub struct MediaHttpServer {
    pub base_url: String,
    pub port: u16,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl MediaHttpServer {
    pub async fn start(hub: Weak<ClientHub>) -> Result<Arc<Self>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let base_url = format!("http://127.0.0.1:{port}/");
        let (stop, mut stop_rx) = watch::channel(false);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break };
                        let _ = stream.set_nodelay(true);
                        let Some(hub_arc) = hub.upgrade() else { break };
                        let mut conn_stop = stop_rx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = conn_stop.changed() => {}
                                _ = handle_conn(stream, port, hub_arc) => {}
                            }
                        });
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            base_url,
            port,
            stop,
            task,
        }))
    }
}

impl Drop for MediaHttpServer {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

struct ParsedRequest {
    method: String,
    path: String,
    http_10: bool,
    range: Option<String>,
    host: Option<String>,
    origin: Option<String>,
    connection_close: bool,
    has_body: bool,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn parse_request_head(head: &[u8]) -> Option<ParsedRequest> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    let http_10 = version == "HTTP/1.0";
    // Reject absolute-form proxy targets; only origin-form paths are valid here.
    if !target.starts_with('/') {
        return None;
    }

    let mut range = None;
    let mut host = None;
    let mut origin = None;
    let mut connection_close = http_10;
    let mut has_body = false;

    for line in lines {
        if line.is_empty() {
            break;
        }
        let (k, v) = line.split_once(':')?;
        let k_low = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match k_low.as_str() {
            "range" => range = Some(val.to_string()),
            "host" => host = Some(val.to_string()),
            "origin" => origin = Some(val.to_string()),
            "connection" => {
                if val.to_ascii_lowercase().contains("close") {
                    connection_close = true;
                } else if http_10 && val.to_ascii_lowercase().contains("keep-alive") {
                    connection_close = false;
                }
            }
            "content-length" => {
                if val != "0" {
                    has_body = true;
                }
            }
            "transfer-encoding" => {
                has_body = true;
            }
            _ => {}
        }
    }

    Some(ParsedRequest {
        method,
        path: target.to_string(),
        http_10,
        range,
        host,
        origin,
        connection_close,
        has_body,
    })
}

fn is_valid_loopback_host(host: &str, port: u16) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == format!("127.0.0.1:{port}")
        || h == format!("localhost:{port}")
        || h == "127.0.0.1"
        || h == "localhost"
}

fn is_trusted_origin(origin: &str) -> bool {
    let o = origin.trim();
    matches!(
        o,
        "tauri://localhost"
            | "https://tauri.localhost"
            | "http://tauri.localhost"
            | "http://localhost:1420"
            | "http://127.0.0.1:1420"
    )
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        _ => "Internal Server Error",
    }
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    head_only: bool,
    extra_headers: &str,
    keep_alive: bool,
) -> std::io::Result<()> {
    let bytes = body.as_bytes();
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let header = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: {conn}\r\n{extra_headers}\r\n",
        status_reason(status),
        bytes.len()
    );
    stream.write_all(header.as_bytes()).await?;
    if !head_only && !bytes.is_empty() {
        stream.write_all(bytes).await?;
    }
    stream.flush().await
}

async fn write_preview_response(
    stream: &mut TcpStream,
    pr: PreviewResponse,
    head_only: bool,
    allowed_origin: Option<&str>,
    keep_alive: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: {conn}\r\n",
        pr.status,
        status_reason(pr.status),
        pr.content_type,
        pr.content_length,
    );
    if pr.accept_ranges {
        head.push_str("Accept-Ranges: bytes\r\n");
    }
    if let Some(cr) = pr.content_range {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    if let Some(csp) = pr.csp {
        head.push_str(&format!("Content-Security-Policy: {csp}\r\n"));
    }
    if let Some(origin) = allowed_origin {
        head.push_str(&format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !head_only && !pr.body.is_empty() {
        stream.write_all(&pr.body).await?;
    }
    stream.flush().await
}

async fn handle_conn(mut stream: TcpStream, port: u16, hub: Arc<ClientHub>) {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];

    for req_num in 0..MAX_REQUESTS_PER_CONN {
        let head_end = loop {
            if let Some(end) = find_header_end(&buf) {
                break end;
            }
            if buf.len() >= MAX_HEAD_BYTES {
                let _ = write_simple_response(&mut stream, 400, "Header too large", false, "", false).await;
                return;
            }
            match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut tmp)).await {
                Ok(Ok(0)) => return,
                Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                _ => return,
            }
        };

        let head_bytes = buf[..head_end].to_vec();
        buf.drain(..head_end);

        let Some(req) = parse_request_head(&head_bytes) else {
            let _ = write_simple_response(&mut stream, 400, "Bad Request", false, "", false).await;
            return;
        };
        if req.has_body {
            let _ = write_simple_response(&mut stream, 400, "Request body not allowed", false, "", false).await;
            return;
        }
        if let Some(ref host) = req.host {
            if !is_valid_loopback_host(host, port) {
                let _ = write_simple_response(&mut stream, 403, "Forbidden host", false, "", false).await;
                return;
            }
        } else if !req.http_10 {
            let _ = write_simple_response(&mut stream, 400, "Missing Host header", false, "", false).await;
            return;
        }

        let allowed_origin = match req.origin.as_deref() {
            None => None,
            Some(o) if is_trusted_origin(o) => Some(o),
            Some(_) => {
                let _ = write_simple_response(&mut stream, 403, "Forbidden origin", false, "", false).await;
                return;
            }
        };

        let head_only = match req.method.as_str() {
            "GET" => false,
            "HEAD" => true,
            _ => {
                let _ = write_simple_response(
                    &mut stream,
                    405,
                    "Method Not Allowed",
                    false,
                    "Allow: GET, HEAD\r\n",
                    false,
                )
                .await;
                return;
            }
        };

        let keep_alive = !req.connection_close && req_num + 1 < MAX_REQUESTS_PER_CONN;

        // Strictly restrict this loopback HTTP server to Video / Audio single-file tokens.
        let allowed_media = matches!(
            hub.resolve_preview_target(&req.path),
            Ok(ResolvedTarget::SingleFile {
                kind: PreviewFileKind::Video | PreviewFileKind::Audio,
                ..
            })
        );
        if !allowed_media {
            if write_simple_response(&mut stream, 404, "Not Found", head_only, "", keep_alive)
                .await
                .is_err()
                || !keep_alive
            {
                return;
            }
            continue;
        }

        match hub
            .serve_preview_range(&req.path, req.range.as_deref(), head_only)
            .await
        {
            Ok(pr) => {
                if write_preview_response(&mut stream, pr, head_only, allowed_origin, keep_alive)
                    .await
                    .is_err()
                    || !keep_alive
                {
                    return;
                }
            }
            Err(_) => {
                if write_simple_response(&mut stream, 404, "Not Found", head_only, "", keep_alive)
                    .await
                    .is_err()
                    || !keep_alive
                {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn send_http(port: u16, raw_req: &str) -> (String, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(raw_req.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let sep = find_header_end(&resp).expect("valid HTTP response");
        let head = String::from_utf8_lossy(&resp[..sep]).to_string();
        let body = resp[sep..].to_vec();
        (head, body)
    }

    #[tokio::test]
    async fn media_http_server_streams_ranges_and_blocks_non_media_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let mp4_path = dir.path().join("sample.mp4");
        let mut mp4 = vec![0u8; 4096];
        mp4[..12].copy_from_slice(&[0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm']);
        for (i, b) in mp4[12..].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        std::fs::write(&mp4_path, &mp4).unwrap();

        let html_path = dir.path().join("page.html");
        std::fs::write(&html_path, "<!doctype html><html><body>hi</body></html>").unwrap();

        let hub = ClientHub::new(dir.path().to_path_buf(), None, false, Arc::new(|_| {}));
        hub.add_test_local_host();

        // 1. Issue a Video preview with httpStream=true -> starts loopback server and returns httpBase
        let res = hub
            .call(
                "preview.file",
                json!({
                    "id": "local",
                    "path": mp4_path.to_string_lossy(),
                    "kind": "video",
                    "httpStream": true
                }),
            )
            .await
            .unwrap();
        let tok = res["token"].as_str().unwrap();
        let http_base = res["httpBase"].as_str().expect("httpBase returned for httpStream video");
        let port: u16 = http_base
            .strip_prefix("http://127.0.0.1:")
            .and_then(|s| s.strip_suffix('/'))
            .unwrap()
            .parse()
            .unwrap();

        // 2. HEAD returns 200 with full Content-Length and empty body
        let (head, body) = send_http(
            port,
            &format!("HEAD /{tok}/sample.mp4 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head={head}");
        assert!(head.contains("Content-Length: 4096\r\n"), "head={head}");
        assert!(head.contains("Accept-Ranges: bytes\r\n"), "head={head}");
        assert!(body.is_empty());

        // 3. Safari/AVFoundation bytes=0-1 probe returns 206 with exact 2 bytes
        let (head, body) = send_http(
            port,
            &format!("GET /{tok}/sample.mp4 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes=0-1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 206 Partial Content\r\n"), "head={head}");
        assert!(head.contains("Content-Range: bytes 0-1/4096\r\n"), "head={head}");
        assert_eq!(body, mp4[0..2]);

        // 4. Mid-file range with trusted tauri origin echoes CORS header
        let (head, body) = send_http(
            port,
            &format!(
                "GET /{tok}/sample.mp4 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: tauri://localhost\r\nRange: bytes=100-199\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 206 Partial Content\r\n"), "head={head}");
        assert!(head.contains("Access-Control-Allow-Origin: tauri://localhost\r\n"), "head={head}");
        assert_eq!(body, mp4[100..200]);

        // 5. Untrusted Origin is rejected with 403
        let (head, _) = send_http(
            port,
            &format!(
                "GET /{tok}/sample.mp4 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "head={head}");

        // 6. Non-media (HTML) preview token is rejected with 404 on the media loopback server
        let html_res = hub
            .call(
                "preview.file",
                json!({
                    "id": "local",
                    "path": html_path.to_string_lossy(),
                    "kind": "html",
                    "httpStream": true
                }),
            )
            .await
            .unwrap();
        assert!(html_res.get("httpBase").is_none());
        let html_tok = html_res["token"].as_str().unwrap();
        let (head, _) = send_http(
            port,
            &format!("GET /{html_tok}/page.html HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "head={head}");

        // 7. POST method is rejected with 405
        let (head, _) = send_http(
            port,
            &format!("POST /{tok}/sample.mp4 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"), "head={head}");
    }
}
