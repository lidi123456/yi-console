use super::preview::{local_file_identity, open_local_preview_file};
use super::{detected_proxy_detail, device_name, redact, ClientHub, REDACTED};
use crate::deploy;
use crate::devtools::DevToolsProxy;
use crate::forward;
use crate::hosts::{HostConfig, HostKind};
use crate::session_cache::CachedSessionSnapshot;
use crate::settings::ClientSettings;
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::oneshot;
use yi_proto::{error_codes, AppError};

impl ClientHub {
    /// Like [`Self::call`], but returns a pre-serialized JSON `String` so large read-only
    /// v2 RPC responses (`session.subscribe`, `session.history`, `session.userMessages`, `history.*`,
    /// `fs.*`, `git.*`, etc.) flow straight from `yi-agentd` to Tauri / `yi-web` without intermediate
    /// `serde_json::Value` DOM parsing or re-serialization.
    pub async fn call_raw(self: &Arc<Self>, cmd: &str, args: Value) -> Result<String> {
        if cmd == "rpc" {
            let id = args["id"]
                .as_str()
                .or(args["hostId"].as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: hostId",
                    )
                    .param("param", "hostId")
                })?;
            let method = args["method"].as_str().ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.missingParam",
                    "Missing parameter: method",
                )
                .param("param", "method")
            })?;
            let params = args["params"].clone();
            return self.rpc_raw(&id, method, params).await;
        }
        let v = self.call(cmd, args).await?;
        Ok(serde_json::to_string(&v)?)
    }

    pub async fn call(self: &Arc<Self>, cmd: &str, args: Value) -> Result<Value> {
        let id = || -> Result<String> {
            args["id"]
                .as_str()
                .or(args["hostId"].as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: hostId",
                    )
                    .param("param", "hostId")
                    .into()
                })
        };
        Ok(match cmd {
            "hosts.list" => {
                let hosts = self.store.lock().unwrap().hosts.clone();
                let list: Vec<Value> = hosts
                    .into_iter()
                    .map(|h| {
                        let mut status = self.conn(&h.id).status.lock().unwrap().clone();
                        if status.is_null() {
                            status = json!({ "status": "disconnected" });
                        }
                        json!({ "config": redact(&h), "status": status })
                    })
                    .collect();
                let (upgrades, upgrade_seq) = self.active_upgrades_snapshot();
                json!({
                    "hosts": list,
                    "localSupported": self.local_supported,
                    "upgrades": upgrades,
                    "upgradeSeq": upgrade_seq,
                })
            }
            "hosts.save" => {
                let mut h: HostConfig = serde_json::from_value(args["host"].clone())?;
                if h.kind == HostKind::Local {
                    h.name = "Local".into();
                }
                // The frontend gets a redacted config; restore masked SSH secrets only when `(kind, host, port, user, jump_host_id)`
                // are unchanged so a modified endpoint or jump path cannot transplant stored credentials.
                if let Ok(old) = self.host(&h.id) {
                    if let (Some(new), Some(old_ssh)) = (h.ssh.as_mut(), old.ssh.as_ref()) {
                        let same_endpoint = h.kind == old.kind
                            && new.host == old_ssh.host
                            && new.port == old_ssh.port
                            && new.user == old_ssh.user
                            && new.jump_host_id == old_ssh.jump_host_id;
                        for (field, n, o) in [
                            ("password", &mut new.password, &old_ssh.password),
                            ("passphrase", &mut new.passphrase, &old_ssh.passphrase),
                            ("keyText", &mut new.key_text, &old_ssh.key_text),
                        ] {
                            if n == REDACTED {
                                if !same_endpoint {
                                    return Err(AppError::coded(
                                        error_codes::INVALID_PARAMS,
                                        "common.invalidParam",
                                        format!(
                                            "SSH target changed; please re-enter {field} instead of submitting a masked value"
                                        ),
                                    )
                                    .param("param", field)
                                    .into());
                                }
                                *n = o.clone();
                            }
                        }
                    }
                    if h.kind == old.kind && h.pairing.as_deref() == Some(REDACTED) {
                        h.pairing = old.pairing.clone();
                    }
                }
                if h.kind == HostKind::Relay {
                    let uri = h.pairing.clone().unwrap_or_default();
                    // A freshly pasted / scanned pairing link: complete pairing first; what's saved is the pairing credential (including this device's own private key)
                    let cred = if uri.trim().starts_with("yiconsole://pair?") {
                        let offer = yi_link::PairOffer::parse(&uri)?;
                        let me = args["clientName"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty()).unwrap_or_else(device_name);
                        // Already paired with this computer: keep the existing identity and host entry; re-pairing is an update, so neither side gets a duplicate
                        let prev = self.paired_with(&offer.device, &h.id);
                        let cred = yi_link::client_pair(&offer, &me, prev.as_ref().map(|(_, c)| c.me.clone())).await?;
                        if let Some((old, _)) = prev {
                            h.id = old.id;
                            if h.name.trim().is_empty() {
                                h.name = old.name;
                            }
                            h.remote_os = h.remote_os.or(old.remote_os);
                            h.remote_arch = h.remote_arch.or(old.remote_arch);
                        }
                        cred
                    } else {
                        yi_link::Credential::parse(&uri)?
                    };
                    if h.name.trim().is_empty() {
                        h.name = cred.name.clone();
                    }
                    h.pairing = Some(cred.to_uri());
                }
                let (h, affected) = {
                    let mut st = self.store.lock().unwrap();
                    let old = if h.id.is_empty() { None } else { st.get(&h.id) };
                    let h = st.upsert(h);
                    st.save()?;
                    let conn_changed = old
                        .as_ref()
                        .is_some_and(|o| o.kind != h.kind || o.ssh != h.ssh || o.pairing != h.pairing);
                    let mut affected = Vec::new();
                    if conn_changed {
                        affected.push(h.id.clone());
                        for other in &st.hosts {
                            if other.id != h.id && other.ssh.as_ref().is_some_and(|t| t.jump_host_id == h.id) {
                                affected.push(other.id.clone());
                            }
                        }
                    }
                    (h, affected)
                };
                for aid in affected {
                    let conn = self.conn(&aid);
                    conn.config_ver.fetch_add(1, Ordering::SeqCst);
                    self.auto_tried.lock().unwrap().remove(&aid);
                    self.cancel_upgrade(&aid);
                    if conn.running.load(Ordering::SeqCst) {
                        conn.kick.notify_waiters();
                    }
                }
                tokio::spawn(self.clone().sync_proxy_hosts());
                json!(redact(&h))
            }
            "hosts.delete" => {
                let id = id()?;
                let via: Vec<String> = self
                    .store
                    .lock()
                    .unwrap()
                    .hosts
                    .iter()
                    .filter(|h| h.via_host_id.as_deref() == Some(id.as_str()))
                    .map(|h| h.id.clone())
                    .collect();
                for x in via.iter().chain(std::iter::once(&id)) {
                    self.disconnect(x).await;
                    self.conns.lock().unwrap().remove(x);
                    self.auto_tried.lock().unwrap().remove(x);
                }
                {
                    let mut st = self.store.lock().unwrap();
                    for x in via.iter().chain(std::iter::once(&id)) {
                        st.remove(x);
                    }
                    st.save()?;
                }
                self.forwards
                    .lock()
                    .unwrap()
                    .retain(|_, f| !via.iter().chain(std::iter::once(&id)).any(|x| *x == f.info.lock().unwrap().host_id));
                let removed_ids: Vec<String> = via.into_iter().chain(std::iter::once(id)).collect();
                let sc = self.session_cache.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for x in &removed_ids {
                        let _ = sc.delete_host(x);
                    }
                })
                .await;
                tokio::spawn(self.clone().sync_proxy_hosts());
                Value::Null
            }
            // Recognize a link pasted by the user and preview it in the UI; keys and tokens are never returned
            "relay.parseLink" => {
                let uri = args["uri"].as_str().unwrap_or("").trim();
                if uri.starts_with("yiconsole://pair?") {
                    let p = yi_link::PairOffer::parse(uri)?;
                    json!({ "kind": "pair", "name": p.name, "device": p.device, "url": p.relay, "pinned": !p.fp.is_empty() })
                } else {
                    let a = yi_link::RelayAccess::parse(uri)?;
                    json!({ "kind": "relay", "url": a.url, "pinned": !a.fp.is_empty(), "hasInvite": !a.invite.is_empty() })
                }
            }
            // Relay servers used by saved relay devices (deduplicated), for one-click reuse in "enable relay on this machine"
            "relay.known" => {
                let hosts = self.store.lock().unwrap().hosts.clone();
                let mut seen = std::collections::HashSet::new();
                let list: Vec<Value> = hosts
                    .iter()
                    .filter(|h| h.kind == HostKind::Relay)
                    .filter_map(|h| Some((h, yi_link::Credential::parse(h.pairing.as_deref()?).ok()?)))
                    .filter(|(_, p)| seen.insert((p.relay.clone(), p.fp.clone())))
                    .map(|(h, p)| json!({ "hostId": h.id, "name": h.name, "url": p.relay }))
                    .collect();
                json!(list)
            }
            // Enable the same relay on the target host as a saved relay device: ask that computer to get a one-time invite from the relay
            // (the relay must have --device-invites); the invite link only passes through here and never reaches the UI
            "relay.reuse" => {
                let target = id()?;
                let from = args["fromHostId"].as_str().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: fromHostId",
                    )
                    .param("param", "fromHostId")
                })?;
                let src = self.host(from)?;
                let src_rpc = self.conn(from).rpc();
                let src_rpc = src_rpc.ok_or_else(|| {
                    AppError::disconnected(
                        "host.namedNotConnectedConnectFirst",
                        format!("{} is not connected; connect to it first and try again", src.name),
                    )
                    .param("name", src.name.clone())
                })?;
                let inv = src_rpc.call("relay.invite", json!({})).await?;
                let link = inv["link"]
                    .as_str()
                    .ok_or_else(|| {
                        AppError::unsupported(
                            "host.daemonTooOld",
                            format!("yi-agentd on {} is too old", src.name),
                        )
                        .param("name", src.name.clone())
                    })?
                    .to_string();
                let rpc = self.conn(&target).rpc();
                let rpc = rpc.ok_or_else(|| {
                    AppError::disconnected("host.notConnected", "Host is not connected")
                })?;
                rpc.call("relay.configure", json!({ "link": link, "enabled": true })).await?
            }
            // ---------- Port forwarding ----------
            // {id, port, localPort?, label?} -> ForwardInfo; returned directly if already forwarding
            "ports.forward" => {
                let id = id()?;
                let port = args["port"]
                    .as_u64()
                    .filter(|p| (1..=65535).contains(p))
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "forward.invalidPort",
                            "Invalid port",
                        )
                    })? as u16;
                let key = format!("{id}/{port}");
                if let Some(f) = self.forwards.lock().unwrap().get(&key) {
                    return Ok(json!(f.snapshot()));
                }
                let h = self.host(&id)?;
                let label = args["label"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                let f = if h.kind == HostKind::Local {
                    Arc::new(forward::direct(&id, port, label))
                } else {
                    let me = Arc::downgrade(self);
                    let hid = id.clone();
                    let open: forward::Opener = Arc::new(move || {
                        let me = me.clone();
                        let hid = hid.clone();
                        Box::pin(async move {
                            let me = me.upgrade().ok_or_else(|| {
                                AppError::disconnected("client.closed", "Client is closed")
                            })?;
                            me.open_port(&hid, port).await
                        })
                    });
                    let local = args["localPort"].as_u64().map(|p| p as u16);
                    forward::start(&id, port, local, label, open).await?
                };
                let snap = f.snapshot();
                self.forwards.lock().unwrap().insert(key, f);
                self.emit(json!({"type": "ports.changed"}));
                json!(snap)
            }
            "ports.unforward" => {
                let id = id()?;
                let port = args["port"].as_u64().unwrap_or(0);
                self.forwards.lock().unwrap().remove(&format!("{id}/{port}"));
                self.emit(json!({"type": "ports.changed"}));
                Value::Null
            }
            // {id?} -> [ForwardInfo]: lists all without id
            "ports.forwards" => {
                let only = args["id"].as_str().or(args["hostId"].as_str()).map(str::to_string);
                let mut v: Vec<_> = self
                    .forwards
                    .lock()
                    .unwrap()
                    .values()
                    .map(|f| f.snapshot())
                    .filter(|f| only.as_deref().is_none_or(|h| h == f.host_id))
                    .collect();
                v.sort_by(|a, b| (&a.host_id, a.port).cmp(&(&b.host_id, b.port)));
                json!(v)
            }
            // {id, sessionId} -> {url}: opens a short-lived authenticated local proxy for CDP DevTools
            "browser.devtools.open" => {
                let id = id()?;
                let sid = args["sessionId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing parameter: sessionId",
                        )
                        .param("param", "sessionId")
                    })?
                    .to_string();
                let info = self.rpc(&id, yi_proto::methods::BROWSER_SESSION_DEVTOOLS, json!({ "sessionId": sid })).await?;
                let port = info["port"]
                    .as_u64()
                    .filter(|p| (1..=65535).contains(p))
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "devtools.invalidPort",
                            "Invalid DevTools port",
                        )
                    })? as u16;
                let target_id = info["targetId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "devtools.missingTargetId",
                            "Missing DevTools target ID",
                        )
                    })?
                    .to_string();
                let me = Arc::downgrade(self);
                let hid = id.clone();
                let open: forward::Opener = Arc::new(move || {
                    let me = me.clone();
                    let hid = hid.clone();
                    Box::pin(async move {
                        let me = me.upgrade().ok_or_else(|| {
                            AppError::disconnected("client.closed", "Client is closed")
                        })?;
                        me.open_port(&hid, port).await
                    })
                });
                let proxy = DevToolsProxy::start(port, target_id, open).await?;
                let url = proxy.url.clone();
                let mut m = self.devtools.lock().unwrap();
                m.retain(|_, p| !p.is_closed());
                m.insert(format!("{id}/{sid}"), proxy);
                json!({ "url": url })
            }
            // {id, sessionId} -> null: revokes any ephemeral DevTools proxy for this browser session
            "browser.devtools.close" => {
                let id = id()?;
                let sid = args["sessionId"].as_str().map(str::trim).unwrap_or("");
                let mut m = self.devtools.lock().unwrap();
                if sid.is_empty() {
                    let prefix = format!("{id}/");
                    m.retain(|k, _| !k.starts_with(&prefix));
                } else {
                    m.remove(&format!("{id}/{sid}"));
                }
                Value::Null
            }
            // {id, root, mode?} -> {token}: lets browser tabs or offline chat embeds preview HTML in this directory
            "preview.root" => {
                let id = id()?;
                let root = args["root"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing parameter: root",
                        )
                        .param("param", "root")
                    })?;
                let chat_embed = args["mode"].as_str() == Some("chat");
                let token = if chat_embed {
                    self.previews.chat_root_token(&id, root)
                } else {
                    self.previews.token(&id, root)
                };
                json!({ "token": token })
            }
            // {html, kind?, allowExternal?} -> {token}: issues a sandboxed in-memory token for inline HTML / scripted SVG
            "preview.inline" => {
                let html = args["html"].as_str().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: html",
                    )
                    .param("param", "html")
                })?;
                let is_svg = args["kind"].as_str() == Some("svg");
                let allow_external = args["allowExternal"].as_bool() == Some(true);
                let token = self.previews.inline_token(html, is_svg, allow_external)?;
                json!({ "token": token })
            }
            // {id, path, kind?, allowExternal?} -> {token, path, size?, modified?, mimeType?, rangeSupported?}:
            // issues a streaming preview token for a file
            "preview.file" => {
                let id = id()?;
                let raw_path = args["path"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing parameter: path",
                        )
                        .param("param", "path")
                    })?;
                let kind_str = args["kind"].as_str().unwrap_or("");
                let file_kind = crate::preview::PreviewFileKind::from_str_opt(kind_str);
                let want_http_stream =
                    args["httpStream"].as_bool() == Some(true) && file_kind.is_stream_media();
                let allow_external =
                    matches!(file_kind, crate::preview::PreviewFileKind::Html) && args["allowExternal"].as_bool() == Some(true);
                let h = self.host(&id)?;
                let max_bytes: u64 = match file_kind {
                    crate::preview::PreviewFileKind::Image => 10 * 1024 * 1024,
                    crate::preview::PreviewFileKind::Video | crate::preview::PreviewFileKind::Audio => {
                        4 * 1024 * 1024 * 1024
                    }
                    _ => 50 * 1024 * 1024,
                };
                if h.kind == HostKind::Local {
                    let p = crate::localipc::expand_path(raw_path);
                    let (resolved, size, modified, identity, mime_opt) = tokio::task::spawn_blocking(
                        move || -> Result<(String, u64, i64, crate::preview::FileIdentity, Option<&'static str>)> {
                            use std::io::Read;
                            let mut file = open_local_preview_file(&p)?;
                            let meta = file.metadata()?;
                            if !meta.is_file() {
                                return Err(AppError::coded(
                                    error_codes::INVALID_PARAMS,
                                    "preview.notAFile",
                                    "Not a valid file",
                                )
                                .into());
                            }
                            let size = meta.len();
                            if size > max_bytes {
                                return Err(match file_kind {
                                    crate::preview::PreviewFileKind::Image => AppError::coded(
                                        error_codes::INVALID_PARAMS,
                                        "preview.imageTooLarge",
                                        "Image exceeds 10 MB and cannot be previewed",
                                    ),
                                    crate::preview::PreviewFileKind::Video | crate::preview::PreviewFileKind::Audio => {
                                        AppError::coded(
                                            error_codes::INVALID_PARAMS,
                                            "preview.fileTooLarge",
                                            "File is too large and exceeds the limit",
                                        )
                                    }
                                    _ => AppError::coded(
                                        error_codes::INVALID_PARAMS,
                                        "preview.fileTooLarge50Mb",
                                        "File exceeds 50 MB and is too large",
                                    ),
                                }
                                .into());
                            }
                            let sniffed_mime = match file_kind {
                                crate::preview::PreviewFileKind::Video
                                | crate::preview::PreviewFileKind::Audio
                                | crate::preview::PreviewFileKind::Html => {
                                    let mut head = Vec::new();
                                    (&mut file)
                                        .take(yi_proto::media::SNIFF_PREFIX_BYTES as u64)
                                        .read_to_end(&mut head)?;
                                    match file_kind {
                                        crate::preview::PreviewFileKind::Video => {
                                            let m = yi_proto::media::sniff_video(&head).ok_or_else(|| {
                                                AppError::coded(
                                                    error_codes::INVALID_PARAMS,
                                                    "fs.notVideo",
                                                    "File is not a supported video",
                                                )
                                            })?;
                                            Some(m)
                                        }
                                        crate::preview::PreviewFileKind::Audio => {
                                            let m = yi_proto::media::sniff_audio(&head).ok_or_else(|| {
                                                AppError::coded(
                                                    error_codes::INVALID_PARAMS,
                                                    "fs.notAudio",
                                                    "File is not a supported audio file",
                                                )
                                            })?;
                                            Some(m)
                                        }
                                        crate::preview::PreviewFileKind::Html => {
                                            if !yi_proto::media::sniff_html(&head) {
                                                return Err(AppError::coded(
                                                    error_codes::INVALID_PARAMS,
                                                    "fs.notHtml",
                                                    "File is not an HTML file",
                                                )
                                                .into());
                                            }
                                            Some("text/html; charset=utf-8")
                                        }
                                        _ => None,
                                    }
                                }
                                _ => None,
                            };
                            let identity = local_file_identity(&file, &meta)?;
                            let modified = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            Ok((p.display().to_string(), size, modified, identity, sniffed_mime))
                        },
                    )
                    .await??;
                    let token = self.previews.file_token_ext(
                        &id,
                        &resolved,
                        Some(identity),
                        max_bytes,
                        file_kind,
                        allow_external,
                        true,
                    );
                    let mut out = json!({ "token": token, "path": resolved, "size": size, "modified": modified, "rangeSupported": true });
                    if let Some(m) = mime_opt {
                        out["mimeType"] = json!(m);
                    }
                    if want_http_stream {
                        if let Ok(base) = self.ensure_media_http_base().await {
                            out["httpBase"] = json!(base);
                        }
                    }
                    out
                } else if matches!(
                    file_kind,
                    crate::preview::PreviewFileKind::Video
                        | crate::preview::PreviewFileKind::Audio
                        | crate::preview::PreviewFileKind::Html
                ) {
                    let r = self
                        .rpc(
                            &id,
                            "fs.read",
                            json!({ "path": raw_path, "media": kind_str, "strict": true, "probe": true }),
                        )
                        .await?;
                    let range_supported = r["rangeSupported"].as_bool() == Some(true);
                    let size = r["size"].as_u64();
                    let modified = r["modified"].as_i64();
                    let resolved = r["path"].as_str().unwrap_or(raw_path);
                    let eff_max = if range_supported { max_bytes } else { 50 * 1024 * 1024 };
                    if r["tooBig"].as_bool() == Some(true) || size.is_some_and(|sz| sz > eff_max) {
                        return Err(if !range_supported {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "preview.fileTooLarge50Mb",
                                "File exceeds 50 MB and is too large",
                            )
                        } else {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "preview.fileTooLarge",
                                "File is too large and exceeds the limit",
                            )
                        }
                        .into());
                    }
                    let token = self.previews.file_token_ext(
                        &id,
                        resolved,
                        None,
                        eff_max,
                        file_kind,
                        allow_external,
                        range_supported,
                    );
                    let mut out = json!({
                        "token": token,
                        "path": resolved,
                        "size": size,
                        "modified": modified,
                        "mimeType": r["mimeType"],
                        "rangeSupported": range_supported,
                    });
                    if want_http_stream {
                        if let Ok(base) = self.ensure_media_http_base().await {
                            out["httpBase"] = json!(base);
                        }
                    }
                    out
                } else if matches!(file_kind, crate::preview::PreviewFileKind::Image) {
                    let r = self
                        .rpc(&id, "fs.read", json!({ "path": raw_path, "image": true, "probe": true }))
                        .await?;
                    if r["tooBig"].as_bool() == Some(true) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "preview.imageTooLarge",
                            "Image exceeds 10 MB and cannot be previewed",
                        )
                        .into());
                    }
                    let resolved = r["path"].as_str().unwrap_or(raw_path);
                    let token = self.previews.file_token_ext(
                        &id,
                        resolved,
                        None,
                        max_bytes,
                        file_kind,
                        false,
                        false,
                    );
                    json!({ "token": token, "path": resolved, "size": r["size"], "mimeType": r["mimeType"] })
                } else {
                    let token = self.previews.file_token_ext(
                        &id,
                        raw_path,
                        None,
                        max_bytes,
                        file_kind,
                        false,
                        false,
                    );
                    json!({ "token": token, "path": raw_path })
                }
            }
            // Open a URL in the system default program (http / https / safe mailto only)
            "url.open" => {
                let url = args["url"].as_str().unwrap_or("").to_string();
                if !is_safe_open_url(&url) {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "url.httpOnly",
                        "Only http://, https://, and safe mailto: URLs can be opened",
                    )
                    .into());
                }
                tokio::task::spawn_blocking(move || open_url(&url)).await??;
                Value::Null
            }
            "hosts.importSshConfig" => json!(tokio::task::spawn_blocking(crate::sshconfig::load_default).await?),
            "hosts.connect" => {
                let id = id()?;
                let (tx, rx) = oneshot::channel();
                let c = self.conn(&id);
                c.stop.store(false, Ordering::SeqCst);
                if c.running.load(Ordering::SeqCst) {
                    c.kick.notify_waiters();
                    return Ok(c.status.lock().unwrap().clone());
                }
                self.clone().ensure_loop(&id, Some(tx));
                match rx.await {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => return Err(e),
                    Err(_) => {
                        return Err(AppError::disconnected(
                            "host.connectCancelled",
                            "Connection cancelled",
                        )
                        .into())
                    }
                }
            }
            "hosts.disconnect" => {
                self.disconnect(&id()?).await;
                Value::Null
            }
            "hosts.trustKey" => {
                let id = id()?;
                let h = self.host(&id)?;
                let fp = args["fingerprint"].as_str().unwrap_or("").to_string();
                let t = match (h.ssh.as_ref(), args["jump"].as_bool().unwrap_or(false)) {
                    (Some(s), true) => self
                        .host(&s.jump_host_id)?
                        .ssh
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "ssh.invalidJumpHost",
                                "Invalid jump host configuration",
                            )
                        })?,
                    (Some(s), false) => s.clone(),
                    _ => {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "ssh.notSshHost",
                            "Not an SSH host",
                        )
                        .into())
                    }
                };
                self.known
                    .approved
                    .lock()
                    .unwrap()
                    .insert(format!("{}:{}", t.host, t.port), fp);
                Value::Null
            }
            "hosts.installService" => {
                let id = id()?;
                let h = self.host(&id)?;
                match h.kind {
                    HostKind::Ssh => {
                        let s = self.ssh_session(&h).await?;
                        let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                        json!(deploy::install_service(&s, &p).await?)
                    }
                    HostKind::Local => {
                        let exe = self.local_yi_agentd_async().await?;
                        let mut cmd = tokio::process::Command::new(exe);
                        cmd.arg("install");
                        #[cfg(windows)]
                        cmd.creation_flags(0x0800_0000);
                        let out = cmd.output().await?;
                        json!(format!(
                            "{}{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        ))
                    }
                    HostKind::Relay | HostKind::Proxy => {
                        return Err(AppError::unsupported(
                            "deploy.installServiceOnHostDirectly",
                            "Run `yi-agentd install` directly on that computer",
                        )
                        .into())
                    }
                }
            }
            "hosts.upgrade" => {
                self.upgrade(&id()?).await?;
                Value::Null
            }
            "hosts.cancelUpgrade" => {
                let hid = id()?;
                self.auto_tried.lock().unwrap().insert(hid.clone());
                self.cancel_upgrade(&hid);
                Value::Null
            }
            "client.getSettings" => {
                let s = self.settings.lock().unwrap().clone();
                json!({
                    "settings": s,
                    "detectedProxy": yi_link::proxy::describe(),
                    "detectedProxyDetail": detected_proxy_detail(),
                })
            }
            "client.setSettings" => {
                // Only change the parts passed in (e.g. just proxy); keep the rest of the current settings
                let mut cur = serde_json::to_value(self.settings.lock().unwrap().clone())?;
                if let (Some(cur), Some(new)) = (cur.as_object_mut(), args["settings"].as_object()) {
                    for (k, v) in new {
                        cur.insert(k.clone(), v.clone());
                    }
                }
                let s: ClientSettings = serde_json::from_value(cur)?;
                s.apply()?;
                s.save(&self.data_dir)?;
                let max_bytes = s.session_cache.max_bytes();
                *self.settings.lock().unwrap() = s.clone();
                let sc = self.session_cache.clone();
                let _ = tokio::task::spawn_blocking(move || sc.set_max_bytes(max_bytes)).await;
                if let Some(hook) = self.settings_hook.lock().unwrap().clone() {
                    hook(&s);
                }
                // Only affects connections made later; existing ones aren't interrupted
                json!({
                    "settings": s,
                    "detectedProxy": yi_link::proxy::describe(),
                    "detectedProxyDetail": detected_proxy_detail(),
                })
            }
            "client.setUiState" => {
                let fg = args.get("foreground").and_then(|v| v.as_bool());
                let active = if args.get("activeHostId").is_some() || args.get("activeSessionId").is_some() {
                    Some(
                        args["activeHostId"]
                            .as_str()
                            .zip(args["activeSessionId"].as_str())
                            .filter(|(h, s)| !h.is_empty() && !s.is_empty())
                            .map(|(h, s)| (h.to_string(), s.to_string())),
                    )
                } else {
                    None
                };
                let lang = args["lang"].as_str().map(str::to_string);
                self.set_ui_state(fg, active, lang);
                Value::Null
            }
            "client.foregroundResume" => {
                let secs = args["suspendedSecs"].as_u64().unwrap_or(0);
                self.on_foreground_resume(secs);
                Value::Null
            }
            "client.networkChanged" => {
                let available = args["available"].as_bool().unwrap_or(true);
                let kind = args["kind"].as_str().unwrap_or("other").to_string();
                self.on_network_changed(available, kind);
                Value::Null
            }
            "client.statusSummary" => {
                let (connected, total) = self.status_summary();
                json!({ "connected": connected, "total": total })
            }
            "sessionCache.get" => {
                let host_id = args["hostId"].as_str().unwrap_or("").to_string();
                let session_id = args["sessionId"].as_str().unwrap_or("").to_string();
                if host_id.is_empty() || session_id.is_empty() || self.is_local_host(&host_id) {
                    json!({ "hit": false })
                } else {
                    let sc = self.session_cache.clone();
                    let snap = tokio::task::spawn_blocking(move || sc.get(&host_id, &session_id)).await?;
                    match snap {
                        Some(snapshot) => json!({ "hit": true, "snapshot": snapshot }),
                        None => json!({ "hit": false }),
                    }
                }
            }
            "sessionCache.put" => {
                let snap: CachedSessionSnapshot = serde_json::from_value(args)?;
                if snap.host_id.is_empty() || snap.session_id.is_empty() || self.is_local_host(&snap.host_id) {
                    let sc = self.session_cache.clone();
                    let st = tokio::task::spawn_blocking(move || sc.stats()).await?;
                    json!(st)
                } else {
                    let sc = self.session_cache.clone();
                    let st = tokio::task::spawn_blocking(move || sc.put(snap)).await??;
                    json!(st)
                }
            }
            "sessionCache.delete" => {
                let host_id = args["hostId"].as_str().unwrap_or("").to_string();
                let session_id = args["sessionId"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                let sc = self.session_cache.clone();
                let st = tokio::task::spawn_blocking(move || {
                    if host_id.is_empty() {
                        Ok(sc.stats())
                    } else if let Some(sid) = session_id {
                        sc.delete_session(&host_id, &sid)
                    } else {
                        sc.delete_host(&host_id)
                    }
                })
                .await??;
                json!(st)
            }
            "sessionCache.stats" => {
                let sc = self.session_cache.clone();
                let st = tokio::task::spawn_blocking(move || sc.stats()).await?;
                json!(st)
            }
            "sessionCache.clear" => {
                let sc = self.session_cache.clone();
                let st = tokio::task::spawn_blocking(move || sc.clear()).await??;
                json!(st)
            }
            "pairing.parse" => {
                let p = yi_link::PairOffer::parse(args["uri"].as_str().unwrap_or(""))?;
                json!({ "relay": p.relay, "device": p.device, "name": p.name, "pinned": !p.fp.is_empty() })
            }
            "rpc" => {
                let id = id()?;
                let method = args["method"].as_str().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: method",
                    )
                    .param("param", "method")
                })?;
                let params = args["params"].clone();
                self.rpc(&id, method, params).await?
            }
            _ => {
                #[cfg(test)]
                {
                    let hook = self.test_cmd_hook.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        return hook(cmd, args).await;
                    }
                }
                let target = self
                    .exts
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|e| e.handles(cmd))
                    .cloned();
                match target {
                    Some(ext) => ext.call(cmd, args).await?,
                    None => return Err(AppError::method_not_found(cmd).into()),
                }
            }
        })
    }
}

