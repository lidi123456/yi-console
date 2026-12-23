use super::{error_detail, BoundSsh, BoxR, BoxW, Bulk, ClientHub, HostConn};
use crate::deploy;
use crate::hosts::{HostConfig, HostKind};
use crate::ssh::{self, SshSession};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use yi_proto::{error_codes, AppError, ErrorDetail};

impl ClientHub {
    /// The yi-agentd used by the local daemon: first sync the one bundled in the installer to `~/.yi-console/bin`, then use that copy
    pub(super) async fn local_yi_agentd_async(&self) -> Result<PathBuf> {
        let dir = self.yi_agentd_dir.clone();
        tokio::task::spawn_blocking(move || local_yi_agentd_sync(dir.as_deref())).await?
    }

    pub(super) async fn ssh_session(&self, h: &HostConfig) -> Result<Arc<SshSession>> {
        let t = h.ssh.clone().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "ssh.missingConfig",
                "Missing SSH configuration",
            )
        })?;
        let jump = if t.jump_host_id.is_empty() {
            None
        } else {
            Some(
                self.host(&t.jump_host_id)?
                    .ssh
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "ssh.jumpHostNotSsh",
                            "Jump host is not an SSH host",
                        )
                    })?,
            )
        };
        Ok(Arc::new(ssh::connect(&t, jump.as_ref(), self.known.clone()).await?))
    }

    /// One port-forward connection: connects to 127.0.0.1:port on the host
    pub(super) async fn open_port(&self, id: &str, port: u16) -> Result<(BoxR, BoxW)> {
        let h = self.host(id)?;
        let req = json!({"id": 0, "method": yi_proto::methods::PORT_CONNECT, "params": {"port": port}});
        match h.kind {
            HostKind::Local => {
                let s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
                let (r, w) = s.into_split();
                Ok((Box::new(r), Box::new(w)))
            }
            HostKind::Ssh => {
                // Reuse the session's SSH connection; connect to the host first if not connected
                let s = self.conn(id).ssh_session().filter(|s| !s.is_closed());
                let s = match s {
                    Some(s) => s,
                    None => {
                        return Err(AppError::disconnected(
                            "host.namedNotConnected",
                            format!("{} is not connected", h.name),
                        )
                        .param("name", h.name.clone())
                        .into());
                    }
                };
                match s.direct_tcpip(port).await {
                    Ok(st) => {
                        let (r, w) = tokio::io::split(st);
                        Ok((Box::new(r), Box::new(w)))
                    }
                    // When sshd doesn't allow TCP forwarding, go through yi-agentd bridge
                    Err(_) => {
                        let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                        let st = s.exec_stream(&p.command("bridge")).await?;
                        let (r, w) = tokio::io::split(st);
                        handshake(Box::new(r), Box::new(w), &req, &h.name).await
                    }
                }
            }
            HostKind::Relay | HostKind::Proxy => {
                // Open a new connection to yi-agentd (hosts forwarded through a computer go through proxy.connect first); the first message says which port to connect to
                let c = HostConn::default();
                let (r, w) = self.open_transport(&h, &c, 0, 0).await?;
                handshake(r, w, &req, &h.name).await
            }
        }
    }

    pub(super) async fn open_transport(&self, h: &HostConfig, c: &HostConn, conn_id: u64, config_ver: u64) -> Result<(BoxR, BoxW)> {
        {
            let mut b = c.bulk.lock().await;
            b.close_all();
            *b = Bulk {
                conn_id,
                ..Bulk::default()
            };
        }
        match h.kind {
            HostKind::Local => {
                if !self.local_supported {
                    return Err(AppError::unsupported(
                        "host.localUnsupported",
                        "Local sessions are not supported on this device",
                    )
                    .into());
                }
                let exe = self.local_yi_agentd_async().await?;
                match crate::localipc::connect().await {
                    Ok(stream) => {
                        c.bulk.lock().await.local = true;
                        let (r, w) = tokio::io::split(stream);
                        Ok((Box::new(r), Box::new(w)))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        Err(AppError::forbidden("host.daemonPrivilegeMismatch", e.to_string()).into())
                    }
                    Err(_) => {
                        let mut cmd = tokio::process::Command::new(exe);
                        // --local: tells the daemon this is a local client (bridges started remotely over SSH don't pass it, so local-only methods are refused)
                        cmd.args(["bridge", "--local"])
                            .stdin(std::process::Stdio::piped())
                            .stdout(std::process::Stdio::piped())
                            .stderr(std::process::Stdio::null())
                            .kill_on_drop(true);
                        #[cfg(windows)]
                        cmd.creation_flags(0x0800_0000);
                        let mut child = cmd.spawn()?;
                        let r = child.stdout.take().unwrap();
                        let w = child.stdin.take().unwrap();
                        *c.child.lock().unwrap() = Some(child);
                        c.bulk.lock().await.local = true;
                        Ok((Box::new(r), Box::new(w)))
                    }
                }
            }
            HostKind::Proxy => {
                // Forwarded through that computer's yi-agentd: open a new relay connection whose first message says which host to reach; after that it's the target yi-agentd itself
                let via = self.host(h.via_host_id.as_deref().unwrap_or(""))?;
                let cred = yi_link::Credential::parse(via.pairing.as_deref().unwrap_or(""))?;
                let (d, ctrl) = yi_link::client_connect_with_ctrl(&cred, self.stream_policy()).await?;
                *c.stream_ctrl.lock().unwrap() = Some(ctrl);
                let (r, mut w) = tokio::io::split(d);
                let req = json!({"id": 0, "method": yi_proto::methods::PROXY_CONNECT,
                    "params": {"hostId": h.target_id}});
                w.write_all(format!("{req}\n").as_bytes()).await?;
                w.flush().await?;
                let mut br = tokio::io::BufReader::new(r);
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(60), br.read_line(&mut line))
                    .await
                    .map_err(|_| {
                        AppError::timeout(
                            "proxy.connectTargetTimeout",
                            format!("{} timed out connecting to target host", via.name),
                        )
                        .param("name", via.name.clone())
                    })??;
                let v: Value = serde_json::from_str(line.trim()).map_err(|_| {
                    AppError::unsupported(
                        "proxy.daemonTooOld",
                        format!("yi-agentd on {} is too old to support forwarding", via.name),
                    )
                    .param("name", via.name.clone())
                })?;
                if let Some(err_val) = v.get("error").filter(|x| !x.is_null()) {
                    if let Ok(rpc_err) = serde_json::from_value::<yi_proto::RpcError>(err_val.clone()) {
                        return Err(AppError::from_rpc(rpc_err).into());
                    }
                    if let Some(m) = err_val["message"].as_str() {
                        bail!("{m}");
                    }
                }
                Ok((Box::new(br), Box::new(w)))
            }
            HostKind::Relay => {
                let cred = yi_link::Credential::parse(h.pairing.as_deref().unwrap_or(""))?;
                let (d, ctrl) = yi_link::client_connect_with_ctrl(&cred, self.stream_policy()).await?;
                *c.stream_ctrl.lock().unwrap() = Some(ctrl);
                let (r, w) = tokio::io::split(d);
                Ok((Box::new(r), Box::new(w)))
            }
            HostKind::Ssh => {
                *c.ssh.lock().unwrap() = None;
                let s = self.ssh_session(h).await?;
                let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                if !p.yi_agentd_present {
                    let bin = deploy::local_binary(self.yi_agentd_dir.as_deref(), &p.os, &p.arch)
                        .ok_or_else(|| {
                            AppError::unsupported(
                                "deploy.missingBinary",
                                format!(
                                    "NO_YI_AGENTD_BINARY:Remote is {}-{}, but the client does not bundle a matching yi-agentd; install it manually to ~/.yi-console/bin/",
                                    p.os, p.arch
                                ),
                            )
                            .param("os", p.os.clone())
                            .param("arch", p.arch.clone())
                        })?;
                    self.emit(json!({
                        "type": "deploy",
                        "hostId": h.id,
                        "message": format!("First connection, uploading yi-agentd ({}-{})...", p.os, p.arch),
                        "detail": ErrorDetail::new("deploy.uploadingFirstConnect")
                            .param("os", p.os.clone())
                            .param("arch", p.arch.clone()),
                    }));
                    deploy::upload(&s, &p, &bin, |_, _| {}).await?;
                    if h.install_service {
                        self.emit(json!({
                            "type": "deploy",
                            "hostId": h.id,
                            "message": "Registering startup service...",
                            "detail": ErrorDetail::new("deploy.registeringService"),
                        }));
                        match deploy::install_service(&s, &p).await {
                            Ok(m) => self.emit(json!({"type":"deploy","hostId":h.id,"message":m})),
                            Err(e) => {
                                let e_detail = error_detail(&e);
                                let e_msg = format!("{e:#}");
                                self.emit(json!({
                                    "type": "deploy",
                                    "hostId": h.id,
                                    "message": format!("Failed to register startup service (the daemon will still start on demand): {e_msg}"),
                                    "detail": ErrorDetail::new("deploy.registerServiceWarn")
                                        .param_cause("cause", e_detail, e_msg),
                                }));
                            }
                        }
                    }
                }
                {
                    let mut st = self.store.lock().unwrap();
                    if let Some(x) = st.hosts.iter_mut().find(|x| x.id == h.id) {
                        if x.remote_os.as_deref() != Some(&p.os) {
                            x.remote_os = Some(p.os.clone());
                            x.remote_arch = Some(p.arch.clone());
                            let _ = st.save();
                        }
                    }
                }
                let stream = s.exec_stream(&p.command("bridge")).await?;
                *c.ssh.lock().unwrap() = Some(BoundSsh {
                    config_ver,
                    session: s,
                });
                c.bulk.lock().await.cmd = Some(p.command("bridge"));
                let (r, w) = tokio::io::split(stream);
                Ok((Box::new(r), Box::new(w)))
            }
        }
    }
}

