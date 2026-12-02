//! Short-lived authenticated local proxy for Chrome DevTools.
//!
//! Instead of launching Chrome with `--remote-allow-origins=*`, each desktop DevTools request
//! opens an ephemeral loopback listener gated by a random URL token (`/dt/<token>/devtools/...`),
//! strictly enforces `Origin` matching our local listener and the session's target tab id on
//! WebSocket upgrades, rewrites `Host`/`Origin` for upstream Chrome (including SSH port-forwards),
//! and revokes itself automatically once idle or closed.

use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::forward::Opener;

const MAX_HEAD_BYTES: usize = 16 * 1024;
const UNUSED_TTL: Duration = Duration::from_secs(60);
const IDLE_AFTER_WS_TTL: Duration = Duration::from_secs(15);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub struct DevToolsProxy {
    pub url: String,
    pub local_port: u16,
    closed: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
    reaper: Option<tokio::task::JoinHandle<()>>,
    stop: Option<watch::Sender<bool>>,
}

impl DevToolsProxy {
    pub async fn start(remote_port: u16, target_id: String, open: Opener) -> Result<Arc<Self>> {
        let target_id = target_id.trim().to_string();
        if target_id.is_empty()
            || !target_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(yi_proto::AppError::coded(
                yi_proto::error_codes::INVALID_PARAMS,
                "devtools.invalidTargetId",
                "Invalid DevTools target ID",
            )
            .into());
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_port = listener.local_addr()?.port();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let url = format!(
            "http://127.0.0.1:{local_port}/dt/{token}/devtools/inspector.html?ws=127.0.0.1:{local_port}/dt/{token}/devtools/page/{target_id}"
        );

        let (stop_tx, stop_rx) = watch::channel(false);
        let closed = Arc::new(AtomicBool::new(false));
        let active_ws = Arc::new(AtomicUsize::new(0));
        let ever_ws = Arc::new(AtomicBool::new(false));
        let last_activity = Arc::new(AtomicU64::new(now_ms()));

        let closed_l = closed.clone();
        let active_ws_l = active_ws.clone();
        let ever_ws_l = ever_ws.clone();
        let last_l = last_activity.clone();
        let token_l = token.clone();
        let target_l = target_id.clone();
        let mut stop_l = stop_rx.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_l.changed() => break,
                    res = listener.accept() => {
                        let Ok((tcp, _)) = res else { break };
                        let _ = tcp.set_nodelay(true);
                        let token = token_l.clone();
                        let target_id = target_l.clone();
                        let open = open.clone();
                        let active_ws = active_ws_l.clone();
                        let ever_ws = ever_ws_l.clone();
                        let last = last_l.clone();
                        let mut stop_c = stop_l.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = stop_c.changed() => {}
                                _ = handle_conn(tcp, local_port, remote_port, &token, &target_id, open, active_ws, ever_ws, last) => {}
                            }
                        });
                    }
                }
            }
            closed_l.store(true, Ordering::SeqCst);
        });

        let stop_r = stop_tx.clone();
        let closed_r = closed.clone();
        let reaper = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if *stop_r.borrow() || closed_r.load(Ordering::SeqCst) {
                    break;
                }
                if active_ws.load(Ordering::SeqCst) > 0 {
                    last_activity.store(now_ms(), Ordering::Relaxed);
                    continue;
                }
                let idle = now_ms().saturating_sub(last_activity.load(Ordering::Relaxed));
                let ttl = if ever_ws.load(Ordering::SeqCst) {
                    IDLE_AFTER_WS_TTL
                } else {
                    UNUSED_TTL
                };
                if idle >= ttl.as_millis() as u64 {
                    closed_r.store(true, Ordering::SeqCst);
                    let _ = stop_r.send(true);
                    break;
                }
            }
        });

        Ok(Arc::new(Self {
            url,
            local_port,
            closed,
            task: Some(task),
            reaper: Some(reaper),
            stop: Some(stop_tx),
        }))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl Drop for DevToolsProxy {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(s) = self.stop.take() {
            let _ = s.send(true);
        }
        if let Some(t) = self.task.take() {
            t.abort();
        }
        if let Some(t) = self.reaper.take() {
            t.abort();
        }
    }
}

