//! A single client connection: read JSON-RPC requests line by line and dispatch them, while forwarding the hub's broadcasts to this connection.

mod dispatch_agents_accounts;
mod dispatch_browser_cu_memory;
mod dispatch_fs_system;
mod dispatch_git_review;
mod dispatch_session;
#[cfg(test)]
mod tests;

use crate::hub::Hub;
use anyhow::Result;
use base64::Engine;
use yi_proto::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, watch, Notify};

const RESP_CHAN_CAP: usize = 256;
const EV_CHAN_CAP: usize = 256;
const WRITE_TIMEOUT: Duration = Duration::from_secs(45);

async fn wait_dead(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow_and_update() {
            return;
        }
    }
}

fn rollback_failed_subscribe(
    subs: &mut HashMap<String, u64>,
    sid: &str,
    gen: u64,
    prev_gen: Option<u64>,
    is_not_found: bool,
) {
    if subs.get(sid).copied() != Some(gen) {
        return;
    }
    match prev_gen {
        // Restore an already-established subscription on transient errors; only drop on NOT_FOUND or fresh failed subscribe.
        Some(prev) if !is_not_found => {
            subs.insert(sid.to_string(), prev);
        }
        _ => {
            subs.remove(sid);
        }
    }
}

fn to_rpc_error(e: &anyhow::Error) -> RpcError {
    let app = e.chain().find_map(|cause| cause.downcast_ref::<AppError>());
    let code = app.map(|a| a.code).unwrap_or(error_codes::INTERNAL);
    let data = app.and_then(|a| a.detail.clone());
    RpcError {
        code,
        message: e.to_string(),
        data,
    }
}

pub(crate) fn agents(hub: &Hub, refresh: bool) -> Vec<AgentInfo> {
    let settings = hub.settings.read().unwrap().clone();
    hub.agents.detect(&settings, &hub.accounts, refresh)
}

pub(crate) fn tools(hub: &Hub, refresh: bool) -> Vec<ToolInfo> {
    let settings = hub.settings.read().unwrap().clone();
    hub.agents.legacy_tools(&settings, &hub.accounts, refresh)
}

pub(crate) fn acp_agents(hub: &Hub, refresh: bool) -> Vec<AcpAgentInfo> {
    let settings = hub.settings.read().unwrap().clone();
    hub.agents.legacy_acp_agents(&settings, &hub.accounts, refresh)
}

/// A local peer process started by this daemon (an AI tool or its children). Unknown pids count as such
fn from_tool(peer_pid: Option<u32>) -> bool {
    peer_pid
        .filter(|&pid| pid != 0)
        .map_or(true, crate::bot_mcp::spawned_by_daemon)
}

fn clients_changed(hub: &Hub) {
    let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
        session_id: None,
        method: methods::EV_CLIENTS_CHANGED,
        params: json!({}),
    }));
}

/// Strict allowlist of IPC methods that daemon-spawned AI tools (and their child processes) may call.
/// Every allowed MCP proxy method performs its own per-session ticket & policy verification.
fn is_tool_allowed_method(method: &str) -> bool {
    matches!(
        method,
        methods::PING
            | methods::COMPUTER_USE_MCP
            | methods::BROWSER_USE_MCP
            | methods::MEMORY_MCP
            | methods::SESSION_MCP
            | methods::REVIEW_MCP
            | methods::CONSOLE_MCP
            | methods::MCP_CANCEL
            | methods::BOT_MCP
            | methods::CLIENT_MCP_PROXY
    )
}