fn pct_decode_fully(input: &str) -> String {
    let mut cur = input.to_string();
    for _ in 0..8 {
        let next = crate::preview::pct_decode(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

fn has_encoded_control_char(s: &str, allow_crlf: bool) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                let b = ((hi << 4) | lo) as u8;
                let is_crlf = b == b'\r' || b == b'\n';
                if (b < 0x20 && !(allow_crlf && is_crlf)) || b == 0x7f {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Validate a URL for `url.open`: allow `http://`, `https://`, and safe RFC 6068 `mailto:` URLs
/// without control/shell chars, percent-encoded control bytes, or non-allowlisted query headers.
pub(super) fn is_safe_open_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    if lower.starts_with("mailto:") {
        let rest = &url["mailto:".len()..];
        let (addr, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        if has_encoded_control_char(addr, false)
            || pct_decode_fully(addr).chars().any(|c| c.is_control())
        {
            return false;
        }
        if let Some(q) = query {
            // Reject any percent-encoded control byte (except %0A/%0D newlines inside message body)
            if has_encoded_control_char(q, true) {
                return false;
            }
            // Split on all common query separators (`&`, `;`, `?`) and require strict RFC 6068 header allowlist
            for kv in q.split(['&', ';', '?']) {
                if kv.is_empty() {
                    continue;
                }
                let Some((raw_k, raw_v)) = kv.split_once('=') else {
                    return false;
                };
                // Standard mailto header keys are plain ASCII letters/hyphen and never require percent-encoding
                if raw_k.contains('%') {
                    return false;
                }
                let kl = raw_k.to_ascii_lowercase();
                if !matches!(kl.as_str(), "to" | "cc" | "bcc" | "subject" | "body" | "in-reply-to") {
                    return false;
                }
                // Also inspect fully decoded values to block nested `%00` or `%26attach%3d` smuggling
                let decoded_v = pct_decode_fully(raw_v);
                if decoded_v
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\r' | '\n'))
                {
                    return false;
                }
                for sub in decoded_v.split(['&', ';', '?']).skip(1) {
                    if let Some((sk, _)) = sub.split_once('=') {
                        let skl = sk.trim().to_ascii_lowercase();
                        if skl == "attach" || skl == "attachment" {
                            return false;
                        }
                    }
                }
            }
        }
        return true;
    }
    false
}

/// Open a URL with the system default program
fn open_url(url: &str) -> Result<()> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "ole32")]
        extern "system" {
            fn CoInitializeEx(pv_reserved: *mut std::ffi::c_void, dw_co_init: u32) -> i32;
            fn CoUninitialize();
        }
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }

        const COINIT_APARTMENTTHREADED: u32 = 0x2;
        const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
        let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
        // Initialize STA COM per Microsoft docs for ShellExecuteW (balanced with CoUninitialize on S_OK/S_FALSE)
        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1, // SW_SHOWNORMAL
            )
        };
        if hr == 0 || hr == 1 {
            unsafe { CoUninitialize() };
        }
        if rc <= 32 {
            anyhow::bail!("ShellExecuteW failed with code {rc}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/open")
            .arg("--")
            .arg(url)
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("open failed ({}): {}", out.status, err.trim());
        }
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    std::process::Command::new("xdg-open").arg(url).spawn()?;
    #[cfg(target_os = "android")]
    return Err(AppError::unsupported(
        "url.openInFrontendOnMobile",
        format!("Open links via the frontend on mobile: {url}"),
    )
    .param("url", url)
    .into());
    #[allow(unreachable_code)]
    Ok(())
}
