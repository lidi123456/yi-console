//! SSH: connecting (optionally via jump hosts), host key verification, authentication, exec, SFTP.

use crate::hosts::SshTarget;
use anyhow::Result;
use russh::client::{self, Handle};
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg};
use russh::ChannelMsg;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use yi_proto::AppError;

/// Host key problems: the UI shows a dialog asking the user to confirm
#[derive(Debug, Clone)]
pub enum HostKeyIssue {
    Unknown { fingerprint: String },
    Changed { fingerprint: String },
}

pub const ERR_HOSTKEY_UNKNOWN: &str = "HOSTKEY_UNKNOWN";
pub const ERR_HOSTKEY_CHANGED: &str = "HOSTKEY_CHANGED";
pub const ERR_AUTH: &str = "AUTH_FAILED";
/// The private key can't be read (missing file, unsupported format, wrong passphrase); retrying is pointless
pub const ERR_KEY: &str = "KEY_INVALID";

pub struct KnownHosts {
    /// The client's own known_hosts (same format as OpenSSH)
    pub app_file: PathBuf,
    /// Fingerprints the user just confirmed in the dialog: host:port -> fingerprint
    pub approved: Mutex<std::collections::HashMap<String, String>>,
}

struct H {
    host: String,
    port: u16,
    known: Arc<KnownHosts>,
    issue: Arc<Mutex<Option<HostKeyIssue>>>,
}

impl client::Handler for H {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        // No certificate algorithms are advertised, so this is always a plain key; known_hosts matching works on the key either way
        let key = &key.public_key();
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        // 1) The user's own ~/.ssh/known_hosts (on desktop)
        match keys::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => return Ok(true),
            Err(keys::Error::KeyChanged { .. }) => {
                *self.issue.lock().unwrap() = Some(HostKeyIssue::Changed { fingerprint: fp });
                return Ok(false);
            }
            _ => {}
        }
        // 2) The client's own known_hosts
        match keys::check_known_hosts_path(&self.host, self.port, key, &self.known.app_file) {
            Ok(true) => return Ok(true),
            Err(keys::Error::KeyChanged { .. }) => {
                *self.issue.lock().unwrap() = Some(HostKeyIssue::Changed { fingerprint: fp });
                return Ok(false);
            }
            _ => {}
        }
        // 3) The user just confirmed this fingerprint
        let id = format!("{}:{}", self.host, self.port);
        let approved = self.known.approved.lock().unwrap().get(&id).cloned();
        if approved.as_deref() == Some(fp.as_str()) {
            if let Some(d) = self.known.app_file.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = keys::known_hosts::learn_known_hosts_path(
                &self.host,
                self.port,
                key,
                &self.known.app_file,
            );
            return Ok(true);
        }
        *self.issue.lock().unwrap() = Some(HostKeyIssue::Unknown { fingerprint: fp });
        Ok(false)
    }
}

pub struct SshSession {
    handle: Handle<H>,
    /// Holds the jump session when going through a jump host, so the tunnel isn't dropped
    _jump: Option<Box<SshSession>>,
}

struct CloseChannelOnDrop {
    tx: Option<russh::ChannelWriteHalf<client::Msg>>,
}

impl CloseChannelOnDrop {
    fn disarm(&mut self) {
        self.tx = None;
    }

    async fn close_now(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), tx.close()).await;
        }
    }
}

impl Drop for CloseChannelOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(1), tx.close()).await;
                });
            }
        }
    }
}

struct CloseOwnedChannelOnDrop {
    ch: Option<russh::Channel<client::Msg>>,
}

impl CloseOwnedChannelOnDrop {
    fn new(ch: russh::Channel<client::Msg>) -> Self {
        Self { ch: Some(ch) }
    }

    fn get_mut(&mut self) -> &mut russh::Channel<client::Msg> {
        self.ch.as_mut().expect("channel present")
    }

    fn disarm(&mut self) {
        self.ch = None;
    }

    fn into_inner(mut self) -> russh::Channel<client::Msg> {
        self.ch.take().expect("channel present")
    }

    async fn close_now(&mut self) {
        if let Some(ch) = self.ch.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), ch.close()).await;
        }
    }
}

impl Drop for CloseOwnedChannelOnDrop {
    fn drop(&mut self) {
        if let Some(ch) = self.ch.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(1), ch.close()).await;
                });
            }
        }
    }
}