pub async fn serve_conn<R, W>(hub: Arc<Hub>, r: R, mut w: W, peer: &str)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(r);
    let mut first = String::new();
    if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
        crate::info!("client disconnected ({peer})");
        return;
    }
    // `yi-agentd bridge` coming in over SSH first sends a marker line: this connection on local IPC is actually remote.
    // Determine `is_tool` from local IPC peer credentials BEFORE honoring `BRIDGE_REMOTE_MARK` or raw tunnel handoffs
    // (`proxy.connect` / `port.connect`), so a daemon-spawned AI tool can never bypass tool restrictions.
    let local_ipc = peer == "local";
    let peer_pid = crate::transport::PEER_PID.try_with(|pid| *pid).ok().flatten();
    let is_tool = local_ipc && from_tool(peer_pid);
    let mut peer = peer;
    if local_ipc && first.trim() == yi_proto::BRIDGE_REMOTE_MARK {
        peer = "ssh";
        first.clear();
        if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
            return;
        }
    }
    let local = peer == "local";
    let _protected_pid_guard = match peer_pid {
        Some(pid) if local && !is_tool => hub.desktop.register_protected_pid(pid),
        _ => None,
    };
    crate::info!("client connected ({peer})");
    // If the first message is proxy.connect or port.connect, reject tool subprocesses before handing off the raw stream.
    if let Ok(req) = serde_json::from_str::<Request>(&first) {
        if req.method == methods::PROXY_CONNECT || req.method == methods::PORT_CONNECT {
            if is_tool {
                let err = AppError::forbidden(
                    "server.toolProcessForbidden",
                    format!("Processes started by AI tools cannot call {} directly", req.method),
                )
                .param("method", req.method.clone());
                let resp = Response {
                    id: req.id,
                    result: None,
                    error: Some(to_rpc_error(&err.into())),
                };
                let mut line = serde_json::to_string(&resp).unwrap();
                line.push('\n');
                let _ = w.write_all(line.as_bytes()).await;
                let _ = w.flush().await;
                return;
            }
            if req.method == methods::PROXY_CONNECT {
                let target = req.params["hostId"].as_str().unwrap_or("").to_string();
                crate::proxy::serve(reader, w, req.id, &target).await;
                return;
            }
            let port = req.params["port"].as_u64().unwrap_or(0).min(65535) as u16;
            crate::info!("port.connect {port} ({peer})");
            crate::ports::serve_with_half_close(reader, w, req.id, port, !(cfg!(windows) && local_ipc)).await;
            return;
        }
    }
    let (resp_tx, mut resp_rx) = mpsc::channel::<String>(RESP_CHAN_CAP);
    let (ev_tx, mut ev_rx) = mpsc::channel::<String>(EV_CHAN_CAP);
    let resync_needed = Arc::new(AtomicBool::new(false));
    let resync_wake = Arc::new(Notify::new());
    let background = Arc::new(AtomicBool::new(false));
    let (dead_tx, mut dead_rx) = watch::channel(false);
    let subs: Arc<Mutex<HashMap<String, u64>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut sub_seq: u64 = 0;
    // Live views of AI browsers on this connection; dropping one stops its frames
    let views: Arc<Mutex<HashMap<String, crate::browser::View>>> = Arc::default();
    // Identifies this connection to the client MCP bridge (`client.hello`) and in-flight MCP cancellation registry
    static NEXT_CONN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let conn_id = NEXT_CONN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mcp_conn_id = Arc::new(format!("ipc-{conn_id}"));

    let resync_needed_w = resync_needed.clone();
    let resync_wake_w = resync_wake.clone();
    let writer = tokio::spawn(async move {
        let mut resp_open = true;
        let mut ev_open = true;
        loop {
            let mut line = if resync_needed_w.load(Ordering::Acquire) {
                match resp_rx.try_recv() {
                    Ok(l) => l,
                    Err(_) => {
                        resync_needed_w.store(false, Ordering::Release);
                        serde_json::to_string(&Notification {
                            method: "resync".into(),
                            params: json!({}),
                        })
                        .unwrap()
                    }
                }
            } else {
                if !resp_open && !ev_open {
                    break;
                }
                tokio::select! {
                    biased;
                    r = resp_rx.recv(), if resp_open => match r {
                        Some(l) => l,
                        None => {
                            resp_open = false;
                            continue;
                        }
                    },
                    _ = resync_wake_w.notified(), if resp_open || ev_open => {
                        if !resync_needed_w.swap(false, Ordering::AcqRel) {
                            continue;
                        }
                        serde_json::to_string(&Notification {
                            method: "resync".into(),
                            params: json!({}),
                        })
                        .unwrap()
                    }
                    e = ev_rx.recv(), if ev_open => match e {
                        Some(l) => l,
                        None => {
                            ev_open = false;
                            continue;
                        }
                    },
                }
            };
            line.push('\n');
            if !matches!(tokio::time::timeout(WRITE_TIMEOUT, w.write_all(line.as_bytes())).await, Ok(Ok(()))) {
                break;
            }
            // Batch where possible: don't flush while more is queued
            if resp_rx.is_empty() && ev_rx.is_empty() && !resync_needed_w.load(Ordering::Acquire) {
                if !matches!(tokio::time::timeout(WRITE_TIMEOUT, w.flush()).await, Ok(Ok(()))) {
                    break;
                }
            }
        }
        let _ = dead_tx.send(true);
    });

    let peer_protocol = Arc::new(AtomicU32::new(1));
    // Tool subprocesses never receive global hub broadcasts (`session.updated`, `notify`, confirm prompts, etc.).
    let forward = if is_tool {
        tokio::spawn(async {})
    } else {
        let mut bus = hub.bus.subscribe();
        let subs2 = subs.clone();
        let ev_tx2 = ev_tx.clone();
        let resync_needed_f = resync_needed.clone();
        let resync_wake_f = resync_wake.clone();
        let bg_f = background.clone();
        let peer_protocol_f = peer_protocol.clone();
        tokio::spawn(async move {
            loop {
                match bus.recv().await {
                    Ok(ob) => {
                        if bg_f.load(Ordering::Acquire) {
                            let keep = match ob.method {
                                methods::EV_NOTIFY => true,
                                methods::EV_BOTS_EVENT => matches!(
                                    ob.params["type"].as_str(),
                                    Some("bots.notify" | "bots.attention" | "bots.interaction")
                                ),
                                _ => false,
                            };
                            if !keep {
                                continue;
                            }
                        }
                        if let Some(sid) = &ob.session_id {
                            if !subs2.lock().unwrap().contains_key(sid) {
                                continue;
                            }
                        }
                        let proto = peer_protocol_f.load(Ordering::Acquire);
                        let method = methods::notification_for_protocol(ob.method, proto);
                        let params = if method == methods::EV_ACP_AGENTS_UPDATED
                            && ob.method == methods::EV_AGENTS_UPDATED
                        {
                            let custom_only: Vec<AcpAgentInfo> = ob.params["agents"]
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|v| serde_json::from_value::<AgentInfo>(v.clone()).ok())
                                        .filter(|a| a.custom)
                                        .filter_map(|a| {
                                            let slug = a.id.custom_acp_slug()?.to_string();
                                            Some(AcpAgentInfo {
                                                id: slug,
                                                name: a.display_name,
                                                enabled: a.enabled,
                                                available: a.available,
                                                path: a.path,
                                                version: a.version,
                                                color: a.color,
                                                login_hint: a.login_hint,
                                            })
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            json!({ "agents": custom_only })
                        } else {
                            ob.params.clone()
                        };
                        let n = Notification {
                            method: method.to_string(),
                            params,
                        };
                        match ev_tx2.try_send(serde_json::to_string(&n).unwrap()) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                if !bg_f.load(Ordering::Acquire) {
                                    resync_needed_f.store(true, Ordering::Release);
                                    resync_wake_f.notify_one();
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // The client was too slow and dropped messages: have it resubscribe from lastSeq (deferred until foreground when backgrounded)
                        if !bg_f.load(Ordering::Acquire) {
                            resync_needed_f.store(true, Ordering::Release);
                            resync_wake_f.notify_one();
                        }
                    }
                    Err(_) => break,
                }
            }
        })
    };

    let mut lines = reader.lines();
    let mut pending = Some(first);
    loop {
        let line = match pending.take() {
            Some(l) => l,
            None => tokio::select! {
                biased;
                _ = wait_dead(&mut dead_rx) => break,
                res = lines.next_line() => match res {
                    Ok(Some(l)) => l,
                    _ => break,
                },
            },
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                crate::warn!("bad request: {e}");
                continue;
            }
        };
        if is_tool && !is_tool_allowed_method(&req.method) {
            let err = if grants_session_read(&req.method, &req.params) {
                AppError::forbidden(
                    "server.toolProcessSessionReadForbidden",
                    format!("Processes started by AI tools cannot grant or read other sessions ({})", req.method),
                )
            } else {
                AppError::forbidden(
                    "server.toolProcessForbidden",
                    format!("Processes started by AI tools cannot call {} directly", req.method),
                )
            }
            .param("method", req.method.clone());
            let resp = Response {
                id: req.id,
                result: None,
                error: Some(to_rpc_error(&err.into())),
            };
            if resp_tx.send(serde_json::to_string(&resp).unwrap()).await.is_err() {
                break;
            }
            continue;
        }
        if req.method == methods::HELLO {
            if let Some(v) = req.params["clientProtocol"].as_u64() {
                peer_protocol.store((v as u32).max(1), Ordering::Release);
            }
        }
        if req.method == methods::CLIENT_STATE {
            let bg = req.params["background"].as_bool().unwrap_or(false);
            background.store(bg, Ordering::Release);
            if bg {
                views.lock().unwrap().clear();
            }
            let resp = Response {
                id: req.id,
                result: Some(json!({ "background": bg })),
                error: None,
            };
            if resp_tx.send(serde_json::to_string(&resp).unwrap()).await.is_err() {
                break;
            }
            continue;
        }
        if matches!(
            req.method.as_str(),
            methods::BROWSER_VIEW_ATTACH | methods::BROWSER_VIEW_DETACH | methods::BROWSER_VIEW_ACK
        ) {
            // Execute live-view lifecycle methods inline in the read loop to guarantee strict FIFO ordering.
            let r = if is_tool && is_browser_admin_method(&req.method) {
                Err(AppError::forbidden(
                    "server.toolProcessForbidden",
                    format!("Processes started by AI tools cannot call {} directly", req.method),
                )
                .param("method", req.method.clone())
                .into())
            } else {
                match req.method.as_str() {
                    methods::BROWSER_VIEW_ATTACH => match s(&req.params, "sessionId") {
                        Ok(sid) => {
                            let prep = if crate::browser::is_panel_view_id(sid) {
                                match req.params["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                    Some(pid) => {
                                        if !crate::browser::is_safe_profile_id(pid) {
                                            Err(AppError::coded(
                                                error_codes::INVALID_PARAMS,
                                                "browser.invalidProfileId",
                                                "Invalid container ID",
                                            )
                                            .into())
                                        } else if hub.store.get_browser_profile(pid).ok().flatten().is_none() {
                                            Err(AppError::coded(
                                                error_codes::NOT_FOUND,
                                                "browser.profileNotFound",
                                                format!("Browser container not found: {pid}"),
                                            )
                                            .param("id", pid)
                                            .into())
                                        } else {
                                            let settings = hub.settings.read().unwrap().clone();
                                            hub.browsers.configure_panel_view(sid, pid, &settings)
                                        }
                                    }
                                    None => Ok(()),
                                }
                            } else {
                                match hub.info(sid) {
                                    Ok(info) if info.tool == ToolKind::Browser => {
                                        if let Some(meta) = info.browser.as_ref() {
                                            if meta.engine != yi_proto::BrowserEngine::Cdp {
                                                Err(AppError::unsupported(
                                                    "browser.requiresCdpMode",
                                                    "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
                                                )
                                                .into())
                                            } else {
                                                let settings = hub.settings.read().unwrap().clone();
                                                hub.browsers.configure_container(sid, &meta.profile_id, &settings)
                                            }
                                        } else {
                                            Ok(())
                                        }
                                    }
                                    _ => Ok(()),
                                }
                            };
                            match prep {
                                Ok(()) => {
                                    let opts = crate::browser::ViewOpts::new(local, &req.params);
                                    hub.browsers.attach(hub.clone(), sid, opts, ev_tx.clone()).map(|view| {
                                        views.lock().unwrap().insert(sid.to_string(), view);
                                        json!({"maxFps": opts.max_fps, "maxWidth": opts.max_width, "quality": opts.quality})
                                    })
                                }
                                Err(e) => Err(e),
                            }
                        }
                        Err(e) => Err(e),
                    },
                    methods::BROWSER_VIEW_DETACH => s(&req.params, "sessionId").map(|sid| {
                        views.lock().unwrap().remove(sid);
                        Value::Null
                    }),
                    _ => s(&req.params, "sessionId").map(|sid| {
                        if let Some(v) = views.lock().unwrap().get(sid) {
                            v.ack(req.params["seq"].as_u64().unwrap_or(0));
                        }
                        Value::Null
                    }),
                }
            };
            let resp = match r {
                Ok(result) => Response { id: req.id, result: Some(result), error: None },
                Err(e) => Response {
                    id: req.id,
                    result: None,
                    error: Some(to_rpc_error(&e)),
                },
            };
            if resp_tx.send(serde_json::to_string(&resp).unwrap()).await.is_err() {
                break;
            }
            continue;
        }
        if req.method == methods::SESSION_UNSUBSCRIBE {
            // Apply subscription lifecycle mutations inline in the read loop to guarantee strict FIFO ordering.
            let r = s(&req.params, "sessionId").map(|sid| {
                subs.lock().unwrap().remove(sid);
                Value::Null
            });
            let resp = match r {
                Ok(result) => Response { id: req.id, result: Some(result), error: None },
                Err(e) => Response {
                    id: req.id,
                    result: None,
                    error: Some(to_rpc_error(&e)),
                },
            };
            if resp_tx.send(serde_json::to_string(&resp).unwrap()).await.is_err() {
                break;
            }
            continue;
        }
        if req.method == methods::SESSION_SUBSCRIBE {
            if is_tool {
                let err = AppError::forbidden(
                    "server.toolProcessSessionReadForbidden",
                    format!("Processes started by AI tools cannot grant or read other sessions ({})", req.method),
                )
                .param("method", req.method.clone());
                let resp = Response {
                    id: req.id,
                    result: None,
                    error: Some(to_rpc_error(&err.into())),
                };
                if resp_tx.send(serde_json::to_string(&resp).unwrap()).await.is_err() {
                    break;
                }
                continue;
            }
            // Register the subscription inline in the read loop BEFORE spawning the backlog fetch so
            // back-to-back unsubscribe/subscribe RPCs always apply in strict wire FIFO order.
            let sid_opt = s(&req.params, "sessionId").ok().map(str::to_string);
            let sub_entry = sid_opt.as_ref().map(|sid| {
                sub_seq = sub_seq.wrapping_add(1);
                let prev = subs.lock().unwrap().insert(sid.clone(), sub_seq);
                (sub_seq, prev)
            });
            let hub = hub.clone();
            let subs = subs.clone();
            let tx = resp_tx.clone();
            tokio::spawn(async move {
                let id = req.id;
                let line = match subscribe_backlog_line(&hub, id, &req.params).await {
                    Ok(line) => line,
                    Err(e) => {
                        if let (Some(sid), Some((gen, prev))) = (sid_opt, sub_entry) {
                            let is_not_found = to_rpc_error(&e).code == error_codes::NOT_FOUND;
                            rollback_failed_subscribe(&mut subs.lock().unwrap(), &sid, gen, prev, is_not_found);
                        }
                        let resp = Response {
                            id,
                            result: None,
                            error: Some(to_rpc_error(&e)),
                        };
                        serde_json::to_string(&resp).unwrap_or_default()
                    }
                };
                if !line.is_empty() {
                    let _ = tx.send(line).await;
                }
            });
            continue;
        }
        let hub = hub.clone();
        let tx = resp_tx.clone();
        let mcp_conn_id = mcp_conn_id.clone();
        tokio::spawn(async move {
            let id = req.id;
            // Host credentials can only be written by the desktop client on this machine, not by devices coming in through the relay or SSH
            let r = if req.method == methods::COMPUTER_USE_MCP && !local {
                Err(AppError::forbidden("server.desktopProxyLocalOnly", "Desktop proxy accepts local connections only").into())
            } else if req.method == methods::COMPUTER_USE_MCP {
                let p = &req.params;
                match (s(p, "sessionId"), s(p, "ticket")) {
                    (Ok(sid), Ok(ticket)) => hub.desktop.proxy_call(&hub, sid, ticket, p["packet"].clone(), peer_pid).await,
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            } else if req.method == methods::BROWSER_USE_MCP && !local {
                Err(AppError::forbidden("server.browserProxyLocalOnly", "Browser proxy accepts local connections only").into())
            } else if req.method == methods::BROWSER_USE_MCP {
                let p = &req.params;
                match (s(p, "sessionId"), s(p, "ticket")) {
                    (Ok(sid), Ok(ticket)) => hub.browsers.proxy_call(&hub, sid, ticket, p["packet"].clone(), peer_pid).await,
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            } else if req.method == methods::MEMORY_MCP && !local {
                Err(AppError::forbidden("server.memoryProxyLocalOnly", "Memory proxy accepts local connections only").into())
            } else if req.method == methods::MEMORY_MCP {
                let p = &req.params;
                match (s(p, "sessionId"), s(p, "ticket")) {
                    (Ok(sid), Ok(ticket)) => hub.memories.proxy_call(&hub, sid, ticket, p["packet"].clone(), peer_pid).await,
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            } else if req.method == methods::SESSION_MCP && !local {
                Err(AppError::forbidden("server.sessionProxyLocalOnly", "Session reader proxy accepts local connections only").into())
            } else if req.method == methods::SESSION_MCP {
                let p = &req.params;
                match (s(p, "sessionId"), s(p, "ticket")) {
                    (Ok(sid), Ok(ticket)) => hub.session_mcp.proxy_call(&hub, sid, ticket, p["packet"].clone(), peer_pid).await,
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            } else if req.method == methods::REVIEW_MCP && !local {
                Err(AppError::forbidden("server.reviewProxyLocalOnly", "Code review proxy accepts local connections only").into())
            } else if req.method == methods::REVIEW_MCP {
                let p = &req.params;
                match (s(p, "sessionId"), s(p, "ticket")) {
                    (Ok(sid), Ok(ticket)) => hub.review_mcp.proxy_call(&hub, sid, ticket, p["packet"].clone(), peer_pid).await,
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            } else if req.method == methods::CONSOLE_MCP && !local {
                Err(AppError::forbidden("server.consoleProxyLocalOnly", "yi_console proxy accepts local connections only").into())
            } else if req.method == methods::CONSOLE_MCP {
                let p = &req.params;
                match (s(p, "sessionId"), s(p, "ticket")) {
                    (Ok(sid), Ok(ticket)) => {
                        hub.console_mcp
                            .proxy_call(&hub, sid, ticket, p["packet"].clone(), peer_pid, &mcp_conn_id)
                            .await
                    }
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            } else if req.method == methods::EXTERNAL_MCP && (!local || is_tool) {
                let (key, msg) = if is_tool {
                    (
                        "server.externalMcpForbidden",
                        "Processes started by AI tools cannot connect to the external MCP entrypoint",
                    )
                } else {
                    (
                        "server.externalMcpLocalOnly",
                        "External MCP entrypoint accepts local connections only",
                    )
                };
                Err(AppError::forbidden(key, msg).into())
            } else if req.method == methods::EXTERNAL_MCP {
                let p = &req.params;
                let requested_tier = p["tier"]
                    .as_str()
                    .and_then(yi_proto::ExternalMcpTier::parse);
                let allowed_domains = p["domains"].as_array().map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                });
                let hint = crate::capabilities::ExternalConnectHint {
                    principal_slug: p["principal"].as_str().map(str::to_string),
                    client_name: p["clientName"].as_str().map(str::to_string),
                    connection_id: mcp_conn_id.as_ref().clone(),
                    requested_tier,
                    cwd: p["cwd"].as_str().map(str::to_string),
                    anchor_session_id: p["sessionId"].as_str().map(str::to_string),
                    allowed_domains,
                    flat_tools: p["flatTools"].as_bool().unwrap_or(false),
                };
                hub.console_mcp
                    .external_call(&hub, hint, p["packet"].clone())
                    .await
            } else if req.method == methods::MCP_CANCEL && !local {
                Err(AppError::forbidden("server.mcpProxyLocalOnly", "MCP cancel accepts local connections only").into())
            } else if req.method == methods::MCP_CANCEL {
                let req_id = crate::console_mcp::json_id_to_string(req.params.get("requestId"))
                    .unwrap_or_default();
                let cancelled = if req_id.is_empty() {
                    false
                } else {
                    hub.console_mcp.cancel_request(&mcp_conn_id, &req_id)
                };
                Ok(json!({ "cancelled": cancelled }))
            } else if is_tool
                && (matches!(
                    req.method.as_str(),
                    methods::MEMORY_SAVE
                        | methods::MEMORY_DELETE
                        | methods::MEMORY_MOVE
                        | methods::MEMORY_UNDO
                        | methods::MEMORY_RESOLVE_PENDING
                        | methods::MEMORY_IMPORT
                        | methods::MEMORY_REBIND_PROJECT
                        | methods::CONSOLE_RESOLVE_CONFIRM
                        | methods::REVIEW_START
                        | methods::REVIEW_FINDING_RESOLVE
                        | methods::SETTINGS_SET
                        | methods::SIDEBAR_ORDER_SET
                        | methods::ACP_TEST
                        | methods::AGENTS_CUSTOM_TEST
                        | methods::DAEMON_SHUTDOWN
                        | methods::PROXY_SET_HOSTS
                        | methods::FS_OPEN
                        | methods::SESSION_COMPUTER_USE
                        | methods::SESSION_REWIND
                        | methods::SESSION_REWIND_UNDO
                        | methods::GIT_WORKTREE_RUN_HOOK
                        | methods::GIT_WORKTREE_DISK_USAGE
                        | methods::GIT_PR_CREATE
                ) || methods::is_relay_rpc(&req.method)
                    || methods::is_agent_account_rpc(&req.method))
            {
                // AI tools and their subprocesses must go through `yi_console` MCP gateway, never direct admin/approval RPCs
                Err(AppError::forbidden(
                    "server.toolProcessForbidden",
                    format!("Processes started by AI tools cannot call {} directly", req.method),
                )
                .param("method", req.method.clone())
                .into())
            } else if is_tool && grants_session_read(&req.method, &req.params) {
                // Same rule as the memory admin RPCs: read grants come from user actions in the client, never from a tool
                Err(AppError::forbidden(
                    "server.toolProcessSessionReadForbidden",
                    format!("Processes started by AI tools cannot grant or read other sessions ({})", req.method),
                )
                .param("method", req.method.clone())
                .into())
            } else if is_tool && is_browser_admin_method(&req.method) {
                // AI tools and their subprocesses must go through `yi_browser` MCP, never direct cookie/devtools/profile/control RPCs
                Err(AppError::forbidden(
                    "server.toolProcessForbidden",
                    format!("Processes started by AI tools cannot call {} directly", req.method),
                )
                .param("method", req.method.clone())
                .into())
            } else if req.method == methods::BOT_MCP && !local {
                Err(AppError::forbidden("server.mcpProxyLocalOnly", "MCP proxy accepts local connections only").into())
            } else if req.method == methods::BOT_MCP {
                hub.bot_mcp.proxy_call(&hub, &req.params, peer_pid).await
            } else if req.method == methods::CLIENT_MCP_PROXY && !local {
                Err(AppError::forbidden("server.mcpProxyLocalOnly", "MCP proxy accepts local connections only").into())
            } else if req.method == methods::CLIENT_MCP_PROXY {
                hub.clients.proxy(&hub, &req.params, peer_pid).await
            } else if (is_tool && req.method == methods::CLIENT_CALL)
                || (local_ipc
                    && req.method == methods::CLIENT_HELLO
                    && peer_pid.is_some_and(crate::bot_mcp::spawned_by_daemon))
            {
                // AI tools and their subprocesses must not pose as the desktop app or remote-control it
                Err(AppError::forbidden(
                    "server.toolProcessForbidden",
                    format!("Processes started by AI tools cannot call {} directly", req.method),
                )
                .param("method", req.method.clone())
                .into())
            } else if req.method == methods::CLIENT_HELLO {
                let r = hub.clients.hello(conn_id, tx.clone(), local, &req.params);
                if matches!(r, Ok(true)) {
                    clients_changed(&hub);
                }
                r.map(|_| Value::Null)
            } else if req.method == methods::CLIENT_MCP_RESULT || req.method == methods::CLIENT_RESULT {
                hub.clients.result(conn_id, &req.params)
            } else if req.method == methods::CLIENTS_LIST {
                Ok(hub.clients.desktops())
            } else if req.method == methods::CLIENT_CALL {
                hub.clients.remote_call(&req.params).await
            } else if req.method == methods::CLIENT_EVENT {
                hub.clients.event(conn_id, &req.params).map(|params| {
                    let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
                        session_id: None,
                        method: methods::EV_CLIENT_EVENT,
                        params,
                    }));
                    Value::Null
                })
            } else if is_tool && is_bot_session_control_rpc(&hub, &req.method, &req.params) {
                // AI tools and their child processes must use `yi_bot` / `yi_task` MCP, never direct Bot/Connector/Interaction or Bot-session control-plane RPCs
                Err(AppError::forbidden(
                    "server.toolProcessForbidden",
                    format!("Processes started by AI tools cannot call {} directly", req.method),
                )
                .param("method", req.method.clone())
                .into())
            } else if req.method == methods::PROXY_SET_HOSTS && !local {
                Err(AppError::forbidden("server.syncHostsLocalOnly", "Only the local client can sync hosts").into())
            } else if req.method == methods::FS_OPEN && !local {
                // Remote devices can't launch programs on this computer
                Err(AppError::forbidden("server.openFileLocalOnly", "Files can only be opened on the local machine").into())
            } else if req.method == methods::FS_OPEN {
                let p = &req.params;
                match p["path"].as_str().map(str::to_string) {
                    Some(path) => {
                        let reveal = p["reveal"].as_bool().unwrap_or(false);
                        match tokio::task::spawn_blocking(move || crate::fsapi::open_native(&path, reveal)).await {
                            Ok(res) => res,
                            Err(e) => Err(AppError::i18n("common.executionFailed", format!("Execution failed: {e}"))
                                .param("cause", e.to_string())
                                .into()),
                        }
                    }
                    None => Err(AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: path")
                        .param("param", "path")
                        .into()),
                }
            } else if req.method == methods::SESSION_HISTORY {
                let line = match history_backlog_line(&hub, id, &req.params).await {
                    Ok(line) => line,
                    Err(e) => {
                        let resp = Response {
                            id,
                            result: None,
                            error: Some(to_rpc_error(&e)),
                        };
                        serde_json::to_string(&resp).unwrap_or_default()
                    }
                };
                if !line.is_empty() {
                    let _ = tx.send(line).await;
                }
                return;
            } else if req.method == methods::SESSION_USER_MESSAGES {
                let line = match user_messages_line(&hub, id, &req.params).await {
                    Ok(line) => line,
                    Err(e) => {
                        let resp = Response {
                            id,
                            result: None,
                            error: Some(to_rpc_error(&e)),
                        };
                        serde_json::to_string(&resp).unwrap_or_default()
                    }
                };
                if !line.is_empty() {
                    let _ = tx.send(line).await;
                }
                return;
            } else {
                dispatch_inner(&hub, None, local, true, &req.method, req.params).await
            };
            let resp = match r {
                Ok(result) => Response {
                    id,
                    result: Some(result),
                    error: None,
                },
                Err(e) => Response {
                    id,
                    result: None,
                    error: Some(to_rpc_error(&e)),
                },
            };
            let line = if matches!(
                req.method.as_str(),
                methods::SESSION_SUBSCRIBE
                    | methods::SESSION_HISTORY
                    | methods::SESSION_LIST
                    | methods::SESSION_QUEUE
                    | methods::FS_READ
                    | methods::FS_READ_NOTEBOOK
                    | methods::FS_READ_NOTEBOOK_OUTPUT
                    | methods::FS_LIST
                    | methods::FS_GREP
                    | methods::FS_SEARCH
                    | methods::GIT_CHANGES
                    | methods::GIT_SHOW
                    | methods::GIT_BLOB
                    | methods::GIT_BRANCH_DIFF
                    | methods::GIT_REF_DIFF
                    | methods::GIT_REVIEW_SCOPE
                    | methods::HISTORY_LIST
                    | methods::HISTORY_READ
                    | methods::REVIEW_MCP
            ) {
                tokio::task::spawn_blocking(move || serde_json::to_string(&resp).unwrap())
                    .await
                    .unwrap_or_default()
            } else {
                serde_json::to_string(&resp).unwrap()
            };
            if !line.is_empty() {
                let _ = tx.send(line).await;
            }
        });
    }
    forward.abort();
    let orphan_panel_views: Vec<String> = {
        let mut map = views.lock().unwrap();
        let ids: Vec<String> = map
            .keys()
            .filter(|k| crate::browser::is_panel_view_id(k))
            .cloned()
            .collect();
        map.clear();
        ids
    };
    if !orphan_panel_views.is_empty() {
        let hub_cleanup = hub.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            for vid in orphan_panel_views {
                if !hub_cleanup.browsers.has_active_viewers(&vid) {
                    hub_cleanup.browsers.close_container_slot(&vid).await;
                }
            }
        });
    }
    hub.console_mcp.cancel_connection(&mcp_conn_id);
    if hub.clients.disconnected(conn_id) {
        clients_changed(&hub);
    }
    drop(resp_tx);
    drop(ev_tx);
    let _ = writer.await;
    crate::info!("client disconnected ({peer})");
}

