//! Connect to the relay through an HTTP proxy (CONNECT tunnel). Corporate networks often only get out through a proxy.
//!
//! In auto mode (default) the proxy is looked up in order: `HTTPS_PROXY` (wss) / `HTTP_PROXY` (ws) → `ALL_PROXY`
//! → Windows system proxy settings; hosts listed in `NO_PROXY` connect directly. Clients can also use [`set_mode`]
//! to disable the proxy or set one manually. Only http:// proxies are supported; socks proxies are ignored and the connection goes direct.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use std::sync::RwLock;
use tokio::net::TcpStream;

/// Proxy settings (process-wide). yi-agentd always uses Auto; desktop / mobile clients follow the user's setting
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Auto,
    Off,
    /// e.g. `http://127.0.0.1:7897`
    Manual(String),
}

static MODE: RwLock<Option<Mode>> = RwLock::new(None);

pub fn set_mode(m: Mode) {
    *MODE.write().unwrap() = Some(m);
}

fn mode() -> Mode {
    MODE.read().unwrap().clone().unwrap_or(Mode::Auto)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    /// `user:pass`; sent as Basic auth if present
    pub auth: Option<String>,
}

/// Extract host and port from a ws(s):// URL
pub fn target_of(url: &str) -> Result<(String, u16)> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        bail!("relay URL must start with ws:// or wss://");
    };
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let default = if secure { 443 } else { 80 };
    split_host_port(authority, default)
}

fn split_host_port(s: &str, default: u16) -> Result<(String, u16)> {
    if let Some(r) = s.strip_prefix('[') {
        // IPv6 literal
        let (h, after) = r.split_once(']').ok_or_else(|| anyhow!("invalid address format: {s}"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().context("invalid port")?,
            None => default,
        };
        return Ok((h.to_string(), port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Ok((h.to_string(), p.parse().context("invalid port")?)),
        None => Ok((s.to_string(), default)),
    }
}

/// Parse a proxy URL; returns None for unsupported formats
pub fn parse_proxy(v: &str) -> Option<Proxy> {
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    let rest = match v.split_once("://") {
        Some(("http", r)) | Some(("HTTP", r)) => r,
        Some(_) => return None, // socks5:// etc. not supported
        None => v,
    };
    let rest = rest.trim_end_matches('/');
    let (auth, hp) = match rest.rsplit_once('@') {
        Some((a, hp)) => (Some(a.to_string()), hp),
        None => (None, rest),
    };
    let (host, port) = split_host_port(hp, 80).ok()?;
    if host.is_empty() {
        return None;
    }
    Some(Proxy { host, port, auth })
}

fn no_proxy_matches(list: &str, host: &str) -> bool {
    let host = host.to_lowercase();
    list.split(',').map(|s| s.trim().to_lowercase()).any(|p| {
        if p.is_empty() {
            return false;
        }
        if p == "*" {
            return true;
        }
        let p = p.trim_start_matches('*').trim_start_matches('.');
        let p = p.split(':').next().unwrap_or(p);
        host == p || host.ends_with(&format!(".{p}"))
    })
}

fn env(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty()))
}

/// Which proxy this ws(s):// URL should use; None means direct
pub fn proxy_for(url: &str) -> Option<Proxy> {
    let (host, _) = target_of(url).ok()?;
    proxy_for_host(&host, url.starts_with("wss://"))
}

/// Which proxy to use when connecting to host. `secure` decides whether HTTPS_PROXY or HTTP_PROXY is read first;
/// non-HTTP connections such as SSH are treated as secure=true too (they're all CONNECT tunnels)
pub fn proxy_for_host(host: &str, secure: bool) -> Option<Proxy> {
    lookup(host, secure).map(|(p, _)| p)
}

fn is_local(host: &str) -> bool {
    host == "localhost" || host.starts_with("127.") || host == "::1"
}

/// Private addresses (10/8, 172.16/12, 192.168/16, 169.254/16, fc00::/7, fe80::/10).
/// Direct in auto mode: corporate proxies usually can't reach the internal network and often don't allow CONNECT to ports other than 443
fn is_private(host: &str) -> bool {
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(a)) => a.is_private() || a.is_link_local(),
        Ok(std::net::IpAddr::V6(a)) => {
            let s = a.segments()[0];
            (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

/// Source of the active proxy configuration (for UI localization).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxySource {
    Manual,
    Env(String),
    System,
}

impl ProxySource {
    fn label(&self) -> String {
        match self {
            ProxySource::Manual => "manual".to_string(),
            ProxySource::Env(name) => format!("env {name}"),
            ProxySource::System => "system proxy".to_string(),
        }
    }
}

/// Returns the proxy and where it came from (for the UI)
fn lookup(host: &str, secure: bool) -> Option<(Proxy, ProxySource)> {
    if is_local(host) {
        return None;
    }
    match mode() {
        Mode::Off => None,
        Mode::Manual(v) => parse_proxy(&v).map(|p| (p, ProxySource::Manual)),
        Mode::Auto => {
            if is_private(host) {
                return None;
            }
            if let Some(np) = env(&["NO_PROXY", "no_proxy"]) {
                if no_proxy_matches(&np, host) {
                    return None;
                }
            }
            let names: &[&str] = if secure {
                &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
            } else {
                &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
            };
            if let Some((name, v)) = names
                .iter()
                .find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty()).map(|v| (*n, v)))
            {
                return parse_proxy(&v).map(|p| (p, ProxySource::Env(name.to_string())));
            }
            system_proxy(secure).map(|p| (p, ProxySource::System))
        }
    }
}