/// Send the first message and read one line of reply; on success the connection becomes a passthrough
async fn handshake(r: BoxR, mut w: BoxW, req: &Value, name: &str) -> Result<(BoxR, BoxW)> {
    w.write_all(format!("{req}\n").as_bytes()).await?;
    w.flush().await?;
    let mut br = tokio::io::BufReader::new(r);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), br.read_line(&mut line))
        .await
        .map_err(|_| {
            AppError::timeout(
                "forward.timeout",
                format!("Port forwarding timed out on {name}"),
            )
            .param("name", name)
        })??;
    let v: Value = serde_json::from_str(line.trim()).map_err(|_| {
        AppError::unsupported(
            "forward.daemonTooOld",
            format!("yi-agentd on {name} is too old to support port forwarding; please upgrade first"),
        )
        .param("name", name)
    })?;
    if let Some(err_val) = v.get("error").filter(|x| !x.is_null()) {
        if let Ok(rpc_err) = serde_json::from_value::<yi_proto::RpcError>(err_val.clone()) {
            return Err(AppError::from_rpc(rpc_err).into());
        }
        if let Some(m) = err_val["message"].as_str() {
            bail!("{m}");
        }
    }
    if v["result"].is_null() {
        return Err(AppError::unsupported(
            "forward.daemonTooOld",
            format!("yi-agentd on {name} is too old to support port forwarding; please upgrade first"),
        )
        .param("name", name)
        .into());
    }
    Ok((Box::new(br), w))
}