/// `session.send` `readSessions`: ids of sessions the user referenced with `@` (bounded, deduplicated)
fn read_sessions(p: &Value) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for v in p["readSessions"].as_array().into_iter().flatten().take(16) {
        if let Some(id) = v.as_str().map(str::trim).filter(|id| !id.is_empty() && id.len() <= 64) {
            if !out.iter().any(|x| x == id) {
                out.push(id.to_string());
            }
        }
    }
    out
}

/// Browser control, cookie, devtools, bookmark and profile RPCs belong strictly to the user's client,
/// never to AI tools or their subprocesses (which must go through the ticketed `yi_browser` MCP gateway).
fn is_browser_admin_method(method: &str) -> bool {
    matches!(
        method,
        methods::BROWSER_PROFILES_LIST
            | methods::BROWSER_PROFILES_CREATE
            | methods::BROWSER_PROFILES_UPDATE
            | methods::BROWSER_PROFILES_DELETE
            | methods::BROWSER_SESSION_UPDATE
            | methods::BROWSER_SESSION_TABS
            | methods::BROWSER_SESSION_COOKIES
            | methods::BROWSER_SESSION_CLEAR_DATA
            | methods::BROWSER_SESSION_DOWNLOADS
            | methods::BROWSER_SESSION_DEVTOOLS
            | methods::BROWSER_BOOKMARKS_LIST
            | methods::BROWSER_BOOKMARKS_CREATE
            | methods::BROWSER_BOOKMARKS_UPDATE
            | methods::BROWSER_BOOKMARKS_DELETE
            | methods::SESSION_BROWSER_USE
            | methods::BROWSER_VIEW_INPUT
            | methods::BROWSER_INSPECT_TOGGLE
            | methods::BROWSER_INSPECT_PICK
            | methods::BROWSER_VIEW_ATTACH
            | methods::BROWSER_VIEW_DETACH
            | methods::BROWSER_VIEW_ACK
    )
}