async fn reject(mut tcp: TcpStream, code: &str, msg: &str) {
    let body = format!("{msg}\n");
    let resp = format!(
        "HTTP/1.1 {code}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tcp.write_all(resp.as_bytes()).await;
    let _ = tcp.shutdown().await;
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

#[allow(clippy::too_many_arguments)]
async fn handle_conn(
    mut tcp: TcpStream,
    local_port: u16,
    remote_port: u16,
    token: &str,
    target_id: &str,
    open: Opener,
    active_ws: Arc<AtomicUsize>,
    ever_ws: Arc<AtomicBool>,
    last_activity: Arc<AtomicU64>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        if let Some(end) = find_head_end(&buf) {
            break end;
        }
        if buf.len() >= MAX_HEAD_BYTES {
            reject(tcp, "431 Request Header Fields Too Large", "Header too large").await;
            return Ok(());
        }
        let n = tokio::time::timeout(Duration::from_secs(10), tcp.read(&mut chunk))
            .await
            .map_err(|_| anyhow!("read timeout"))??;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head_str = std::str::from_utf8(&buf[..head_end - 4])
        .map_err(|_| anyhow!("invalid utf-8 header"))?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if parts.next().is_some() || !matches!(method, "GET" | "HEAD") || !version.starts_with("HTTP/1.") {
        reject(tcp, "403 Forbidden", "Method or protocol rejected").await;
        return Ok(());
    }

    let prefix = format!("/dt/{token}");
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    let Some(stripped_path) = path.strip_prefix(&prefix) else {
        reject(tcp, "403 Forbidden", "Invalid or missing DevTools token").await;
        return Ok(());
    };
    if !stripped_path.starts_with("/devtools/")
        || stripped_path.contains("..")
        || stripped_path.contains('\\')
        || stripped_path.contains('\0')
    {
        reject(tcp, "403 Forbidden", "Invalid DevTools path").await;
        return Ok(());
    }

    let mut headers: Vec<(&str, &str)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            reject(tcp, "400 Bad Request", "Malformed header").await;
            return Ok(());
        };
        headers.push((k.trim(), v.trim()));
    }

    let expected_local_origin = format!("http://127.0.0.1:{local_port}");
    let is_upgrade = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket"));
    let origin_hdr = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
        .map(|(_, v)| *v);

    if let Some(org) = origin_hdr {
        if org != expected_local_origin {
            reject(tcp, "403 Forbidden", "Origin rejected").await;
            return Ok(());
        }
    }

    let expected_ws_path = format!("/devtools/page/{target_id}");
    if is_upgrade {
        if origin_hdr != Some(expected_local_origin.as_str()) || stripped_path != expected_ws_path {
            reject(tcp, "403 Forbidden", "Unauthorized DevTools target").await;
            return Ok(());
        }
    }

    let upstream_target = match query {
        Some(q) => format!("{stripped_path}?{q}"),
        None => stripped_path.to_string(),
    };
    let mut rebuilt = format!("{method} {upstream_target} {version}\r\nHost: 127.0.0.1:{remote_port}\r\n");
    for (k, v) in &headers {
        if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("origin") {
            continue;
        }
        if !is_upgrade && (k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("proxy-connection")) {
            continue;
        }
        rebuilt.push_str(k);
        rebuilt.push_str(": ");
        rebuilt.push_str(v);
        rebuilt.push_str("\r\n");
    }
    if is_upgrade {
        rebuilt.push_str(&format!("Origin: http://127.0.0.1:{remote_port}\r\n"));
    } else {
        rebuilt.push_str("Connection: close\r\n");
    }
    rebuilt.push_str("\r\n");

    let Ok((mut rr, mut rw)) = open().await else {
        reject(tcp, "502 Bad Gateway", "Upstream DevTools unavailable").await;
        return Ok(());
    };

    last_activity.store(now_ms(), Ordering::Relaxed);
    struct WsGuard(Arc<AtomicUsize>, Arc<AtomicU64>);
    impl Drop for WsGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
            self.1.store(now_ms(), Ordering::Relaxed);
        }
    }
    let _ws_guard = if is_upgrade {
        ever_ws.store(true, Ordering::SeqCst);
        active_ws.fetch_add(1, Ordering::SeqCst);
        Some(WsGuard(active_ws.clone(), last_activity.clone()))
    } else {
        None
    };

    rw.write_all(rebuilt.as_bytes()).await?;
    if head_end < buf.len() {
        rw.write_all(&buf[head_end..]).await?;
    }
    rw.flush().await?;

    let (mut tr, mut tw) = tcp.into_split();
    let up = async {
        let _ = tokio::io::copy(&mut tr, &mut rw).await;
        let _ = rw.shutdown().await;
    };
    let down = async {
        let _ = tokio::io::copy(&mut rr, &mut tw).await;
        let _ = tw.shutdown().await;
    };
    tokio::join!(up, down);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forward::{BoxR, BoxW};

    async fn read_http_response(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        while let Ok(n) = stream.read(&mut tmp).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn proxy_enforces_token_origin_target_and_rewrites_headers() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    loop {
                        let Ok(n) = s.read(&mut tmp).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if find_head_end(&buf).is_some() {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf).into_owned();
                    if req.contains("Upgrade: websocket") {
                        let ok = req.contains(&format!("Host: 127.0.0.1:{up_port}"))
                            && req.contains(&format!("Origin: http://127.0.0.1:{up_port}"))
                            && req.starts_with("GET /devtools/page/PAGE_1 HTTP/1.1");
                        let resp = if ok {
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                        } else {
                            "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n"
                        };
                        let _ = s.write_all(resp.as_bytes()).await;
                    } else {
                        let body = req;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    }
                    let _ = s.shutdown().await;
                });
            }
        });

        let opener: Opener = Arc::new(move || {
            Box::pin(async move {
                let s = TcpStream::connect(("127.0.0.1", up_port)).await?;
                let (r, w) = s.into_split();
                Ok((Box::new(r) as BoxR, Box::new(w) as BoxW))
            })
        });

        let proxy = DevToolsProxy::start(up_port, "PAGE_1".into(), opener).await.unwrap();
        let lp = proxy.local_port;
        let token = proxy
            .url
            .split("/dt/")
            .nth(1)
            .unwrap()
            .split('/')
            .next()
            .unwrap()
            .to_string();

        // 1. Missing/invalid token -> 403
        let mut c1 = TcpStream::connect(("127.0.0.1", lp)).await.unwrap();
        c1.write_all(b"GET /devtools/inspector.html HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        assert!(read_http_response(&mut c1).await.starts_with("HTTP/1.1 403"));

        // 2. Foreign Origin on WebSocket -> 403
        let mut c2 = TcpStream::connect(("127.0.0.1", lp)).await.unwrap();
        let req2 = format!(
            "GET /dt/{token}/devtools/page/PAGE_1 HTTP/1.1\r\nHost: 127.0.0.1:{lp}\r\nOrigin: https://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
        );
        c2.write_all(req2.as_bytes()).await.unwrap();
        assert!(read_http_response(&mut c2).await.starts_with("HTTP/1.1 403"));

        // 3. Wrong WebSocket target -> 403
        let mut c3 = TcpStream::connect(("127.0.0.1", lp)).await.unwrap();
        let req3 = format!(
            "GET /dt/{token}/devtools/browser/OTHER HTTP/1.1\r\nHost: 127.0.0.1:{lp}\r\nOrigin: http://127.0.0.1:{lp}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
        );
        c3.write_all(req3.as_bytes()).await.unwrap();
        assert!(read_http_response(&mut c3).await.starts_with("HTTP/1.1 403"));

        // 4. Valid HTTP asset -> stripped token + rewritten Host + Connection: close
        let mut c4 = TcpStream::connect(("127.0.0.1", lp)).await.unwrap();
        let req4 = format!(
            "GET /dt/{token}/devtools/inspector.html?foo=1 HTTP/1.1\r\nHost: 127.0.0.1:{lp}\r\n\r\n"
        );
        c4.write_all(req4.as_bytes()).await.unwrap();
        let r4 = read_http_response(&mut c4).await;
        assert!(r4.starts_with("HTTP/1.1 200"));
        assert!(r4.contains("GET /devtools/inspector.html?foo=1 HTTP/1.1"));
        assert!(r4.contains(&format!("Host: 127.0.0.1:{up_port}")));

        // 5. Valid WS -> stripped token + rewritten Host/Origin -> 101
        let mut c5 = TcpStream::connect(("127.0.0.1", lp)).await.unwrap();
        let req5 = format!(
            "GET /dt/{token}/devtools/page/PAGE_1 HTTP/1.1\r\nHost: 127.0.0.1:{lp}\r\nOrigin: http://127.0.0.1:{lp}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
        );
        c5.write_all(req5.as_bytes()).await.unwrap();
        assert!(read_http_response(&mut c5).await.starts_with("HTTP/1.1 101"));

        drop(proxy);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(TcpStream::connect(("127.0.0.1", lp)).await.is_err());
    }
}