fn config() -> Arc<client::Config> {
    // Relax SSH keepalives on mobile so cellular radios are not woken every 15 seconds.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let (keepalive_interval, keepalive_max) = (Some(Duration::from_secs(60)), 2);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let (keepalive_interval, keepalive_max) = (Some(Duration::from_secs(15)), 3);

    Arc::new(client::Config {
        keepalive_interval: keepalive_interval,
        keepalive_max: keepalive_max,
        inactivity_timeout: None,
        // Larger SSH channel flow-control window and receive queue keep multi-MB history pulls
        // saturated on high-BDP links without stalling on window-adjust round trips.
        window_size: 4 * 1024 * 1024,
        channel_buffer_size: 256,
        // Streaming replies are a series of small packets; with Nagle on they'd be held back waiting for the peer's ACK
        nodelay: true,
        // Session backlogs are JSON that compresses ~5-10x, which matters on slow links (multi-MB subscribes used to time out).
        // russh's default order puts "none" first, so compression is never negotiated unless we ask for it.
        // zlib@openssh.com first: OpenSSH's default `Compression yes` only offers the delayed variant
        preferred: russh::Preferred {
            compression: std::borrow::Cow::Borrowed(&[
                russh::compression::ZLIB_LEGACY,
                russh::compression::ZLIB,
                russh::compression::NONE,
            ]),
            ..Default::default()
        },
        ..Default::default()
    })
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

pub async fn connect(
    t: &SshTarget,
    jump: Option<&SshTarget>,
    known: Arc<KnownHosts>,
) -> Result<SshSession> {
    let issue = Arc::new(Mutex::new(None));
    let handler = H {
        host: t.host.clone(),
        port: t.port,
        known: known.clone(),
        issue: issue.clone(),
    };
    let (handle, jump_sess) = match jump {
        Some(j) => {
            let js = Box::pin(connect(j, None, known.clone())).await.map_err(|e| {
                if let Some(app) = e.downcast_ref::<AppError>() {
                    if matches!(app.key(), Some("ssh.hostKeyUnknown" | "ssh.hostKeyChanged")) {
                        return anyhow::Error::from(app.clone().param("jump", true));
                    }
                }
                e
            })?;
            let r = tokio::time::timeout(CONNECT_TIMEOUT, async {
                let ch = js
                    .handle
                    .channel_open_direct_tcpip(t.host.clone(), t.port as u32, "127.0.0.1", 0)
                    .await
                    .map_err(|e| {
                        AppError::i18n(
                            "ssh.jumpConnectFailed",
                            format!("Jump host failed to reach {}:{}: {e}", t.host, t.port),
                        )
                        .param("host", t.host.clone())
                        .param("port", t.port)
                        .param("cause", e.to_string())
                    })?;
                Ok::<_, anyhow::Error>(client::connect_stream(config(), ch.into_stream(), handler).await)
            })
            .await
            .map_err(|_| {
                AppError::timeout(
                    "ssh.jumpConnectTimeout",
                    format!("Timed out connecting to {}:{} via jump host", t.host, t.port),
                )
                .param("host", t.host.clone())
                .param("port", t.port)
            })??;
            (r, Some(Box::new(js)))
        }
        None => {
            // In auto mode public addresses go through the proxy (CONNECT tunnel); internal addresses connect directly
            let r = tokio::time::timeout(CONNECT_TIMEOUT, async {
                match yi_link::proxy::proxy_for_host(&t.host, true) {
                    Some(p) => {
                        // Corporate proxies often only allow 443; fall back to a direct connection if the tunnel can't be established
                        let tcp = match yi_link::proxy::connect(&p, &t.host, t.port).await {
                            Ok(s) => s,
                            Err(pe) => tokio::net::TcpStream::connect((t.host.as_str(), t.port))
                                .await
                                .map_err(|e| {
                                    let pe_detail = crate::error_detail(&pe);
                                    let pe_msg = format!("{pe:#}");
                                    AppError::i18n(
                                        "ssh.proxyAndDirectFailed",
                                        format!("{pe_msg}; direct connection also failed: {e}"),
                                    )
                                    .param_cause("proxyCause", pe_detail, pe_msg)
                                    .param("cause", e.to_string())
                                })?,
                        };
                        // connect_stream doesn't set nodelay for us
                        let _ = tcp.set_nodelay(true);
                        Ok(client::connect_stream(config(), tcp, handler).await)
                    }
                    None => Ok::<_, anyhow::Error>(
                        client::connect(config(), (t.host.as_str(), t.port), handler).await,
                    ),
                }
            })
            .await
            .map_err(|_| {
                AppError::timeout(
                    "ssh.connectTimeout",
                    format!("Timed out connecting to {}:{}", t.host, t.port),
                )
                .param("host", t.host.clone())
                .param("port", t.port)
            })??;
            (r, None)
        }
    };
    let mut handle = match handle {
        Ok(h) => h,
        Err(e) => {
            if let Some(i) = issue.lock().unwrap().clone() {
                return Err(match i {
                    HostKeyIssue::Unknown { fingerprint } => AppError::unauthorized(
                        "ssh.hostKeyUnknown",
                        format!("{ERR_HOSTKEY_UNKNOWN}:{fingerprint}"),
                    )
                    .param("fingerprint", fingerprint)
                    .into(),
                    HostKeyIssue::Changed { fingerprint } => AppError::unauthorized(
                        "ssh.hostKeyChanged",
                        format!("{ERR_HOSTKEY_CHANGED}:{fingerprint}"),
                    )
                    .param("fingerprint", fingerprint)
                    .into(),
                });
            }
            return Err(AppError::i18n("ssh.connectFailed", format!("SSH connection failed: {e}"))
                .param("cause", e.to_string())
                .into());
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, authenticate(&mut handle, t))
        .await
        .map_err(|_| {
            AppError::timeout(
                "ssh.authTimeout",
                format!("SSH authentication timed out for {}:{}", t.host, t.port),
            )
            .param("host", t.host.clone())
            .param("port", t.port)
        })??;
    Ok(SshSession {
        handle,
        _jump: jump_sess,
    })
}

async fn authenticate(h: &mut Handle<H>, t: &SshTarget) -> Result<()> {
    let user = t.user.clone();
    let pass = (!t.passphrase.is_empty()).then_some(t.passphrase.as_str());
    let ok = match t.auth.as_str() {
        "password" => h.authenticate_password(&user, &t.password).await?.success(),
        "key" => {
            let text = if !t.key_text.trim().is_empty() {
                t.key_text.clone()
            } else {
                let p = expand(&t.key_path);
                std::fs::read_to_string(&p).map_err(|e| {
                    AppError::unauthorized(
                        "ssh.keyReadPathFailed",
                        format!("{ERR_KEY}:Failed to read private key {}: {e}", p.display()),
                    )
                    .param("path", p.display().to_string())
                    .param("cause", e.to_string())
                })?
            };
            let key = decode_key(&text, pass).map_err(|e| {
                AppError::unauthorized(
                    "ssh.keyReadFailed",
                    format!("{ERR_KEY}:Failed to read private key: {e}"),
                )
                .param("cause", e.to_string())
            })?;
            let hash = h.best_supported_rsa_hash().await?.flatten();
            h.authenticate_publickey(&user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await?
                .success()
        }
        _ => auth_agent(h, &user, &t.host).await? || auth_default_keys(h, &user).await?,
    };
    if !ok {
        return Err(AppError::unauthorized(
            "ssh.authFailed",
            format!("{ERR_AUTH}:Authentication failed (user {user}, method {})", t.auth),
        )
        .param("user", user)
        .param("method", t.auth.clone())
        .into());
    }
    Ok(())
}

#[cfg(unix)]
async fn try_auth_with_agent(
    h: &mut Handle<H>,
    user: &str,
    mut agent: keys::agent::client::AgentClient<tokio::net::UnixStream>,
) -> Result<bool> {
    let ids = agent.request_identities().await.unwrap_or_default();
    let hash = h.best_supported_rsa_hash().await?.flatten();
    for id in ids {
        let key = id.public_key().into_owned();
        if let Ok(r) = h
            .authenticate_publickey_with(user, key, hash, &mut agent)
            .await
        {
            if r.success() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(unix)]
async fn auth_agent(h: &mut Handle<H>, user: &str, host: &str) -> Result<bool> {
    use crate::sshconfig::{identity_agent_for, IdentityAgentSpec};
    // Honor `~/.ssh/config` `IdentityAgent` first (1Password / Secretive / gpg-agent on macOS GUI apps)
    let configured = identity_agent_for(host);
    match &configured {
        Some(IdentityAgentSpec::None) => return Ok(false),
        Some(IdentityAgentSpec::SocketPath(p)) => {
            if let Ok(agent) = keys::agent::client::AgentClient::connect_uds(p).await {
                if try_auth_with_agent(h, user, agent).await? {
                    return Ok(true);
                }
            }
        }
        Some(IdentityAgentSpec::EnvVar(name)) => {
            if let Ok(sock) = std::env::var(name) {
                if let Ok(agent) = keys::agent::client::AgentClient::connect_uds(&sock).await {
                    if try_auth_with_agent(h, user, agent).await? {
                        return Ok(true);
                    }
                }
            }
        }
        None => {}
    }
    if let Ok(agent) = keys::agent::client::AgentClient::connect_env().await {
        if try_auth_with_agent(h, user, agent).await? {
            return Ok(true);
        }
    }
    // macOS GUI apps don't inherit ~/.zshrc SSH_AUTH_SOCK; probe 1Password's default agent socket as a fallback
    #[cfg(target_os = "macos")]
    if configured.is_none() {
        if let Some(home) = dirs::home_dir() {
            let one_pass = home
                .join("Library")
                .join("Group Containers")
                .join("2BUA8C4S2C.com.1password")
                .join("t")
                .join("agent.sock");
            if one_pass.exists() {
                if let Ok(agent) = keys::agent::client::AgentClient::connect_uds(&one_pass).await {
                    if try_auth_with_agent(h, user, agent).await? {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

#[cfg(windows)]
async fn auth_agent(h: &mut Handle<H>, user: &str, _host: &str) -> Result<bool> {
    // The ssh-agent of Windows' built-in OpenSSH uses a named pipe
    let Ok(mut agent) =
        keys::agent::client::AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await
    else {
        return Ok(false);
    };
    let ids = agent.request_identities().await.unwrap_or_default();
    let hash = h.best_supported_rsa_hash().await?.flatten();
    for id in ids {
        let key = id.public_key().into_owned();
        if let Ok(r) = h
            .authenticate_publickey_with(user, key, hash, &mut agent)
            .await
        {
            if r.success() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(not(any(unix, windows)))]
async fn auth_agent(_h: &mut Handle<H>, _user: &str, _host: &str) -> Result<bool> {
    Ok(false)
}

/// Without an agent, try the default private keys (without passphrase) like OpenSSH does
async fn auth_default_keys(h: &mut Handle<H>, user: &str) -> Result<bool> {
    let Some(home) = dirs::home_dir() else {
        return Ok(false);
    };
    for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
        let p = home.join(".ssh").join(name);
        if !p.is_file() {
            continue;
        }
        let Some(key) = std::fs::read_to_string(&p).ok().and_then(|t| decode_key(&t, None).ok()) else {
            continue;
        };
        let hash = h.best_supported_rsa_hash().await?.flatten();
        if h
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
            .await?
            .success()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Parse a private key. On Windows, keys generated by ssh-keygen may have a GBK-encoded comment (default "user@computer"),
/// and the parser requires UTF-8 comments and errors out; the comment isn't needed for login, so strip it and parse again in that case
fn decode_key(text: &str, pass: Option<&str>) -> Result<keys::PrivateKey, keys::Error> {
    match keys::decode_secret_key(text, pass) {
        Err(e) if format!("{e:?}").contains("CharacterEncoding") => {
            match strip_openssh_comment(text) {
                Some(fixed) => keys::decode_secret_key(&fixed, pass),
                None => Err(e),
            }
        }
        r => r,
    }
}

/// Replace the comment in an unencrypted OpenSSH private key (openssh-key-v1) with an empty string. Encrypted keys keep the comment inside the ciphertext and can't be handled
fn strip_openssh_comment(text: &str) -> Option<String> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    const BEGIN: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
    const END: &str = "-----END OPENSSH PRIVATE KEY-----";
    let body = text.split(BEGIN).nth(1)?.split(END).next()?;
    let b64: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let d = STANDARD.decode(b64).ok()?;

    struct R<'a>(&'a [u8], usize);
    impl<'a> R<'a> {
        fn u32(&mut self) -> Option<usize> {
            let b = self.0.get(self.1..self.1 + 4)?;
            self.1 += 4;
            Some(u32::from_be_bytes(b.try_into().ok()?) as usize)
        }
        fn bytes(&mut self) -> Option<&'a [u8]> {
            let n = self.u32()?;
            let b = self.0.get(self.1..self.1 + n)?;
            self.1 += n;
            Some(b)
        }
    }
    let magic = b"openssh-key-v1\0";
    if !d.starts_with(magic) {
        return None;
    }
    let mut r = R(&d, magic.len());
    if r.bytes()? != b"none" {
        return None;
    }
    r.bytes()?; // kdfname
    r.bytes()?; // kdfoptions
    if r.u32()? != 1 {
        return None;
    }
    r.bytes()?; // public key
    let head_end = r.1;
    let private = r.bytes()?;

    let mut p = R(private, 8); // two checkints
    let kind = p.bytes()?;
    let fields = match kind {
        b"ssh-rsa" => 6,
        b"ssh-ed25519" => 2,
        k if k.starts_with(b"ecdsa-sha2-") => 3,
        _ => return None,
    };
    for _ in 0..fields {
        p.bytes()?;
    }
    let mut block = private[..p.1].to_vec();
    block.extend_from_slice(&0u32.to_be_bytes()); // empty comment
    let mut pad = 1u8;
    while block.len() % 8 != 0 {
        block.push(pad);
        pad += 1;
    }
    let mut out = d[..head_end].to_vec();
    out.extend_from_slice(&(block.len() as u32).to_be_bytes());
    out.extend_from_slice(&block);
    let enc = STANDARD.encode(out);
    let lines: Vec<&str> = enc
        .as_bytes()
        .chunks(70)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    Some(format!("{BEGIN}\n{}\n{END}\n", lines.join("\n")))
}

fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    PathBuf::from(p)
}

#[derive(Debug)]
pub struct ExecOutput {
    pub code: Option<u32>,
    pub stdout: String,
    pub stderr: String,
}

impl SshSession {
    pub async fn exec(&self, cmd: &str) -> Result<ExecOutput> {
        self.exec_timeout(cmd, Duration::from_secs(120)).await
    }

    pub async fn exec_timeout(&self, cmd: &str, timeout: Duration) -> Result<ExecOutput> {
        let deadline = tokio::time::Instant::now() + timeout;
        let ch = tokio::time::timeout_at(deadline, self.handle.channel_open_session())
            .await
            .map_err(|_| {
                AppError::timeout("ssh.execTimeout", format!("Remote command timed out: {cmd}"))
                    .param("cmd", cmd)
            })??;
        let (mut rx, tx) = ch.split();
        let mut guard = CloseChannelOnDrop { tx: Some(tx) };
        let res = tokio::time::timeout_at(deadline, async {
            guard
                .tx
                .as_ref()
                .expect("channel write half present")
                .exec(true, cmd)
                .await?;
            let (mut out, mut err, mut code) = (vec![], vec![], None);
            while let Some(msg) = rx.wait().await {
                match msg {
                    ChannelMsg::Data { data } => out.extend_from_slice(&data),
                    ChannelMsg::ExtendedData { data, .. } => err.extend_from_slice(&data),
                    ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                    ChannelMsg::Failure => {
                        return Err(AppError::forbidden(
                            "ssh.execRejected",
                            format!("Remote command rejected: {cmd}"),
                        )
                        .param("cmd", cmd)
                        .into());
                    }
                    ChannelMsg::Close => {
                        guard.disarm();
                        break;
                    }
                    _ => {}
                }
            }
            guard.disarm();
            Ok::<_, anyhow::Error>(ExecOutput {
                code,
                stdout: String::from_utf8_lossy(&out).to_string(),
                stderr: String::from_utf8_lossy(&err).to_string(),
            })
        })
        .await;
        match res {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(e)) => {
                guard.close_now().await;
                Err(e)
            }
            Err(_) => {
                guard.close_now().await;
                Err(AppError::timeout("ssh.execTimeout", format!("Remote command timed out: {cmd}"))
                    .param("cmd", cmd)
                    .into())
            }
        }
    }

    /// exec a long-running command and return its stdin/stdout byte stream
    pub async fn exec_stream(
        &self,
        cmd: &str,
    ) -> Result<russh::ChannelStream<client::Msg>> {
        self.exec_stream_timeout(cmd, CONNECT_TIMEOUT).await
    }

    /// exec a long-running command with an explicit setup timeout and return its stdin/stdout byte stream
    pub async fn exec_stream_timeout(
        &self,
        cmd: &str,
        timeout: Duration,
    ) -> Result<russh::ChannelStream<client::Msg>> {
        let deadline = tokio::time::Instant::now() + timeout;
        let ch = tokio::time::timeout_at(deadline, self.handle.channel_open_session())
            .await
            .map_err(|_| AppError::timeout("ssh.execStartTimeout", "Timed out starting remote command"))??;
        let mut guard = CloseOwnedChannelOnDrop::new(ch);
        match tokio::time::timeout_at(deadline, guard.get_mut().exec(true, cmd)).await {
            Ok(Ok(())) => Ok(guard.into_inner().into_stream()),
            Ok(Err(e)) => {
                guard.close_now().await;
                Err(e.into())
            }
            Err(_) => {
                guard.close_now().await;
                Err(AppError::timeout("ssh.execStartTimeout", "Timed out starting remote command").into())
            }
        }
    }

    /// Connect over SSH to 127.0.0.1:port on the remote machine (port forwarding; fails when sshd has AllowTcpForwarding off)
    pub async fn direct_tcpip(&self, port: u16) -> Result<russh::ChannelStream<client::Msg>> {
        let ch = self
            .handle
            .channel_open_direct_tcpip("127.0.0.1", port as u32, "127.0.0.1", 0)
            .await
            .map_err(|e| {
                AppError::forbidden(
                    "ssh.portForwardRejected",
                    format!("SSH port forwarding rejected: {e}"),
                )
                .param("cause", e.to_string())
            })?;
        Ok(ch.into_stream())
    }

    pub async fn sftp(&self) -> Result<russh_sftp::client::SftpSession> {
        self.sftp_timeout(Duration::from_secs(30)).await
    }

    pub(crate) async fn sftp_timeout(
        &self,
        timeout: Duration,
    ) -> Result<russh_sftp::client::SftpSession> {
        let deadline = tokio::time::Instant::now() + timeout;
        let ch = tokio::time::timeout_at(deadline, self.handle.channel_open_session())
            .await
            .map_err(|_| AppError::timeout("ssh.sftpTimeout", "Timed out opening SFTP session"))??;
        let mut guard = CloseOwnedChannelOnDrop::new(ch);
        let subsystem_res = tokio::time::timeout_at(deadline, async {
            guard.get_mut().request_subsystem(true, "sftp").await?;
            while let Some(msg) = guard.get_mut().wait().await {
                match msg {
                    ChannelMsg::Success => return Ok::<_, anyhow::Error>(()),
                    ChannelMsg::Failure => {
                        return Err(AppError::forbidden(
                            "ssh.sftpRejected",
                            "Remote host rejected starting the SFTP subsystem",
                        )
                        .into());
                    }
                    ChannelMsg::Close => {
                        guard.disarm();
                        return Err(AppError::disconnected("ssh.sftpClosed", "SFTP channel closed").into());
                    }
                    ChannelMsg::Eof => {
                        return Err(AppError::disconnected("ssh.sftpClosed", "SFTP channel closed").into());
                    }
                    _ => {}
                }
            }
            Err(AppError::disconnected("ssh.sftpClosed", "SFTP channel closed").into())
        })
        .await;
        match subsystem_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                guard.close_now().await;
                return Err(e);
            }
            Err(_) => {
                guard.close_now().await;
                return Err(AppError::timeout("ssh.sftpTimeout", "Timed out opening SFTP session").into());
            }
        }
        let cfg = russh_sftp::client::Config {
            request_timeout_secs: timeout.as_secs().max(1),
            ..Default::default()
        };
        tokio::time::timeout_at(
            deadline,
            russh_sftp::client::SftpSession::new_with_config(guard.into_inner().into_stream(), cfg),
        )
        .await
        .map_err(|_| AppError::timeout("ssh.sftpTimeout", "Timed out opening SFTP session"))?
        .map_err(Into::into)
    }

    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    pub async fn close(&self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.handle
                .disconnect(russh::Disconnect::ByApplication, "", "en"),
        )
        .await;
        if let Some(ref jump) = self._jump {
            Box::pin(jump.close()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only key (ssh-keygen -t ed25519 -C <a GBK-encoded Chinese comment>), not tied to any host
    const GBK_COMMENT_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCwAAAJCq6uhQquro\n\
UAAAAAtzc2gtZWQyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCw\n\
AAAEBFtlVUVD14fFm+2t0rko+Q3HN0Ew6aLuXwKoIyg0ACcJ0QD4TjXCCIS0ky6h74sFJs\n\
PZJFJNZSyPwAeBgCJlULAAAACbLiytRAtefE1AECAwQ=\n\
-----END OPENSSH PRIVATE KEY-----\n";

    #[test]
    fn key_with_gbk_comment() {
        // russh >= 0.65 parses this by itself; strip_openssh_comment remains as a fallback for parsers that don't
        let k = decode_key(GBK_COMMENT_KEY, None).unwrap();
        assert_eq!(k.algorithm().to_string(), "ssh-ed25519");
        let fixed = strip_openssh_comment(GBK_COMMENT_KEY).unwrap();
        assert_eq!(keys::decode_secret_key(&fixed, None).unwrap().algorithm().to_string(), "ssh-ed25519");
    }

    struct MockServerHandler {
        behavior: ExecBehavior,
        closed_count: Arc<std::sync::atomic::AtomicUsize>,
        closed_notify: Arc<tokio::sync::Notify>,
    }

    #[derive(Clone, Copy)]
    enum ExecBehavior {
        Reject,
        Hang,
    }

    impl russh::server::Handler for MockServerHandler {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            match self.behavior {
                ExecBehavior::Reject => session.channel_failure(channel)?,
                ExecBehavior::Hang => session.channel_success(channel)?,
            }
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel: russh::ChannelId,
            _name: &str,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            match self.behavior {
                ExecBehavior::Reject => session.channel_failure(channel)?,
                ExecBehavior::Hang => session.channel_success(channel)?,
            }
            Ok(())
        }

        async fn channel_close(
            &mut self,
            _channel: russh::ChannelId,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.closed_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.closed_notify.notify_waiters();
            Ok(())
        }
    }

    async fn spawn_mock_ssh(
        behavior: ExecBehavior,
    ) -> (
        tempfile::TempDir,
        SshSession,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        let host_key = decode_key(GBK_COMMENT_KEY, None).unwrap();
        let fp = host_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        let mut cfg = russh::server::Config::default();
        cfg.keys.push(host_key);
        cfg.auth_rejection_time = Duration::ZERO;
        cfg.auth_rejection_time_initial = Some(Duration::ZERO);
        let cfg = Arc::new(cfg);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let closed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let closed_notify = Arc::new(tokio::sync::Notify::new());
        let cc = closed_count.clone();
        let cn = closed_notify.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cfg = cfg.clone();
                let handler = MockServerHandler {
                    behavior,
                    closed_count: cc.clone(),
                    closed_notify: cn.clone(),
                };
                tokio::spawn(async move {
                    if let Ok(running) = russh::server::run_stream(cfg, stream, handler).await {
                        let _ = running.await;
                    }
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let known = Arc::new(KnownHosts {
            app_file: dir.path().join("kh"),
            approved: Mutex::new(Default::default()),
        });
        known
            .approved
            .lock()
            .unwrap()
            .insert(format!("127.0.0.1:{port}"), fp);
        let target = SshTarget {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            auth: "password".into(),
            key_path: String::new(),
            key_text: String::new(),
            passphrase: String::new(),
            password: "p".into(),
            jump_host_id: String::new(),
        };
        let sess = connect(&target, None, known).await.unwrap();
        (dir, sess, closed_count, closed_notify, server_task)
    }

    async fn wait_for_channel_close(
        closed_count: &std::sync::atomic::AtomicUsize,
        closed_notify: &tokio::sync::Notify,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = closed_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if closed_count.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("server did not receive channel_close in time");
    }

    #[tokio::test]
    async fn exec_timeout_fails_fast_on_channel_failure() {
        let (_dir, sess, closed_count, closed_notify, server_task) =
            spawn_mock_ssh(ExecBehavior::Reject).await;
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            sess.exec_timeout("bad", Duration::from_secs(10)),
        )
        .await
        .expect("exec_timeout did not fail fast")
        .unwrap_err();
        assert!(err.to_string().contains("Remote command rejected"), "{err:#}");
        assert_eq!(crate::error_detail(&err).map(|d| d.key), Some("ssh.execRejected".into()));
        wait_for_channel_close(&closed_count, &closed_notify).await;
        sess.close().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn exec_timeout_closes_channel_on_timeout() {
        let (_dir, sess, closed_count, closed_notify, server_task) =
            spawn_mock_ssh(ExecBehavior::Hang).await;
        let err = sess
            .exec_timeout("hang", Duration::from_millis(150))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Remote command timed out"), "{err:#}");
        assert_eq!(crate::error_detail(&err).map(|d| d.key), Some("ssh.execTimeout".into()));
        wait_for_channel_close(&closed_count, &closed_notify).await;
        sess.close().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn sftp_fails_fast_on_subsystem_failure() {
        let (_dir, sess, closed_count, closed_notify, server_task) =
            spawn_mock_ssh(ExecBehavior::Reject).await;
        let err = match tokio::time::timeout(Duration::from_secs(2), sess.sftp()).await {
            Ok(Ok(_)) => panic!("expected sftp subsystem rejection error"),
            Ok(Err(e)) => e,
            Err(_) => panic!("sftp did not fail fast on subsystem rejection"),
        };
        assert!(
            err.to_string().contains("Remote host rejected starting the SFTP subsystem"),
            "{err:#}"
        );
        assert_eq!(crate::error_detail(&err).map(|d| d.key), Some("ssh.sftpRejected".into()));
        wait_for_channel_close(&closed_count, &closed_notify).await;
        sess.close().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn sftp_closes_channel_on_handshake_timeout() {
        let (_dir, sess, closed_count, closed_notify, server_task) =
            spawn_mock_ssh(ExecBehavior::Hang).await;
        let err = match sess.sftp_timeout(Duration::from_millis(200)).await {
            Ok(_) => panic!("expected sftp handshake timeout"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("Timed out opening SFTP session"), "{err:#}");
        assert_eq!(crate::error_detail(&err).map(|d| d.key), Some("ssh.sftpTimeout".into()));
        wait_for_channel_close(&closed_count, &closed_notify).await;
        sess.close().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn close_disconnects_session() {
        let (_dir, sess, _closed_count, _closed_notify, server_task) =
            spawn_mock_ssh(ExecBehavior::Hang).await;
        assert!(!sess.is_closed());
        sess.close().await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !sess.is_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("SshSession::close did not disconnect session");
        server_task.abort();
    }

    /// Run manually: AH_SSH_TEST=host:port:user:key-path:remote-port-to-forward cargo test -p yi-client direct_tcpip -- --ignored
    /// After connecting, read the first chunk from the remote port via direct-tcpip (forwarding to the peer's sshd should give a handshake starting with SSH-)
    #[tokio::test]
    #[ignore]
    async fn direct_tcpip_live() {
        let Ok(spec) = std::env::var("AH_SSH_TEST") else { return };
        let f: Vec<&str> = spec.split(':').collect();
        let t = SshTarget {
            host: f[0].into(),
            port: f[1].parse().unwrap(),
            user: f[2].into(),
            auth: "key".into(),
            key_path: f[3].into(),
            key_text: String::new(),
            passphrase: String::new(),
            password: String::new(),
            jump_host_id: String::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let known = Arc::new(KnownHosts { app_file: dir.path().join("kh"), approved: Mutex::new(Default::default()) });
        let s = match connect(&t, None, known.clone()).await {
            Ok(s) => s,
            Err(e) => {
                let m = e.to_string();
                let fp = m.strip_prefix(&format!("{ERR_HOSTKEY_UNKNOWN}:")).unwrap_or_else(|| panic!("{m}")).to_string();
                known.approved.lock().unwrap().insert(format!("{}:{}", t.host, t.port), fp);
                connect(&t, None, known).await.unwrap()
            }
        };
        let mut st = s.direct_tcpip(f[4].parse().unwrap()).await.unwrap();
        let mut b = [0u8; 32];
        use tokio::io::AsyncReadExt;
        let n = tokio::time::timeout(Duration::from_secs(10), st.read(&mut b)).await.unwrap().unwrap();
        let got = String::from_utf8_lossy(&b[..n]).to_string();
        println!("got: {got:?}");
        assert!(got.starts_with("SSH-"), "{got}");
    }
}