/// Requests that give a session read access to another one, or read another session's content outside `yi_session`:
/// only the user's client may make them, never an AI tool (or its subprocesses) talking to the socket directly
fn grants_session_read(method: &str, p: &Value) -> bool {
    match method {
        methods::SESSION_DIGEST
        | methods::SESSION_LIST
        | methods::SESSION_HISTORY
        | methods::SESSION_SUBSCRIBE
        | methods::SESSION_USER_MESSAGES
        | methods::SESSION_IMAGE
        | methods::SESSION_TASK_EVENTS
        | methods::SESSION_LOG_FILE
        | methods::HISTORY_LIST
        | methods::HISTORY_READ
        | methods::SEARCH_MESSAGES
        | methods::SEARCH_SESSIONS => true,
        methods::SESSION_SEND => !read_sessions(p).is_empty(),
        methods::SESSION_CREATE => p["handoffFrom"].as_str().is_some_and(|f| !f.is_empty()),
        _ => false,
    }
}

fn is_bot_session(hub: &Hub, sid: &str) -> bool {
    let Ok(info) = hub.info(sid) else {
        return false;
    };
    if info.bot.is_some() {
        return true;
    }
    info.parent_id
        .as_deref()
        .is_some_and(|pid| hub.info(pid).ok().is_some_and(|parent| parent.bot.is_some()))
}