/// Current proxy status for the UI: e.g. addr + source ("manual" or env var name); None when direct
pub fn describe() -> Option<String> {
    // Probe with a public address that isn't in NO_PROXY
    lookup("example.com", true).map(|(p, src)| format!("{}:{} ({})", p.host, p.port, src.label()))
}

/// Structured proxy status `(addr, source)` for localized UI rendering; None when direct.
pub fn describe_structured() -> Option<(String, ProxySource)> {
    lookup("example.com", true).map(|(p, src)| (format!("{}:{}", p.host, p.port), src))
}

/// Windows' "system proxy" (tools like Clash often only change this, without setting environment variables)
#[cfg(windows)]
fn system_proxy(secure: bool) -> Option<Proxy> {
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let value = |name: &str| {
        text.lines().find_map(|l| {
            let mut it = l.split_whitespace();
            (it.next() == Some(name)).then(|| it.nth(1).unwrap_or("").to_string())
        })
    };
    if value("ProxyEnable").as_deref() != Some("0x1") {
        return None;
    }
    let server = value("ProxyServer")?;
    // May be "host:port" or "http=h:p;https=h:p"
    let pick = if server.contains('=') {
        let want = if secure { "https=" } else { "http=" };
        server
            .split(';')
            .find_map(|p| p.strip_prefix(want))
            .or_else(|| server.split(';').find_map(|p| p.strip_prefix("http=")))?
            .to_string()
    } else {
        server
    };
    parse_proxy(&pick)
}

#[cfg(target_os = "macos")]
fn system_proxy(secure: bool) -> Option<Proxy> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_scutil_proxy(&text, secure)
}