fn local_yi_agentd_sync(yi_agentd_dir: Option<&std::path::Path>) -> Result<PathBuf> {
    let bundled = bundled_yi_agentd_from(yi_agentd_dir)?;
    if let Some(dir) = yi_agentd_dir {
        crate::localbin::sync_extras(dir);
    }
    crate::localbin::sync(&bundled).or_else(|e| {
        if crate::localbin::is_gzip_path(&bundled) {
            let installed = crate::localbin::installed_path();
            if installed.is_file() {
                eprintln!(
                    "failed to sync local yi-agentd from gzip archive, using existing installed binary: {e:#}"
                );
                return Ok(installed);
            }
            return Err(e);
        }
        eprintln!("failed to sync local yi-agentd, falling back to bundled binary: {e:#}");
        Ok(bundled)
    })
}

fn bundled_yi_agentd_from(yi_agentd_dir: Option<&std::path::Path>) -> Result<PathBuf> {
    let exe = if cfg!(windows) { "yi-agentd.exe" } else { "yi-agentd" };
    let os = match std::env::consts::OS {
        "macos" => "macos",
        o => o,
    };
    if let Ok(p) = std::env::var("YI_CONSOLE_AGENTD") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(d) = yi_agentd_dir {
        if let Some(p) = deploy::pick_newest_in_dir(d, exe) {
            return Ok(p);
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            let p = d.join(exe);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    if let Some(p) = deploy::local_binary(yi_agentd_dir, os, std::env::consts::ARCH) {
        return Ok(p);
    }
    Err(AppError::coded(
        error_codes::NOT_FOUND,
        "deploy.localBinaryNotFound",
        "Local yi-agentd binary not found (you can set the YI_CONSOLE_AGENTD environment variable)",
    )
    .into())
}