fn is_bot_external_id(hub: &Hub, target_str: Option<&str>, ext_id: &str) -> bool {
    let imported = hub.imported_external_ids();
    if let Some(raw) = target_str.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(aid) = AgentId::try_new(raw) {
            return imported
                .iter()
                .any(|((ak, eid), sid)| ak == aid.as_str() && eid == ext_id && is_bot_session(hub, sid));
        }
        if let Some(tool) = ToolKind::parse(raw) {
            let prefix = format!("{}:", tool.as_str());
            return imported.iter().any(|((ak, eid), sid)| {
                (ak == tool.as_str() || ak.starts_with(&prefix))
                    && eid == ext_id
                    && is_bot_session(hub, sid)
            });
        }
    }
    imported
        .iter()
        .any(|((_, eid), sid)| eid == ext_id && is_bot_session(hub, sid))
}

/// Control-plane Bot/Connector RPCs and session mutations targeting Bot/Task sessions:
/// daemon-spawned AI tools must use `yi_bot` / `yi_task` MCP, never call these IPC methods directly.
fn is_bot_session_control_rpc(hub: &Hub, method: &str, p: &Value) -> bool {
    if methods::is_bot_rpc(method) || method == methods::SESSION_SET_BOT {
        return true;
    }
    let targets_bot_session = |keys: &[&str]| {
        keys.iter().any(|k| {
            p[*k]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some_and(|sid| is_bot_session(hub, sid))
        })
    };
    match method {
        methods::SESSION_CREATE => {
            !p["bot"].is_null()
                || targets_bot_session(&["parentId", "handoffFrom", "browserCloneFrom"])
                || p["resumeId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|rid| is_bot_external_id(hub, raw_agent_or_tool(p), rid))
        }
        methods::HISTORY_IMPORT => {
            let check_item = |item: &Value| {
                item["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|eid| is_bot_external_id(hub, raw_agent_or_tool(item), eid))
            };
            if let Some(arr) = p.get("items").and_then(Value::as_array) {
                arr.iter().any(check_item)
            } else {
                check_item(p)
            }
        }
        methods::SESSION_BATCH_DELETE => p
            .get("sessionIds")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_some_and(|sid| is_bot_session(hub, sid))
                })
            }),
        methods::SESSION_SCHEDULES_UPDATE
        | methods::SESSION_SCHEDULES_DELETE
        | methods::SESSION_SCHEDULES_RUN_NOW => p["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|id| hub.store.get_session_schedule(id).ok().flatten())
            .is_some_and(|sched| is_bot_session(hub, &sched.session_id)),
        methods::SESSION_SEND
        | methods::SESSION_INTERRUPT
        | methods::SESSION_INTERRUPTED
        | methods::SESSION_RESUME
        | methods::SESSION_KILL
        | methods::SESSION_DELETE
        | methods::SESSION_CLEAR
        | methods::SESSION_REWIND
        | methods::SESSION_REWIND_UNDO
        | methods::SESSION_COMPACT
        | methods::SESSION_SET_PERMISSION_MODE
        | methods::SESSION_PERMISSION
        | methods::SESSION_SET_MODE
        | methods::SESSION_QUEUE
        | methods::SESSION_STOP_TASK
        | methods::SESSION_RENAME
        | methods::SESSION_PIN
        | methods::SESSION_SET_MODEL
        | methods::SESSION_SET_MODEL_CONFIG
        | methods::SESSION_SET_EFFORT
        | methods::SESSION_SWITCH_ACCOUNT
        | methods::SESSION_AUTO_RESUME
        | methods::SESSION_SCHEDULES_CREATE
        | methods::SESSION_SET_CLIENT_MCP
        | methods::SESSION_SET_SYSTEM_PROMPT
        | methods::SESSION_ATTACH_FILE
        | methods::SESSION_ATTACH_APPEND
        | methods::SESSION_REVOKE_READ
        | methods::SESSION_COMPUTER_USE
        | methods::SESSION_BROWSER_USE
        | methods::BROWSER_VIEW_INPUT
        | methods::BROWSER_INSPECT_TOGGLE
        | methods::BROWSER_INSPECT_PICK
        | methods::SESSION_ENTER_WORKTREE
        | methods::SESSION_RENAME_WORKTREE
        | methods::PTY_INPUT
        | methods::PTY_RESIZE
        | methods::PTY_SCROLL => targets_bot_session(&["sessionId", "id"]),
        _ => false,
    }
}