/// Parse `/usr/sbin/scutil --proxy` output (used by ClashX, Clash Verge, Surge, and macOS System Settings).
#[cfg(any(target_os = "macos", test))]
fn parse_scutil_proxy(text: &str, secure: bool) -> Option<Proxy> {
    let val = |key: &str| -> Option<&str> {
        text.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            (k.trim() == key).then(|| v.trim())
        })
    };
    let build = |enable_k: &str, host_k: &str, port_k: &str| -> Option<Proxy> {
        if val(enable_k) != Some("1") {
            return None;
        }
        let host = val(host_k).filter(|s| !s.is_empty())?;
        let port = val(port_k).filter(|s| !s.is_empty())?;
        parse_proxy(&format!("{host}:{port}"))
    };
    if secure {
        build("HTTPSEnable", "HTTPSProxy", "HTTPSPort")
            .or_else(|| build("HTTPEnable", "HTTPProxy", "HTTPPort"))
    } else {
        build("HTTPEnable", "HTTPProxy", "HTTPPort")
            .or_else(|| build("HTTPSEnable", "HTTPSProxy", "HTTPSPort"))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn system_proxy(_secure: bool) -> Option<Proxy> {
    None
}

/// Connect to the proxy and set up a CONNECT tunnel to host:port; the returned TcpStream is then used like a direct connection
pub async fn connect(p: &Proxy, host: &str, port: u16) -> Result<TcpStream> {
    let mut s = TcpStream::connect((p.host.as_str(), p.port))
        .await
        .with_context(|| format!("failed to connect to proxy {}:{}", p.host, p.port))?;
    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(a) = &p.auth {
        req.push_str(&format!("Proxy-Authorization: Basic {}\r\n", STANDARD.encode(a)));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await?;
    // Read byte by byte up to the end of the response headers, never further: the following bytes belong to TLS
    let mut head = Vec::with_capacity(256);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            bail!("proxy response header too large");
        }
        if s.read(&mut b).await? == 0 {
            bail!("proxy closed the connection");
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let status = head.lines().next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("200") {
        bail!("proxy rejected tunnel: {status}");
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_scutil_proxy_reads_macos_http_and_https_proxies() {
        let sample = r#"<dictionary> {
  HTTPEnable : 1
  HTTPPort : 7890
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7891
  HTTPSProxy : 127.0.0.1
}
"#;
        let https = parse_scutil_proxy(sample, true).unwrap();
        assert_eq!((https.host.as_str(), https.port), ("127.0.0.1", 7891));
        let http = parse_scutil_proxy(sample, false).unwrap();
        assert_eq!((http.host.as_str(), http.port), ("127.0.0.1", 7890));

        // HTTPS falls back to HTTP when only HTTP proxy is enabled
        let http_only = "  HTTPEnable : 1\n  HTTPProxy : 127.0.0.1\n  HTTPPort : 8080\n  HTTPSEnable : 0\n";
        let fb = parse_scutil_proxy(http_only, true).unwrap();
        assert_eq!((fb.host.as_str(), fb.port), ("127.0.0.1", 8080));

        // Disabled proxies return None
        let off = "  HTTPEnable : 0\n  HTTPProxy : 127.0.0.1\n  HTTPPort : 7890\n  HTTPSEnable : 0\n";
        assert!(parse_scutil_proxy(off, true).is_none());
        assert!(parse_scutil_proxy(off, false).is_none());
    }

    #[test]
    fn targets() {
        assert_eq!(target_of("wss://1.2.3.4:7878").unwrap(), ("1.2.3.4".into(), 7878));
        assert_eq!(target_of("wss://r.example.com/v1/agent?x=1").unwrap(), ("r.example.com".into(), 443));
        assert_eq!(target_of("ws://[::1]:9/").unwrap(), ("::1".into(), 9));
    }

    #[test]
    fn proxies() {
        assert_eq!(
            parse_proxy("http://u:p@127.0.0.1:7897/"),
            Some(Proxy { host: "127.0.0.1".into(), port: 7897, auth: Some("u:p".into()) })
        );
        assert_eq!(parse_proxy("127.0.0.1:7897").unwrap().port, 7897);
        assert_eq!(parse_proxy("socks5://127.0.0.1:1080"), None);
        assert!(no_proxy_matches("localhost, .corp.com", "a.corp.com"));
        assert!(no_proxy_matches("corp.com", "corp.com"));
        assert!(!no_proxy_matches("corp.com", "notcorp.com"));
        assert!(no_proxy_matches("*", "x"));
        assert!(is_private("10.1.2.3") && is_private("192.168.0.1") && is_private("fe80::1"));
        assert!(!is_private("43.110.40.75") && !is_private("example.com"));
    }

    #[test]
    fn modes() {
        set_mode(Mode::Manual("http://10.0.0.1:3128".into()));
        assert_eq!(proxy_for_host("example.com", true).unwrap().port, 3128);
        assert_eq!(proxy_for_host("127.0.0.1", true), None);
        set_mode(Mode::Off);
        assert_eq!(proxy_for_host("example.com", true), None);
        set_mode(Mode::Auto);
    }

    #[tokio::test]
    async fn connect_tunnel() {
        // Fake proxy: after replying 200, echo the following bytes back
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = s.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("CONNECT relay.test:7878 HTTP/1.1\r\n"));
            assert!(req.contains("Proxy-Authorization: Basic dTpw\r\n"));
            s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\nhello").await.unwrap();
        });
        let p = Proxy { host: "127.0.0.1".into(), port, auth: Some("u:p".into()) };
        let mut s = connect(&p, "relay.test", 7878).await.unwrap();
        let mut got = [0u8; 5];
        s.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
    }
}