fn s<'a>(p: &'a Value, k: &str) -> Result<&'a str> {
    p[k].as_str().ok_or_else(|| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "common.missingParam",
            format!("Missing parameter: {k}"),
        )
        .param("param", k)
        .into()
    })
}

fn raw_agent_or_tool<'a>(p: &'a Value) -> Option<&'a str> {
    p["agent"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| p["tool"].as_str().map(str::trim).filter(|s| !s.is_empty()))
}

fn parse_agent_param(p: &Value) -> Result<AgentId> {
    let raw = raw_agent_or_tool(p)
        .ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                "Missing parameter: agent",
            )
            .param("param", "agent")
        })?;
    let acp_id = p["acpAgentId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if raw == "acp" && acp_id.is_none() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "acp.agentRequired",
            "Missing custom ACP agent ID",
        )
        .into());
    }
    AgentId::from_legacy_pair(raw, acp_id).map_err(|_| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "session.unknownTool",
            format!("Unknown tool: {raw}"),
        )
        .param("tool", raw)
        .param("agent", raw)
        .into()
    })
}

fn parse_optional_agent_param(p: &Value) -> Result<Option<AgentId>> {
    if raw_agent_or_tool(p).is_none() {
        return Ok(None);
    }
    parse_agent_param(p).map(Some)
}

#[derive(serde::Serialize)]
struct RawRpcResponse<T: serde::Serialize> {
    id: u64,
    result: T,
}

#[derive(serde::Serialize)]
struct UserMessagesRawResult {
    items: Vec<UserMessageSummary>,
}

/// Wire-ready `session.subscribe` response written directly into a single contiguous `String`
/// from SQLite raw event JSON without `EventBody` deserialization or `RawValue` re-lexing.
async fn subscribe_backlog_line(hub: &Arc<Hub>, id: u64, p: &Value) -> Result<String> {
    use std::fmt::Write as _;
    let sid = s(p, "sessionId")?.to_string();
    let since = p["sinceSeq"].as_i64().unwrap_or(0);
    let tail = p["tail"].as_u64().filter(|_| since == 0);
    let hub2 = hub.clone();
    tokio::task::spawn_blocking(move || -> Result<String> {
        // Read SQLite backlog events BEFORE `live_snapshot` and `subscription_info` so a turn
        // starting concurrently never pairs a stale pre-turn `info.status == Idle` with live chunks.
        let mut out = String::with_capacity(512);
        let _ = write!(&mut out, "{{\"id\":{id},\"result\":{{\"events\":");
        let (has_more, max_seq) = match tail {
            Some(n) => {
                let (more, max_s) = hub2.append_backlog_tail_json(&sid, None, n as usize, &mut out)?;
                (Some(more), max_s)
            }
            None => (None, hub2.append_backlog_json(&sid, since, &mut out)?),
        };
        if let Some(more) = has_more {
            let _ = write!(&mut out, ",\"hasMore\":{more}");
        }
        let server_now = crate::util::now_ms();
        let _ = write!(&mut out, ",\"serverNow\":{server_now}");
        let mode = hub2.info(&sid)?.mode;
        if mode == SessionMode::Structured {
            let live = hub2.live_snapshot(&sid)?;
            let live_json = serde_json::to_string(&live)?;
            out.push_str(",\"live\":");
            out.push_str(&live_json);
        } else if mode == SessionMode::Terminal {
            let snap = hub2.term_snapshot(&sid)?;
            let term_b64 = base64::engine::general_purpose::STANDARD.encode(snap);
            let term_json = serde_json::to_string(&term_b64)?;
            out.push_str(",\"terminal\":");
            out.push_str(&term_json);
        }
        let info = hub2.subscription_info(&sid)?;
        let info_json = serde_json::to_string(&info)?;
        out.push_str(",\"info\":");
        out.push_str(&info_json);
        // Trailing `maxSeq` (with any future `reset` placed immediately before it) lets `ClientHub`
        // extract subscription watermarks in O(1) without scanning `events` or `live`/`terminal`.
        let _ = write!(&mut out, ",\"maxSeq\":{max_seq}}}}}");
        Ok(out)
    })
    .await?
}

async fn history_backlog_line(hub: &Arc<Hub>, id: u64, p: &Value) -> Result<String> {
    use std::fmt::Write as _;
    let sid = s(p, "sessionId")?.to_string();
    let before = p["beforeSeq"].as_i64();
    let since = p["sinceSeq"].as_i64().filter(|&v| v > 0 && before.is_none());
    let limit = p["limit"].as_u64().unwrap_or(500) as usize;
    let hub2 = hub.clone();
    tokio::task::spawn_blocking(move || -> Result<String> {
        let mut out = String::with_capacity(256);
        let _ = write!(&mut out, "{{\"id\":{id},\"result\":{{\"events\":");
        if let Some(since_seq) = since {
            let (has_more, max_seq) =
                hub2.append_backlog_since_bounded_json(&sid, since_seq, limit, &mut out)?;
            // Echo `sinceSeq` only when requested so legacy tail callers keep the exact original shape,
            // while v2 bulk catch-up clients can distinguish server-side forward filtering from old daemons.
            let _ = write!(
                &mut out,
                ",\"sinceSeq\":{since_seq},\"hasMore\":{has_more},\"maxSeq\":{max_seq}}}}}"
            );
        } else {
            let (has_more, max_seq) = hub2.append_backlog_tail_json(&sid, before, limit, &mut out)?;
            // Trailing `hasMore` + `maxSeq` let `ClientHub` splice `events` into `subscribe` with zero JSON parsing.
            let _ = write!(&mut out, ",\"hasMore\":{has_more},\"maxSeq\":{max_seq}}}}}");
        }
        Ok(out)
    })
    .await?
}

async fn user_messages_line(hub: &Arc<Hub>, id: u64, p: &Value) -> Result<String> {
    let sid = s(p, "sessionId")?.to_string();
    let hub2 = hub.clone();
    tokio::task::spawn_blocking(move || -> Result<String> {
        let items = hub2.user_messages(&sid)?;
        let resp = RawRpcResponse {
            id,
            result: UserMessagesRawResult { items },
        };
        Ok(serde_json::to_string(&resp)?)
    })
    .await?
}

async fn subscribe_backlog(hub: &Arc<Hub>, p: &Value) -> Result<Value> {
    let sid = s(p, "sessionId")?.to_string();
    let since = p["sinceSeq"].as_i64().unwrap_or(0);
    // On first open, only the latest tail events may be requested; older ones are paged in with session.history
    let tail = p["tail"].as_u64().filter(|_| since == 0);
    let hub2 = hub.clone();
    tokio::task::spawn_blocking(move || -> Result<Value> {
        // Read SQLite backlog events BEFORE `live_snapshot` and `subscription_info` so a turn
        // starting concurrently never pairs a stale pre-turn `info.status == Idle` with live chunks.
        let mut r = match tail {
            Some(n) => {
                let (events, more) = hub2.backlog_tail(&sid, None, n as usize)?;
                json!({ "events": events, "hasMore": more })
            }
            None => json!({ "events": hub2.backlog(&sid, since)? }),
        };
        r["serverNow"] = json!(crate::util::now_ms());
        let mode = hub2.info(&sid)?.mode;
        if mode == SessionMode::Structured {
            let live = hub2.live_snapshot(&sid)?;
            r["live"] = json!(live);
        } else if mode == SessionMode::Terminal {
            let snap = hub2.term_snapshot(&sid)?;
            r["terminal"] = json!(base64::engine::general_purpose::STANDARD.encode(snap));
        }
        let info = hub2.subscription_info(&sid)?;
        r["info"] = json!(info);
        Ok(r)
    })
    .await?
}

pub async fn dispatch(
    hub: &Arc<Hub>,
    subs: &Mutex<HashSet<String>>,
    method: &str,
    p: Value,
) -> Result<Value> {
    dispatch_inner(hub, Some(subs), true, false, method, p).await
}

async fn dispatch_inner(
    hub: &Arc<Hub>,
    subs: Option<&Mutex<HashSet<String>>>,
    local: bool,
    from_client_rpc: bool,
    method: &str,
    p: Value,
) -> Result<Value> {
    match method.split('.').next().unwrap_or("") {
        "computerUse" | "browser" | "browserUse" | "memory" | "console" => {
            dispatch_browser_cu_memory::dispatch(hub, local, method, p).await
        }
        "git" | "review" => dispatch_git_review::dispatch(hub, method, p).await,
        "agents" | "tools" | "acp" => dispatch_agents_accounts::dispatch(hub, method, p).await,
        "hello" | "ping" | "fs" | "nav" | "history" | "ports" | "stats" | "proxy" | "relay"
        | "settings" | "daemon" => dispatch_fs_system::dispatch(hub, method, p).await,
        "session" | "pty" | "sidebar" | "search" | "bot" | "client" | "clientMcp" | "clients" => {
            dispatch_session::dispatch(hub, subs, local, from_client_rpc, method, p).await
        }
        _ if methods::is_bot_rpc(method) => Box::pin(hub.bots()?.command(method, p)).await,
        _ => Err(AppError::method_not_found(method).into()),
    }
}
